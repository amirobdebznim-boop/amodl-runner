#!/usr/bin/env python3
"""
AmoDL Google Drive Downloader & Telegram Uploader (Zero Drive API Key).
- Downloads public files and folders (recursively for ZIP mode) up to 150 MB.
- Delivers <= 49.5 MB via Telegram Bot API sendDocument.
- Delivers 49.5–150 MB directly to Telegram via MTProto (Telethon + cryptg, receive_updates=False).
- Falls back to Gofile / Litterbox direct links if MTProto credentials are not configured or fail.
- Never prints private Drive links, filenames, or chat IDs into public GitHub Actions logs.
"""

from __future__ import annotations

import asyncio
from concurrent.futures import ThreadPoolExecutor, as_completed
import html
import json
import os
import random
import re
import shutil
import sys
import tempfile
import threading
import time
import urllib.parse
import zipfile
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import requests

DEFAULT_USER_AGENT = (
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) "
    "AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36"
)
DEFAULT_WORKER_BASE = "https://amodl-telegram-worker.ab0li-4zmmali.workers.dev"
TG_API_BASE = "https://api.telegram.org/bot"
BOT_API_MAX_BYTES = int(49.5 * 1024 * 1024)
DEFAULT_MAX_BYTES = 150 * 1024 * 1024
MAX_EXPANDED_FILES = 150
MAX_FOLDER_DEPTH = 6
DOWNLOAD_CONCURRENCY = 8
MTPROTO_CONNECTIONS = 6
MTPROTO_INFLIGHT_PER_CONN = 2
MTPROTO_PART_SIZE = 512 * 1024
VALID_DRIVE_ID_RE = re.compile(r"^[A-Za-z0-9_-]{10,120}$")

INCOMPRESSIBLE_EXTS = {
    ".zip", ".cbz", ".cbr", ".rar", ".7z", ".gz", ".bz2", ".xz", ".zst",
    ".mp4", ".mkv", ".mov", ".webm", ".avi", ".m4v",
    ".mp3", ".m4a", ".aac", ".ogg", ".opus", ".flac",
    ".jpg", ".jpeg", ".png", ".webp", ".avif", ".gif", ".heic",
    ".pdf", ".apk", ".ipa",
}


class DriveUserError(Exception):
    def __init__(self, code: str, fa: str, en: str) -> None:
        super().__init__(en)
        self.code = code
        self.fa = fa
        self.en = en


@dataclass
class ResolvedFile:
    file_id: str
    name: str
    rel_dir: str
    resource_key: str | None = None
    docs_kind: str | None = None
    known_size: int | None = None


def format_bytes(size: int | None) -> str:
    if size is None or size < 0:
        return ""
    if size < 1024:
        return f"{size} B"
    if size < 1024 * 1024:
        return f"{size / 1024:.1f} KB"
    if size < 1024 * 1024 * 1024:
        return f"{size / (1024 * 1024):.1f} MB"
    return f"{size / (1024 * 1024 * 1024):.2f} GB"


def sanitize_filename(name: str, fallback: str = "drive_file") -> str:
    cleaned = html.unescape(name or "")
    cleaned = re.sub(r"[\x00-\x1f]", "", cleaned)
    cleaned = cleaned.replace("/", "_").replace("\\", "_").strip(" .")
    if not cleaned or cleaned in {".", ".."}:
        return fallback
    return cleaned[:180]


def make_unique_path(directory: Path, filename: str) -> Path:
    base = sanitize_filename(filename)
    candidate = directory / base
    if not candidate.exists():
        return candidate
    stem = candidate.stem
    suffix = candidate.suffix
    for idx in range(2, 500):
        alt = directory / f"{stem}_{idx}{suffix}"
        if not alt.exists():
            return alt
    return directory / f"{stem}_{int(time.time())}{suffix}"


def decode_drive_ivd_literal(literal: str) -> str:
    def _rep(m: re.Match[str]) -> str:
        hex_val, uni_val, ch = m.group(1), m.group(2), m.group(3)
        if hex_val:
            return chr(int(hex_val, 16))
        if uni_val:
            return chr(int(uni_val, 16))
        mapping = {
            "n": "\n",
            "r": "\r",
            "t": "\t",
            "b": "\b",
            "f": "\f",
            "\\": "\\",
            "'": "'",
            '"': '"',
            "/": "/",
        }
        return mapping.get(ch, ch)

    return re.sub(r"\\(?:x([0-9a-fA-F]{2})|u([0-9a-fA-F]{4})|(.))", _rep, literal)


def classify_drive_api_error(status_code: int, body_text: str) -> tuple[DriveUserError | None, bool]:
    """Returns (user_error, should_fallback_to_public_scrape)."""
    low = (body_text or "").lower()
    if any(tok in low for tok in ("api_key_invalid", "keyinvalid", "accessnotconfigured", "iprefererblocked")):
        return None, True
    if any(tok in low for tok in ("downloadquotaexceeded", "userratelimitexceeded", "ratelimitexceeded")):
        return (
            DriveUserError(
                "quota_exceeded",
                "سهمیه دانلود این فایل در گوگل درایو موقتاً پر شده است. لطفاً بعداً دوباره امتحان کنید.",
                "Google Drive download quota exceeded for this file. Please try again later.",
            ),
            False,
        )
    if "cannotdownloadfile" in low or "cannotdownloadabusefile" in low:
        return (
            DriveUserError(
                "download_disabled",
                "مالک فایل یا گوگل اجازه دانلود این فایل را مسدود کرده است.",
                "Downloading this file is restricted by the owner or Google.",
            ),
            False,
        )
    if status_code in (401, 403, 404):
        return (
            DriveUserError(
                "not_accessible",
                "دسترسی به فایل ممکن نیست. مطمئن شوید روی Anyone with the link تنظیم شده است.",
                "File is not accessible. Ensure sharing is set to Anyone with the link.",
            ),
            False,
        )
    return None, True


def parse_drive_folder_items(
    session: requests.Session,
    folder_id: str,
    resource_key: str | None = None,
    api_key: str = "",
) -> list[dict[str, Any]]:
    clean_key = api_key.strip()
    if clean_key:
        try:
            headers = {"X-Goog-Drive-Resource-Keys": f"{folder_id}/{resource_key}"} if resource_key else {}
            res = session.get(
                "https://www.googleapis.com/drive/v3/files",
                params={
                    "q": f"'{folder_id}' in parents and trashed = false",
                    "fields": "files(id,name,mimeType,size,resourceKey)",
                    "pageSize": str(MAX_EXPANDED_FILES),
                    "supportsAllDrives": "true",
                    "includeItemsFromAllDrives": "true",
                    "key": clean_key,
                },
                headers=headers,
                timeout=(15, 25),
            )
            if res.ok:
                data = res.json()
                parsed: list[dict[str, Any]] = []
                for f in data.get("files") or []:
                    eid = str(f.get("id") or "").strip()
                    if not VALID_DRIVE_ID_RE.match(eid):
                        continue
                    mime = str(f.get("mimeType") or "application/octet-stream")
                    is_folder = mime == "application/vnd.google-apps.folder"
                    docs_kind = None
                    if mime.startswith("application/vnd.google-apps.") and not is_folder:
                        if "spreadsheet" in mime:
                            docs_kind = "spreadsheets"
                        elif "presentation" in mime:
                            docs_kind = "presentation"
                        elif "document" in mime:
                            docs_kind = "document"
                    raw_size = f.get("size")
                    size: int | None = None
                    if not is_folder:
                        if isinstance(raw_size, int):
                            size = raw_size
                        elif isinstance(raw_size, str) and raw_size.isdigit():
                            size = int(raw_size)
                    parsed.append({
                        "id": eid,
                        "name": sanitize_filename(str(f.get("name") or eid), eid),
                        "is_folder": is_folder,
                        "docs_kind": docs_kind,
                        "size": size,
                        "resource_key": f.get("resourceKey") or resource_key,
                    })
                return parsed
            err, fallback = classify_drive_api_error(res.status_code, res.text[:2048])
            if not fallback and err is not None:
                raise err
        except DriveUserError:
            raise
        except Exception:
            pass

    rk_q = f"?resourcekey={urllib.parse.quote(resource_key)}" if resource_key else ""
    folder_url = f"https://drive.google.com/drive/folders/{urllib.parse.quote(folder_id)}{rk_q}"
    try:
        res = session.get(folder_url, timeout=(15, 25), allow_redirects=True)
        if res.ok and "accounts.google.com" not in res.url:
            m = re.search(r"window\[['\"]_DRIVE_ivd['\"]\]\s*=\s*'((?:\\.|[^'\\])*)'", res.text)
            if m:
                decoded = decode_drive_ivd_literal(m.group(1))
                data = json.loads(decoded)
                raw_items = data[0] if isinstance(data, list) and data and isinstance(data[0], list) else []
                parsed: list[dict[str, Any]] = []
                for entry in raw_items:
                    if not isinstance(entry, list) or len(entry) < 4:
                        continue
                    eid = str(entry[0] or "").strip()
                    ename = str(entry[2] or "").strip()
                    mime = str(entry[3] or "application/octet-stream")
                    if not VALID_DRIVE_ID_RE.match(eid):
                        continue
                    is_folder = mime == "application/vnd.google-apps.folder"
                    docs_kind = None
                    if mime.startswith("application/vnd.google-apps.") and not is_folder:
                        if "spreadsheet" in mime:
                            docs_kind = "spreadsheets"
                        elif "presentation" in mime:
                            docs_kind = "presentation"
                        elif "document" in mime:
                            docs_kind = "document"
                    raw_size = entry[13] if len(entry) > 13 else None
                    size: int | None = None
                    if not is_folder:
                        if isinstance(raw_size, int):
                            size = raw_size
                        elif isinstance(raw_size, str) and raw_size.isdigit():
                            size = int(raw_size)
                    parsed.append({
                        "id": eid,
                        "name": sanitize_filename(ename, eid),
                        "is_folder": is_folder,
                        "docs_kind": docs_kind,
                        "size": size,
                        "resource_key": resource_key,
                    })
                return parsed
    except Exception:
        pass

    # Fallback: embeddedfolderview
    params = {"id": folder_id}
    if resource_key:
        params["resourcekey"] = resource_key
    emb_url = f"https://drive.google.com/embeddedfolderview?{urllib.parse.urlencode(params)}"
    res = session.get(emb_url, timeout=(15, 25), allow_redirects=True)
    if not res.ok or "accounts.google.com" in res.url:
        raise DriveUserError(
            "not_accessible",
            "دسترسی به یکی از پوشه‌های گوگل درایو ممکن نیست. مطمئن شوید دسترسی روی Anyone with the link است.",
            "Could not access a Google Drive folder. Ensure sharing is set to Anyone with the link.",
        )

    items: list[dict[str, Any]] = []
    seen: set[str] = set()
    for href, inner in re.findall(r'<a\b[^>]*href=["\']([^"\']+)["\'][^>]*>([\s\S]*?)</a>', res.text, re.I):
        href = html.unescape(href)
        title_m = re.search(r'class=["\'][^"\']*flip-entry-title[^"\']*["\'][^>]*>([\s\S]*?)</div>', inner, re.I)
        raw_name = re.sub(r"<[^>]+>", " ", title_m.group(1) if title_m else inner)
        name = sanitize_filename(re.sub(r"\s+", " ", raw_name).strip(), "item")

        fm = re.search(r"https?://drive\.google\.com/file/d/([A-Za-z0-9_-]{10,120})/view", href, re.I)
        if fm and fm.group(1) not in seen:
            seen.add(fm.group(1))
            items.append({"id": fm.group(1), "name": name, "is_folder": False, "docs_kind": None, "size": None, "resource_key": resource_key})
            continue

        dm = re.search(r"https?://drive\.google\.com/drive/(?:u/\d+/)?folders/([A-Za-z0-9_-]{10,120})", href, re.I)
        if dm and dm.group(1) != folder_id and dm.group(1) not in seen:
            seen.add(dm.group(1))
            items.append({"id": dm.group(1), "name": name, "is_folder": True, "docs_kind": None, "size": None, "resource_key": resource_key})
            continue

        gm = re.search(r"https?://docs\.google\.com/(document|spreadsheets|presentation)/d/([A-Za-z0-9_-]{10,120})/", href, re.I)
        if gm and gm.group(2) not in seen:
            seen.add(gm.group(2))
            items.append({"id": gm.group(2), "name": name, "is_folder": False, "docs_kind": gm.group(1).lower(), "size": None, "resource_key": resource_key})
    return items


def expand_items(
    session: requests.Session,
    raw_items: list[dict[str, Any]],
    max_bytes: int,
    api_key: str = "",
) -> list[ResolvedFile]:
    resolved: list[ResolvedFile] = []
    known_total = 0

    def _walk(items: list[dict[str, Any]], rel_dir: str, depth: int) -> None:
        nonlocal known_total
        for it in items:
            if len(resolved) >= MAX_EXPANDED_FILES:
                return
            item_id = str(it.get("id") or "").strip()
            if not VALID_DRIVE_ID_RE.match(item_id):
                continue
            name = sanitize_filename(str(it.get("name") or item_id), item_id)
            rk = it.get("resource_key") or None
            if it.get("is_folder"):
                if depth >= MAX_FOLDER_DEPTH:
                    continue
                sub_items = parse_drive_folder_items(session, item_id, rk, api_key=api_key)
                next_rel = f"{rel_dir}/{name}" if rel_dir else name
                _walk(sub_items, next_rel, depth + 1)
            else:
                known_size = it.get("size") if isinstance(it.get("size"), int) else None
                if known_size is not None and known_size > 0:
                    known_total += known_size
                    if known_total > max_bytes:
                        max_mb = max_bytes // (1024 * 1024)
                        raise DriveUserError(
                            "too_large",
                            f"مجموع حجم فایل‌های فولدر ({format_bytes(known_total)}) از سقف مجاز ({max_mb} مگابایت) بیشتر است.",
                            f"Total folder size ({format_bytes(known_total)}) exceeds the {max_mb} MB limit.",
                        )
                resolved.append(
                    ResolvedFile(
                        file_id=item_id,
                        name=name,
                        rel_dir=rel_dir,
                        resource_key=rk,
                        docs_kind=it.get("docs_kind") or None,
                        known_size=known_size,
                    )
                )

    _walk(raw_items, "", 0)
    return resolved


def extract_filename_from_cd(header: str | None) -> str | None:
    if not header:
        return None
    m_utf8 = re.search(r"filename\*\s*=\s*(?:UTF-8|utf-8)''([^;]+)", header, re.I)
    if m_utf8:
        decoded = urllib.parse.unquote(m_utf8.group(1).strip().strip("\"'"))
        if decoded:
            return sanitize_filename(decoded)
    m_quoted = re.search(r'filename\s*=\s*"([^"]+)"', header, re.I)
    if m_quoted and m_quoted.group(1).strip():
        return sanitize_filename(m_quoted.group(1).strip())
    m_bare = re.search(r"filename\s*=\s*([^;\s]+)", header, re.I)
    if m_bare and m_bare.group(1).strip():
        return sanitize_filename(m_bare.group(1).strip())
    return None


def extract_confirm_form_url(html_text: str) -> str | None:
    m = re.search(
        r'<form[^>]*id=["\']download-form["\'][^>]*action=["\']([^"\']+)["\'][^>]*>([\s\S]*?)</form>',
        html_text,
        re.I,
    )
    if not m:
        return None
    action = html.unescape(m.group(1).strip())
    body = m.group(2)
    base = urllib.parse.urljoin("https://drive.usercontent.google.com/", action)
    parsed = urllib.parse.urlsplit(base)
    params = dict(urllib.parse.parse_qsl(parsed.query))
    for tag in re.findall(r'<input[^>]*type=["\']hidden["\'][^>]*>', body, re.I):
        nm = re.search(r'name=["\']([^"\']+)["\']', tag, re.I)
        vm = re.search(r'value=["\']([^"\']*)["\']', tag, re.I)
        if nm and vm:
            params[nm.group(1)] = html.unescape(vm.group(1))
    return urllib.parse.urlunsplit((parsed.scheme, parsed.netloc, parsed.path, urllib.parse.urlencode(params), ""))


def classify_html_error(html_text: str) -> DriveUserError:
    low = html_text.lower()
    if "too many users have viewed or downloaded" in low or "quota exceeded" in low:
        return DriveUserError(
            "quota_exceeded",
            "سهمیه دانلود این فایل در گوگل درایو موقتاً پر شده است. لطفاً بعداً دوباره امتحان کنید.",
            "Google Drive download quota exceeded for this file. Please try again later.",
        )
    if "owner hasn't given you permission to download" in low or "owner hasn&#39;t given you permission to download" in low:
        return DriveUserError(
            "download_disabled",
            "مالک فایل اجازه دانلود را برای بینندگان غیرفعال کرده است.",
            "The file owner has disabled downloads for viewers.",
        )
    return DriveUserError(
        "not_accessible",
        "دسترسی به فایل ممکن نیست. مطمئن شوید روی Anyone with the link تنظیم شده است.",
        "File is not accessible. Make sure sharing is set to Anyone with the link.",
    )


def build_download_url(rf: ResolvedFile) -> str:
    if rf.docs_kind:
        fmt = "xlsx" if rf.docs_kind == "spreadsheets" else "pptx" if rf.docs_kind == "presentation" else "pdf"
        return f"https://docs.google.com/{rf.docs_kind}/d/{urllib.parse.quote(rf.file_id)}/export?format={fmt}"
    params = {"id": rf.file_id, "export": "download", "confirm": "t"}
    if rf.resource_key:
        params["resourcekey"] = rf.resource_key
    return f"https://drive.usercontent.google.com/download?{urllib.parse.urlencode(params)}"


def ensure_docs_extension(filename: str, docs_kind: str | None) -> str:
    if not docs_kind:
        return filename
    ext = ".xlsx" if docs_kind == "spreadsheets" else ".pptx" if docs_kind == "presentation" else ".pdf"
    return filename if filename.lower().endswith(ext) else f"{filename}{ext}"


class ByteBudget:
    """Thread-safe running byte cap shared across parallel Drive download workers."""

    def __init__(self, max_bytes: int) -> None:
        self.max_bytes = max_bytes
        self.used = 0
        self._lock = threading.Lock()
        self.aborted = threading.Event()

    def check_projected(self, incoming_bytes: int) -> bool:
        with self._lock:
            if self.aborted.is_set() or (self.used + incoming_bytes) > self.max_bytes:
                self.aborted.set()
                return False
            return True

    def consume(self, n: int) -> bool:
        with self._lock:
            if self.aborted.is_set() or (self.used + n) > self.max_bytes:
                self.aborted.set()
                return False
            self.used += n
            return True


def stream_response_to_disk(
    resp: requests.Response,
    rf: ResolvedFile,
    dest_dir: Path,
    remaining_bytes: int,
    max_bytes: int,
    budget: ByteBudget | None = None,
    path_lock: threading.Lock | None = None,
) -> tuple[Path, int]:
    max_mb = max_bytes // (1024 * 1024)
    cl = resp.headers.get("Content-Length")
    if cl and cl.isdigit():
        cl_val = int(cl)
        if cl_val > remaining_bytes or (budget is not None and not budget.check_projected(cl_val)):
            raise DriveUserError(
                "too_large",
                f"حجم فایل ({format_bytes(cl_val)}) از سقف مجاز ({max_mb} مگابایت) بیشتر است.",
                f"File size ({format_bytes(cl_val)}) exceeds the {max_mb} MB limit.",
            )

    cd = resp.headers.get("Content-Disposition")
    filename = extract_filename_from_cd(cd) or ensure_docs_extension(
        sanitize_filename(rf.name, f"drive_{rf.file_id}"), rf.docs_kind
    )
    target_dir = dest_dir / rf.rel_dir if rf.rel_dir else dest_dir
    if path_lock is not None:
        with path_lock:
            target_dir.mkdir(parents=True, exist_ok=True)
            out_path = make_unique_path(target_dir, filename)
            out_path.touch()
    else:
        target_dir.mkdir(parents=True, exist_ok=True)
        out_path = make_unique_path(target_dir, filename)

    written = 0
    with out_path.open("wb") as fh:
        for chunk in resp.iter_content(chunk_size=256 * 1024):
            if not chunk:
                continue
            written += len(chunk)
            if written > remaining_bytes or (budget is not None and not budget.consume(len(chunk))):
                fh.close()
                out_path.unlink(missing_ok=True)
                raise DriveUserError(
                    "too_large",
                    f"حجم دانلود از سقف مجاز ({max_mb} مگابایت) رد شد و متوقف گردید.",
                    f"Download exceeded the {max_mb} MB limit and was stopped.",
                )
            fh.write(chunk)
    return out_path, written


def download_drive_file(
    session: requests.Session,
    rf: ResolvedFile,
    dest_dir: Path,
    remaining_bytes: int,
    max_bytes: int,
    api_key: str = "",
    budget: ByteBudget | None = None,
    path_lock: threading.Lock | None = None,
) -> tuple[Path, int]:
    clean_key = api_key.strip()
    if clean_key:
        headers = {"X-Goog-Drive-Resource-Keys": f"{rf.file_id}/{rf.resource_key}"} if rf.resource_key else {}
        if rf.docs_kind:
            export_mime = (
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
                if rf.docs_kind == "spreadsheets"
                else "application/vnd.openxmlformats-officedocument.presentationml.presentation"
                if rf.docs_kind == "presentation"
                else "application/pdf"
            )
            api_url = f"https://www.googleapis.com/drive/v3/files/{urllib.parse.quote(rf.file_id)}/export"
            api_params = {"mimeType": export_mime, "key": clean_key}
        else:
            api_url = f"https://www.googleapis.com/drive/v3/files/{urllib.parse.quote(rf.file_id)}"
            api_params = {"alt": "media", "supportsAllDrives": "true", "key": clean_key}

        api_resp = session.get(api_url, params=api_params, headers=headers, stream=True, timeout=(15, 120))
        try:
            if api_resp.ok:
                return stream_response_to_disk(api_resp, rf, dest_dir, remaining_bytes, max_bytes, budget=budget, path_lock=path_lock)
            err_body = api_resp.text[:2048]
            err, should_fallback = classify_drive_api_error(api_resp.status_code, err_body)
            if not should_fallback and err is not None:
                raise err
        finally:
            api_resp.close()

    url = build_download_url(rf)

    resp = session.get(url, stream=True, timeout=(15, 120), allow_redirects=True)
    try:
        if "accounts.google.com" in resp.url or resp.status_code in (401, 403, 404):
            raise DriveUserError(
                "not_accessible",
                "دسترسی به فایل ممکن نیست. مطمئن شوید روی Anyone with the link تنظیم شده است.",
                "File is not accessible. Ensure it is shared as Anyone with the link.",
            )

        cd = resp.headers.get("Content-Disposition")
        ct = (resp.headers.get("Content-Type") or "").lower()

        if not cd and "text/html" in ct:
            body_html = resp.text[:65536]
            resp.close()
            confirm_url = extract_confirm_form_url(body_html)
            if not confirm_url:
                raise classify_html_error(body_html)
            resp = session.get(confirm_url, stream=True, timeout=(15, 120), allow_redirects=True)
            cd = resp.headers.get("Content-Disposition")
            ct = (resp.headers.get("Content-Type") or "").lower()
            if not cd and "text/html" in ct:
                raise classify_html_error(resp.text[:65536])

        if not resp.ok:
            raise DriveUserError(
                "network_error",
                f"خطای سرور گوگل درایو (کد {resp.status_code}).",
                f"Google Drive returned HTTP {resp.status_code}.",
            )

        return stream_response_to_disk(resp, rf, dest_dir, remaining_bytes, max_bytes, budget=budget, path_lock=path_lock)
    finally:
        resp.close()


def download_files_parallel(
    files: list[ResolvedFile],
    dest_dir: Path,
    max_bytes: int,
    api_key: str,
    progress: "TelegramProgress",
    is_en: bool,
) -> int:
    budget = ByteBudget(max_bytes)
    path_lock = threading.Lock()
    done_lock = threading.Lock()
    done_count = 0
    total = len(files)
    tls = threading.local()
    created_sessions: list[requests.Session] = []
    sess_lock = threading.Lock()

    def _get_session() -> requests.Session:
        s = getattr(tls, "session", None)
        if s is None:
            s = requests.Session()
            s.headers.update({"User-Agent": DEFAULT_USER_AGENT, "Accept-Language": "en-US,en;q=0.9"})
            tls.session = s
            with sess_lock:
                created_sessions.append(s)
        return s

    def _worker(rf: ResolvedFile) -> int:
        nonlocal done_count
        if budget.aborted.is_set():
            return 0
        _p, written = download_drive_file(
            _get_session(),
            rf,
            dest_dir,
            max_bytes,
            max_bytes,
            api_key=api_key,
            budget=budget,
            path_lock=path_lock,
        )
        with done_lock:
            done_count += 1
            cur = done_count
        pct = 15 + int((cur / max(1, total)) * 35)
        progress.update(
            f"⬇️ Downloading files ({cur}/{total})..."
            if is_en
            else f"⬇️ در حال دانلود فایل‌ها ({cur} از {total})...",
            pct,
            force=(cur == total),
        )
        return written

    workers = min(DOWNLOAD_CONCURRENCY, max(1, total))
    first_err: Exception | None = None
    try:
        with ThreadPoolExecutor(max_workers=workers) as pool:
            futs = [pool.submit(_worker, rf) for rf in files]
            for fut in as_completed(futs):
                try:
                    fut.result()
                except Exception as exc:
                    budget.aborted.set()
                    if first_err is None:
                        first_err = exc
    finally:
        for s in created_sessions:
            try:
                s.close()
            except Exception:
                pass
    if first_err is not None:
        raise first_err
    return budget.used


class TelegramProgress:
    """Non-blocking Telegram progress updater (runs HTTP edits on a daemon thread)."""

    def __init__(self, bot_token: str, chat_id: int, status_msg_id: int | None, title: str, is_en: bool) -> None:
        self.bot_token = bot_token
        self.chat_id = chat_id
        self.status_msg_id = status_msg_id
        self.title = title
        self.is_en = is_en
        self._last_edit = 0.0
        self._lock = threading.Lock()
        self._pending: str | None = None
        self._event = threading.Event()
        self._stop = False
        self._session = requests.Session()
        self._thread: threading.Thread | None = None
        if status_msg_id:
            self._thread = threading.Thread(target=self._run_loop, daemon=True)
            self._thread.start()

    def _run_loop(self) -> None:
        while True:
            self._event.wait(timeout=1.0)
            with self._lock:
                if self._stop:
                    return
                text = self._pending
                self._pending = None
                self._event.clear()
            if text and self.status_msg_id:
                try:
                    self._session.post(
                        f"{TG_API_BASE}{self.bot_token}/editMessageText",
                        json={"chat_id": self.chat_id, "message_id": self.status_msg_id, "text": text, "parse_mode": "HTML"},
                        timeout=6,
                    )
                except Exception:
                    pass

    def update(self, stage: str, percent: int, force: bool = False) -> None:
        if not self.status_msg_id:
            return
        now = time.monotonic()
        with self._lock:
            if self._stop:
                return
            if not force and (now - self._last_edit) < 2.5:
                return
            self._last_edit = now
            pct = max(0, min(100, int(percent)))
            filled = pct // 10
            bar = "█" * filled + "▱" * (10 - filled)
            title_esc = html.escape(self.title)
            if self.is_en:
                text = (
                    f"⌛ <b>Google Drive Download</b>\n\n"
                    f"📁 <b>{title_esc}</b>\n\n"
                    f"{stage}\n<code>[{bar}]</code> <b>{pct}%</b>"
                )
            else:
                text = (
                    f"⌛ <b>در حال دانلود از گوگل درایو</b>\n\n"
                    f"📁 <b>{title_esc}</b>\n\n"
                    f"{stage}\n<code>[{bar}]</code> <b>{pct}%</b>"
                )
            self._pending = text
            self._event.set()

    def _stop_worker(self) -> None:
        with self._lock:
            self._stop = True
            self._pending = None
            self._event.set()
        if self._thread and self._thread.is_alive():
            self._thread.join(timeout=2.0)

    def delete(self) -> None:
        self._stop_worker()
        if not self.status_msg_id:
            return
        try:
            self._session.post(
                f"{TG_API_BASE}{self.bot_token}/deleteMessage",
                json={"chat_id": self.chat_id, "message_id": self.status_msg_id},
                timeout=8,
            )
        except Exception:
            pass
        self.status_msg_id = None

    def show_error(self, message: str) -> None:
        self._stop_worker()
        kb = {
            "inline_keyboard": [[
                {
                    "text": "Main Menu" if self.is_en else "منوی اصلی",
                    "icon_custom_emoji_id": "5305757775752620395",
                    "callback_data": "p:home",
                }
            ]]
        }
        body = f"❌ <b>{html.escape(message)}</b>"
        if self.status_msg_id:
            try:
                r = self._session.post(
                    f"{TG_API_BASE}{self.bot_token}/editMessageText",
                    json={
                        "chat_id": self.chat_id,
                        "message_id": self.status_msg_id,
                        "text": body,
                        "parse_mode": "HTML",
                        "reply_markup": kb,
                    },
                    timeout=10,
                )
                if r.ok:
                    return
            except Exception:
                pass
        try:
            self._session.post(
                f"{TG_API_BASE}{self.bot_token}/sendMessage",
                json={"chat_id": self.chat_id, "text": body, "parse_mode": "HTML", "reply_markup": kb},
                timeout=10,
            )
        except Exception:
            pass


def build_result_keyboard(job_id: int, is_en: bool, direct_url: str | None = None) -> dict[str, Any]:
    rows: list[list[dict[str, Any]]] = []
    if direct_url:
        rows.append([{
            "text": "Direct Download Link" if is_en else "لینک مستقیم دانلود",
            "icon_custom_emoji_id": "5373342633798167891",
            "url": direct_url,
        }])
    if job_id > 0:
        rows.append([{
            "text": "Report File Issue" if is_en else "گزارش مشکل در فایل",
            "icon_custom_emoji_id": "5258382581375723416",
            "callback_data": f"rep_err:{job_id}",
        }])
    rows.append([{
        "text": "Main Menu" if is_en else "منوی اصلی",
        "icon_custom_emoji_id": "5305757775752620395",
        "callback_data": "p:home",
    }])
    return {"inline_keyboard": rows}


def send_via_bot_api(
    bot_token: str,
    chat_id: int,
    file_path: Path,
    caption: str,
    reply_markup: dict[str, Any],
) -> tuple[int | None, str | None]:
    last_err: Exception | None = None
    for attempt in range(3):
        try:
            with file_path.open("rb") as fh:
                resp = requests.post(
                    f"{TG_API_BASE}{bot_token}/sendDocument",
                    data={
                        "chat_id": str(chat_id),
                        "caption": caption,
                        "parse_mode": "HTML",
                        "reply_markup": json.dumps(reply_markup),
                    },
                    files={"document": (file_path.name, fh, "application/octet-stream")},
                    timeout=(15, 180),
                )
            data = resp.json() if resp.content else {}
            if resp.ok and data.get("ok"):
                msg_id = data.get("result", {}).get("message_id")
                file_id = data.get("result", {}).get("document", {}).get("file_id")
                return msg_id, file_id
            if resp.status_code == 429:
                wait_s = min(15, max(1, int(data.get("parameters", {}).get("retry_after", 2))))
                time.sleep(wait_s)
                last_err = RuntimeError(f"Telegram 429: {data.get('description', '')}")
                continue
            if resp.status_code >= 500 and attempt < 2:
                time.sleep(1.5 * (attempt + 1))
                last_err = RuntimeError(f"Telegram HTTP {resp.status_code}")
                continue
            raise RuntimeError(f"Bot API sendDocument failed: {resp.status_code} {data.get('description', '')}")
        except requests.RequestException as exc:
            last_err = exc
            if attempt < 2:
                time.sleep(1.5 * (attempt + 1))
                continue
    raise last_err or RuntimeError("Bot API sendDocument failed")


async def parallel_upload_big_file(
    main_client: Any,
    api_id: int,
    api_hash: str,
    file_path: Path,
    progress: TelegramProgress,
) -> tuple[Any, int]:
    """Uploads a >10 MB file over multiple parallel MTProto connections sharing the bot's auth_key."""
    from telethon import TelegramClient
    from telethon.errors import FloodWaitError
    from telethon.sessions import MemorySession
    from telethon.tl.functions.upload import SaveBigFilePartRequest
    from telethon.tl.types import InputFileBig

    file_size = file_path.stat().st_size
    part_size = MTPROTO_PART_SIZE
    total_parts = (file_size + part_size - 1) // part_size
    file_id = random.getrandbits(63)

    helper_clients: list[Any] = []
    dc_id = main_client.session.dc_id
    server_addr = main_client.session.server_address
    port = main_client.session.port
    auth_key = main_client.session.auth_key

    # Open parallel TCP connections reusing the authenticated key (distinct random session_id per connection)
    extra_count = min(max(0, MTPROTO_CONNECTIONS - 1), max(0, total_parts - 1))

    async def _open_helper() -> Any:
        sess = MemorySession()
        sess.set_dc(dc_id, server_addr, port)
        sess.auth_key = auth_key
        c = TelegramClient(sess, api_id, api_hash, receive_updates=False)
        await c.connect()
        return c

    if extra_count > 0:
        opened = await asyncio.gather(*(_open_helper() for _ in range(extra_count)), return_exceptions=True)
        for item in opened:
            if not isinstance(item, Exception):
                helper_clients.append(item)

    pool_clients = [main_client, *helper_clients]
    uploaded_bytes = 0
    next_part = 0
    read_lock = asyncio.Lock()

    try:
        with file_path.open("rb") as fh:
            async def _worker(conn: Any) -> None:
                nonlocal next_part, uploaded_bytes
                while True:
                    async with read_lock:
                        if next_part >= total_parts:
                            return
                        part_idx = next_part
                        next_part += 1
                        fh.seek(part_idx * part_size)
                        chunk = fh.read(part_size)
                    if not chunk:
                        return
                    for attempt in range(4):
                        try:
                            ok = await conn(SaveBigFilePartRequest(file_id, part_idx, total_parts, chunk))
                            if not ok:
                                raise RuntimeError(f"SaveBigFilePart returned False for part {part_idx}")
                            break
                        except FloodWaitError as fw:
                            await asyncio.sleep(min(fw.seconds, 30) + 0.5)
                        except Exception:
                            if attempt == 3:
                                raise
                            await asyncio.sleep(0.5 * (attempt + 1))
                    uploaded_bytes += len(chunk)
                    pct = 60 + int((uploaded_bytes / max(1, file_size)) * 35)
                    stage = (
                        f"🚀 Uploading to Telegram ({format_bytes(uploaded_bytes)} / {format_bytes(file_size)})..."
                        if progress.is_en
                        else f"🚀 در حال آپلود به تلگرام ({format_bytes(uploaded_bytes)} از {format_bytes(file_size)})..."
                    )
                    progress.update(stage, pct)

            tasks = [
                asyncio.create_task(_worker(conn))
                for conn in pool_clients
                for _ in range(MTPROTO_INFLIGHT_PER_CONN)
            ]
            await asyncio.gather(*tasks)
    finally:
        await asyncio.gather(*(c.disconnect() for c in helper_clients), return_exceptions=True)

    return InputFileBig(id=file_id, parts=total_parts, name=file_path.name), len(pool_clients)


async def send_via_mtproto(
    api_id: int,
    api_hash: str,
    bot_token: str,
    chat_id: int,
    file_path: Path,
    caption_plain_html: str,
    reply_markup: dict[str, Any],
    progress: TelegramProgress,
    storage_channel_id: str | None,
    cache_in_channel: bool,
) -> tuple[int | None, str | None, bool, int]:
    from telethon import TelegramClient
    from telethon.sessions import MemorySession
    from telethon.tl.types import DocumentAttributeFilename, InputPeerUser

    client = TelegramClient(MemorySession(), api_id, api_hash, receive_updates=False)
    await client.start(bot_token=bot_token)
    used_conns = 1
    try:
        try:
            peer = await client.get_input_entity(chat_id)
        except Exception:
            peer = InputPeerUser(user_id=chat_id, access_hash=0)

        file_size = file_path.stat().st_size
        if file_size > 10 * 1024 * 1024:
            try:
                input_file, used_conns = await parallel_upload_big_file(client, api_id, api_hash, file_path, progress)
            except Exception as par_exc:
                print(f"[Drive] Parallel upload fallback ({type(par_exc).__name__})", flush=True)
                input_file = await client.upload_file(str(file_path), part_size_kb=512)
                used_conns = 1
            sent = await client.send_file(
                peer,
                input_file,
                caption=caption_plain_html,
                parse_mode="html",
                force_document=True,
                attributes=[DocumentAttributeFilename(file_path.name)],
            )
        else:
            def _on_progress(current: int, total: int) -> None:
                if total > 0:
                    pct = 60 + int((current / total) * 35)
                    stage = (
                        f"🚀 Uploading to Telegram ({format_bytes(current)} / {format_bytes(total)})..."
                        if progress.is_en
                        else f"🚀 در حال آپلود به تلگرام ({format_bytes(current)} از {format_bytes(total)})..."
                    )
                    progress.update(stage, pct)

            sent = await client.send_file(
                peer,
                str(file_path),
                caption=caption_plain_html,
                parse_mode="html",
                force_document=True,
                progress_callback=_on_progress,
            )
        sent_msg_id = getattr(sent, "id", None)
    finally:
        await client.disconnect()

    # Attach custom-emoji inline keyboard via Bot API
    if sent_msg_id:
        try:
            requests.post(
                f"{TG_API_BASE}{bot_token}/editMessageReplyMarkup",
                json={"chat_id": chat_id, "message_id": sent_msg_id, "reply_markup": reply_markup},
                timeout=10,
            )
        except Exception:
            pass

    # Probe Bot API file_id silently via forwardMessage + immediate delete so Worker mirrors once with custom caption
    cached_file_id: str | None = None
    if sent_msg_id and cache_in_channel and storage_channel_id:
        try:
            target: Any = storage_channel_id
            if isinstance(target, str) and not target.startswith("@") and target.lstrip("-").isdigit():
                target = int(target)
            fwd = requests.post(
                f"{TG_API_BASE}{bot_token}/forwardMessage",
                json={
                    "chat_id": target,
                    "from_chat_id": chat_id,
                    "message_id": sent_msg_id,
                    "disable_notification": True,
                },
                timeout=15,
            )
            fdata = fwd.json() if fwd.content else {}
            if fwd.ok and fdata.get("ok"):
                fwd_msg_id = fdata.get("result", {}).get("message_id")
                fid = fdata.get("result", {}).get("document", {}).get("file_id")
                if fid:
                    cached_file_id = fid
                if fwd_msg_id:
                    requests.post(
                        f"{TG_API_BASE}{bot_token}/deleteMessage",
                        json={"chat_id": target, "message_id": fwd_msg_id},
                        timeout=8,
                    )
        except Exception:
            pass

    return sent_msg_id, cached_file_id, False, used_conns


def upload_to_temp_host(file_path: Path, gofile_token: str) -> str | None:
    headers = {"Authorization": f"Bearer {gofile_token.strip()}"} if gofile_token.strip() else {}
    for _ in range(2):
        try:
            with file_path.open("rb") as fh:
                resp = requests.post(
                    "https://upload.gofile.io/uploadfile",
                    headers=headers,
                    files={"file": (file_path.name, fh, "application/octet-stream")},
                    timeout=(15, 180),
                )
            if resp.ok:
                data = resp.json()
                if data.get("status") == "ok":
                    page = data.get("data", {}).get("downloadPage")
                    if isinstance(page, str) and page.startswith("https://"):
                        return page
        except Exception:
            pass
    try:
        with file_path.open("rb") as fh:
            resp = requests.post(
                "https://litterbox.catbox.moe/resources/internals/api.php",
                data={"reqtype": "fileupload", "time": "12h"},
                files={"fileToUpload": (file_path.name, fh, "application/octet-stream")},
                timeout=(15, 180),
            )
        if resp.ok and resp.text.strip().startswith("https://"):
            return resp.text.strip()
    except Exception:
        pass
    return None


def deliver_file(
    bot_token: str,
    api_id: int | None,
    api_hash: str,
    gofile_token: str,
    chat_id: int,
    job_id: int,
    file_path: Path,
    display_name: str,
    delivery_mode: str,
    is_en: bool,
    progress: TelegramProgress,
    storage_channel_id: str | None,
    cache_in_channel: bool,
) -> tuple[int | None, str | None, str | None, bool]:
    file_size = file_path.stat().st_size
    if file_size <= 0:
        raise DriveUserError(
            "empty_file",
            "فایل دانلودشده خالی (۰ بایت) است و تلگرام امکان ارسال فایل خالی را ندارد.",
            "Downloaded file is empty (0 bytes) and cannot be sent via Telegram.",
        )
    size_str = format_bytes(file_size)
    name_esc = html.escape(display_name)
    reply_markup = build_result_keyboard(job_id, is_en)

    bot_api_caption = (
        f'<tg-emoji emoji-id="5235695112419303615">🎁</tg-emoji> <b>Drive File Ready!</b>\n\n'
        f'<tg-emoji emoji-id="5298853345241358103">📁</tg-emoji> <b>{name_esc}</b> ({size_str})'
        if is_en
        else f'<tg-emoji emoji-id="5235695112419303615">🎁</tg-emoji> <b>فایل گوگل درایو آماده شد!</b>\n\n'
        f'<tg-emoji emoji-id="5298853345241358103">📁</tg-emoji> <b>{name_esc}</b> ({size_str})'
    )
    mtproto_caption = (
        f"🎁 <b>Drive File Ready!</b>\n\n📁 <b>{name_esc}</b> ({size_str})"
        if is_en
        else f"🎁 <b>فایل گوگل درایو آماده شد!</b>\n\n📁 <b>{name_esc}</b> ({size_str})"
    )

    if delivery_mode != "link_only":
        if file_size <= BOT_API_MAX_BYTES:
            progress.update(
                "🚀 Sending file to Telegram..." if is_en else "🚀 در حال ارسال فایل به تلگرام...",
                80,
                force=True,
            )
            try:
                t_ul = time.monotonic()
                msg_id, file_id = send_via_bot_api(bot_token, chat_id, file_path, bot_api_caption, reply_markup)
                print(f"[Drive] Delivered ({size_str}) in {time.monotonic() - t_ul:.1f}s", flush=True)
                return msg_id, file_id, None, False
            except Exception as exc:
                print(f"[Drive] Primary upload failed ({type(exc).__name__}), trying backup upload", flush=True)

        # Used for >49.5 MB files AND as backup if primary Bot API upload hits a transient error
        if api_id and api_hash:
            progress.update(
                "🚀 Uploading file to Telegram..." if is_en else "🚀 در حال ارسال فایل به تلگرام...",
                62,
                force=True,
            )
            try:
                t_ul = time.monotonic()
                msg_id, file_id, already_mirrored, used_conns = asyncio.run(
                    send_via_mtproto(
                        api_id=api_id,
                        api_hash=api_hash,
                        bot_token=bot_token,
                        chat_id=chat_id,
                        file_path=file_path,
                        caption_plain_html=mtproto_caption,
                        reply_markup=reply_markup,
                        progress=progress,
                        storage_channel_id=storage_channel_id,
                        cache_in_channel=cache_in_channel,
                    )
                )
                ul_s = time.monotonic() - t_ul
                mbps = (file_size / (1024 * 1024)) / max(0.1, ul_s)
                print(f"[Drive] Delivered ({size_str}, {used_conns}x) in {ul_s:.1f}s ({mbps:.1f} MB/s)", flush=True)
                return msg_id, file_id, None, already_mirrored
            except Exception as exc:
                print(f"[Drive] Direct upload fallback ({type(exc).__name__})", flush=True)
        else:
            print("[Drive] Large file fallback to direct link", flush=True)

    progress.update(
        "🌐 Uploading temporary direct download link..." if is_en else "🌐 در حال ساخت لینک مستقیم دانلود...",
        82,
        force=True,
    )
    temp_url = upload_to_temp_host(file_path, gofile_token)
    if not temp_url:
        raise DriveUserError(
            "upload_failed",
            "آپلود فایل ناموفق بود. لطفاً دوباره امتحان کنید.",
            "File upload failed. Please try again.",
        )

    link_text = (
        f"🎁 <b>Drive File Ready (Direct Link)</b>\n\n📁 <b>{name_esc}</b> ({size_str})"
        if is_en
        else f"🎁 <b>فایل گوگل درایو آماده شد (لینک مستقیم)</b>\n\n📁 <b>{name_esc}</b> ({size_str})"
    )
    resp = requests.post(
        f"{TG_API_BASE}{bot_token}/sendMessage",
        json={
            "chat_id": chat_id,
            "text": link_text,
            "parse_mode": "HTML",
            "reply_markup": build_result_keyboard(job_id, is_en, direct_url=temp_url),
        },
        timeout=15,
    )
    if not resp.ok:
        raise RuntimeError(f"Failed to send temp link message: {resp.status_code}")
    print(f"[Drive] Delivered via direct link ({size_str})", flush=True)
    return None, None, temp_url, False


def post_callback(
    worker_base: str,
    callback_secret: str,
    marker_dir: str,
    job_id: int,
    status: str,
    file_size: int | None = None,
    file_id: str | None = None,
    temp_link: str | None = None,
    error_msg: str | None = None,
    already_mirrored: bool = False,
    sent_msg_ids: list[int] | None = None,
) -> None:
    payload: dict[str, Any] = {
        "job_id": job_id,
        "status": status,
        "archive_format": "zip",
        "filename_format": "ch_title",
        "already_mirrored": already_mirrored,
    }
    if file_size is not None:
        payload["file_size"] = file_size
    if file_id:
        payload["file_id"] = file_id
    if temp_link:
        payload["temp_link"] = temp_link
    if error_msg:
        payload["error_msg"] = error_msg[:400]
    if sent_msg_ids:
        payload["sent_msg_ids"] = sent_msg_ids

    try:
        requests.post(
            f"{worker_base.rstrip('/')}/api/download-callback",
            headers={"Authorization": f"Bearer {callback_secret}", "Content-Type": "application/json"},
            json=payload,
            timeout=15,
        )
    except Exception:
        pass
    if marker_dir:
        try:
            Path(marker_dir).mkdir(parents=True, exist_ok=True)
            (Path(marker_dir) / f"amodl_cb_sent_{job_id}.marker").write_text("ok")
        except Exception:
            pass


def build_zip_archive(staging_dir: Path, zip_path: Path, max_bytes: int) -> int:
    with zipfile.ZipFile(zip_path, "w") as zf:
        for file_path in sorted(staging_dir.rglob("*")):
            if not file_path.is_file():
                continue
            arcname = file_path.relative_to(staging_dir).as_posix()
            compress = (
                zipfile.ZIP_STORED
                if file_path.suffix.lower() in INCOMPRESSIBLE_EXTS
                else zipfile.ZIP_DEFLATED
            )
            zf.write(file_path, arcname=arcname, compress_type=compress)
    size = zip_path.stat().st_size
    if size > max_bytes:
        max_mb = max_bytes // (1024 * 1024)
        raise DriveUserError(
            "too_large",
            f"حجم فایل ZIP نهایی ({format_bytes(size)}) از سقف مجاز ({max_mb} مگابایت) بیشتر شد.",
            f"Final ZIP archive ({format_bytes(size)}) exceeds the {max_mb} MB limit.",
        )
    return size


def main() -> int:
    job_id_str = (os.environ.get("DRIVE_JOB_ID") or "").strip()
    bot_token = (os.environ.get("TELEGRAM_BOT_TOKEN") or "").strip()
    callback_secret = (os.environ.get("CALLBACK_SECRET") or bot_token).strip()
    worker_base = (os.environ.get("WORKER_BASE_URL") or DEFAULT_WORKER_BASE).strip()
    gofile_token = (os.environ.get("GOFILE_API_TOKEN") or "").strip()
    drive_api_key = (os.environ.get("GOOGLE_DRIVE_API_KEY") or "").strip()
    marker_dir = (os.environ.get("AMODL_CALLBACK_MARKER_DIR") or "").strip()

    api_id_raw = (os.environ.get("TELEGRAM_API_ID") or "").strip()
    api_id = int(api_id_raw) if api_id_raw.isdigit() and int(api_id_raw) > 0 else None
    api_hash = (os.environ.get("TELEGRAM_API_HASH") or "").strip()

    if not job_id_str.isdigit() or not bot_token:
        print("[Drive] Missing DRIVE_JOB_ID or TELEGRAM_BOT_TOKEN")
        return 1

    job_id = int(job_id_str)
    print(f"[Drive] Starting job #{job_id}")

    try:
        meta_resp = requests.get(
            f"{worker_base.rstrip('/')}/api/runner/drive-job",
            params={"job_id": job_id},
            headers={"Authorization": f"Bearer {callback_secret}"},
            timeout=15,
        )
        meta_resp.raise_for_status()
        meta = meta_resp.json()
        if not meta.get("ok") or not isinstance(meta.get("payload"), dict):
            raise RuntimeError("Invalid drive-job payload")
    except Exception as exc:
        print(f"[Drive] Failed to fetch job payload: {type(exc).__name__}")
        post_callback(worker_base, callback_secret, marker_dir, job_id, "failed", error_msg="Failed to fetch Drive job payload")
        return 1

    payload = meta["payload"]
    storage_channel_id = meta.get("storage_channel_id")
    chat_id = int(payload["chat_id"])
    status_msg_id = int(payload["status_msg_id"]) if payload.get("status_msg_id") else None
    is_en = payload.get("lang") == "en"
    mode = str(payload.get("mode") or "single")
    title = str(payload.get("title") or "Google Drive")
    archive_name = sanitize_filename(str(payload.get("archive_name") or f"{title}.zip"), "drive_archive.zip")
    if not archive_name.lower().endswith(".zip"):
        archive_name += ".zip"
    max_bytes = min(int(payload.get("max_bytes") or DEFAULT_MAX_BYTES), DEFAULT_MAX_BYTES)
    delivery_mode = str(payload.get("delivery_mode") or "auto")
    raw_items = payload.get("items") or []

    progress = TelegramProgress(bot_token, chat_id, status_msg_id, title, is_en)
    session = requests.Session()
    session.headers.update({"User-Agent": DEFAULT_USER_AGENT, "Accept-Language": "en-US,en;q=0.9"})

    work_dir = Path(tempfile.mkdtemp(prefix="amodl_drive_"))
    try:
        progress.update(
            "🔍 Preparing Google Drive files..." if is_en else "🔍 در حال آماده‌سازی فایل‌های گوگل درایو...",
            10,
            force=True,
        )
        files = expand_items(session, raw_items, max_bytes, api_key=drive_api_key)
        if not files:
            raise DriveUserError(
                "empty_folder",
                "هیچ فایل قابل دانلودی در این لینک پیدا نشد.",
                "No downloadable files were found in this link.",
            )
        print(f"[Drive] Job #{job_id}: mode={mode}, files={len(files)}", flush=True)

        if mode == "single":
            t_dl = time.monotonic()
            progress.update(
                "⬇️ Downloading from Google Drive..." if is_en else "⬇️ در حال دانلود از گوگل درایو...",
                30,
                force=True,
            )
            dl_path, written = download_drive_file(session, files[0], work_dir, max_bytes, max_bytes, api_key=drive_api_key)
            print(f"[Drive] Job #{job_id}: single dl={time.monotonic() - t_dl:.1f}s ({format_bytes(written)})", flush=True)
            msg_id, file_id, temp_link, mirrored = deliver_file(
                bot_token=bot_token,
                api_id=api_id,
                api_hash=api_hash,
                gofile_token=gofile_token,
                chat_id=chat_id,
                job_id=job_id,
                file_path=dl_path,
                display_name=dl_path.name,
                delivery_mode=delivery_mode,
                is_en=is_en,
                progress=progress,
                storage_channel_id=storage_channel_id,
                cache_in_channel=True,
            )
            progress.delete()
            post_callback(
                worker_base, callback_secret, marker_dir, job_id, "completed",
                file_size=written, file_id=file_id, temp_link=temp_link, already_mirrored=mirrored,
                sent_msg_ids=[msg_id] if msg_id else None,
            )
            return 0

        if mode == "zip":
            staging = work_dir / "stage"
            staging.mkdir(parents=True, exist_ok=True)
            t_dl = time.monotonic()
            progress.update(
                f"⬇️ Downloading {len(files)} file(s) in parallel..."
                if is_en
                else f"⬇️ در حال دانلود موازی {len(files)} فایل...",
                15,
                force=True,
            )
            total_downloaded = download_files_parallel(files, staging, max_bytes, drive_api_key, progress, is_en)
            dl_s = time.monotonic() - t_dl

            t_zip = time.monotonic()
            progress.update(
                "📦 Packing ZIP archive..." if is_en else "📦 در حال ساخت فایل ZIP...",
                55,
                force=True,
            )
            zip_path = work_dir / archive_name
            zip_size = build_zip_archive(staging, zip_path, max_bytes)
            zip_s = time.monotonic() - t_zip
            print(
                f"[Drive] Job #{job_id}: dl={dl_s:.1f}s ({format_bytes(total_downloaded)}) zip={zip_s:.1f}s ({format_bytes(zip_size)})",
                flush=True,
            )
            msg_id, file_id, temp_link, mirrored = deliver_file(
                bot_token=bot_token,
                api_id=api_id,
                api_hash=api_hash,
                gofile_token=gofile_token,
                chat_id=chat_id,
                job_id=job_id,
                file_path=zip_path,
                display_name=archive_name,
                delivery_mode=delivery_mode,
                is_en=is_en,
                progress=progress,
                storage_channel_id=storage_channel_id,
                cache_in_channel=False,
            )
            progress.delete()
            post_callback(
                worker_base, callback_secret, marker_dir, job_id, "completed",
                file_size=zip_size, file_id=file_id, temp_link=temp_link, already_mirrored=mirrored,
                sent_msg_ids=[msg_id] if msg_id else None,
            )
            return 0

        # mode == "separate"
        total_sent_bytes = 0
        last_temp_link: str | None = None
        sent_ids: list[int] = []
        for idx, rf in enumerate(files, start=1):
            pct = 15 + int(((idx - 1) / max(1, len(files))) * 75)
            progress.update(
                f"⬇️ Downloading & sending file {idx}/{len(files)}..."
                if is_en
                else f"⬇️ در حال دانلود و ارسال فایل {idx} از {len(files)}...",
                pct,
                force=True,
            )
            dl_path, written = download_drive_file(session, rf, work_dir, max_bytes, max_bytes, api_key=drive_api_key)
            mid, _fid, tlink, _mir = deliver_file(
                bot_token=bot_token,
                api_id=api_id,
                api_hash=api_hash,
                gofile_token=gofile_token,
                chat_id=chat_id,
                job_id=job_id,
                file_path=dl_path,
                display_name=dl_path.name,
                delivery_mode=delivery_mode,
                is_en=is_en,
                progress=progress,
                storage_channel_id=storage_channel_id,
                cache_in_channel=False,
            )
            dl_path.unlink(missing_ok=True)
            total_sent_bytes += written
            if mid:
                sent_ids.append(mid)
            if tlink:
                last_temp_link = tlink

        progress.delete()
        post_callback(
            worker_base, callback_secret, marker_dir, job_id, "completed",
            file_size=total_sent_bytes, temp_link=last_temp_link,
            sent_msg_ids=sent_ids or None,
        )
        return 0

    except DriveUserError as err:
        user_msg = err.en if is_en else err.fa
        print(f"[Drive] Job #{job_id} user error: {err.code}", flush=True)
        progress.show_error(user_msg)
        post_callback(worker_base, callback_secret, marker_dir, job_id, "failed", error_msg=user_msg)
        return 0
    except Exception as exc:
        print(f"[Drive] Job #{job_id} unexpected error: {type(exc).__name__}", flush=True)
        user_msg = (
            "An error occurred while downloading from Google Drive. Please try again."
            if is_en
            else "خطایی در دانلود از گوگل درایو رخ داد. لطفاً دوباره امتحان کنید."
        )
        progress.show_error(user_msg)
        post_callback(worker_base, callback_secret, marker_dir, job_id, "failed", error_msg=f"Drive error: {type(exc).__name__}")
        return 1
    finally:
        shutil.rmtree(work_dir, ignore_errors=True)
        session.close()


if __name__ == "__main__":
    sys.exit(main())
