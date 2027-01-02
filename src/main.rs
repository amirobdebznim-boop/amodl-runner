use chrono::Utc;
use clap::Parser;
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ExtendedColorType, GenericImage, ImageFormat, RgbaImage};
use regex::Regex;
use reqwest::{multipart, Client};
use scraper::{Html, Selector};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio::sync::{Mutex, Semaphore};
use url::Url;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/133.0.0.0 Safari/537.36";

static AD_IMG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:logo|banner|discord|patreon|donation|avatar|advertisement)\b|/ads/|\bads\b|[._-]ads[._-]").unwrap()
});

static MANGADEX_RE1: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)chapter/([0-9a-f-]{36})").unwrap()
});

static MANGADEX_RE2: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)([0-9a-f-]{36})").unwrap()
});

static VALIR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:\\"|")imageUrl(?:\\"|")\s*:\s*(?:\\"|")((?:https?:|/)[^"\\\s]+)"#).unwrap()
});

static NEXT_SERIES_IMG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:https?://[^\s"'\\<>]+)?(?:/uploads|/images)/series/[^\s"'\\<>]+?\.(?:webp|jpg|jpeg|png|avif)(?:\?[^\s"'\\<>]*)?"#).unwrap()
});

static AJAX_RE_CH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:\\"|")chapter(?:\\"|")\s*:\s*\{[^}]*(?:\\"|")id(?:\\"|")\s*:\s*(?:\\"|")([a-z0-9-]+)(?:\\"|")"#).unwrap()
});

static AJAX_RE_FALLBACK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:chapterId|chapter_id)[=:"']([a-z0-9-]+)"#).unwrap()
});

static LOCK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:this chapter is locked|chapter is locked|\blocked chapter\b|premium chapter|please purchase it to read|unlock to continue reading|sign in to unlock|unlocking grants permanent access|unlock this (?:exciting )?chapter|unlock\s+(?:it|this(?:\s+exciting)?\s+chapter)\s+with\s+coins?|unlock(?:s)? for \d+ coins?|cost to unlock|fast pass chapter|early access chapter|get coins to unlock|coins to read|(?:\\"|")isRedacted(?:\\"|")\s*:\s*true)"#).unwrap()
});

static LOCKED_ISSUE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\blocked chapter issue\b").unwrap()
});

static LUNATOONS_LOCK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)__READER_LOCKED__\s*=\s*true\b").unwrap()
});

static LUACOMIC_PAID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:\\"|")price(?:\\"|")\s*:\s*[1-9]\d*"#).unwrap()
});

fn is_clean_html_locked(html: &str) -> bool {
    let no_scripts = SCRIPT_STYLE_RX.replace_all(html, "");
    let clean = LOCKED_ISSUE_RE.replace_all(&no_scripts, "");
    LOCK_RE.is_match(&clean)
}

fn should_prefer_worker_pages(url: &str) -> bool {
    Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_lowercase()))
        .is_some_and(|h| {
            [
                "lusterscans.com",
                "mistscans.org",
                "mgread.io",
                "lunatoons.net",
                "lunatoons.org",
                "roliascan.com",
                "stonescape.xyz",
                "rumanhua2.com",
                "dumanwu.com",
                "dumanwu1.com",
                "nyxscans.com",
                "luacomic.org",
                "mangabuff.ru",
                "aquamanga.io",
            ]
            .iter()
            .any(|&d| h == d || h.ends_with(&format!(".{d}")))
        })
}

static PREM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:-\s*premium\b|\bearly access\b|\[premium\]|\(premium\)|\bpremium chapter\b)").unwrap()
});

static MADARA_LOCK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)locked chapter|cost to unlock|unlock this exciting chapter|get coins").unwrap()
});

static FEAT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)featured|chapter-featured").unwrap()
});

static SCRIPT_STYLE_RX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<(?:script|style)\b[^>]*>.*?</(?:script|style)>").unwrap()
});

static SANITIZE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"[\\/*?:"<>|\r\n\t]+"#).unwrap()
});

static DATE_TIME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s*[-–—:]\s*(?:\d+\s+(?:hours?|hrs?|mins?|minutes?|days?|weeks?|months?|years?|secs?|seconds?)\s+ago|just\s+now|yesterday|last\s+week|last\s+month|[a-z]+\s+\d{1,2}(?:,?\s*\d{4})?|\d{4}[-/.]\d{1,2}[-/.]\d{1,2}|\d{1,2}[-/.]\d{1,2}[-/.]\d{2,4}).*").unwrap()
});

static CH_EXTRACT_RE1: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:chapter|episode|ch)[-_/]?(\d+(?:\.\d+)?)").unwrap()
});

static CH_EXTRACT_RE2: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:[?&](?:chapter|ch|episode|ep|no)=|/c|/|_)(\d+(?:\.\d+)?)(?:\.html|/|$)").unwrap()
});

static CH_KEYWORD_NUM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:chapter|ch\.?|episode|ep\.?|چپتر|قسمت|فصل)\s*(\d+(?:\.\d+)?)").unwrap()
});

static FIRST_NUM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(\d+(?:\.\d+)?)").unwrap()
});

static DUP_CH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)/chapter[-_]?(\d+(?:\.\d+)?)/chapter[-_]?(\d+(?:\.\d+)?)/?$").unwrap()
});

static CW_PAGES_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"id=["']cwPages["'][^>]*>([^<]+)</script>"#).unwrap()
});

fn normalize_chapter_url(url: &str) -> String {
    let mut normalized = url.trim().to_string();
    if let Some(caps) = DUP_CH_RE.captures(&normalized) {
        if caps.get(1).map(|m| m.as_str()) == caps.get(2).map(|m| m.as_str()) {
            normalized = DUP_CH_RE.replace(&normalized, "/chapter-$1").to_string();
        }
    }
    if let Ok(mut parsed) = Url::parse(&normalized) {
        if let Some(host) = parsed.host_str().map(|h| h.to_lowercase()) {
            let bare = host.strip_prefix("www.").unwrap_or(&host);
            if bare == "dumanwu1.com" || bare == "rumanhua2.com" {
                let _ = parsed.set_scheme("http");
                return parsed.to_string();
            }
            if bare == "lunatoons.org" {
                let _ = parsed.set_scheme("https");
                let _ = parsed.set_host(Some("lunatoons.net"));
                return parsed.to_string();
            }
        }
    }
    normalized
}


#[derive(Parser, Debug, Clone)]
#[command(about = "AmoDL Telegram Downloader")]
struct Args {
    #[arg(long)]
    chat_id: String,

    #[arg(long)]
    chapter_url: String,

    #[arg(long, default_value = "Manga Chapter")]
    title: String,

    #[arg(long, default_value = "Chapter")]
    label: String,

    #[arg(long, default_value = "0")]
    job_id: String,

    #[arg(long, default_value = "")]
    status_msg_id: String,

    #[arg(long, default_value = "zip", value_parser = ["cbz", "zip"])]
    format: String,

    #[arg(long, default_value = "auto", value_parser = ["auto", "link_only"])]
    delivery_mode: String,

    #[arg(long, env = "TELEGRAM_BOT_TOKEN", default_value = "")]
    bot_token: String,

    #[arg(long, env = "BOT_API_BASE", default_value = "https://api.telegram.org")]
    api_base: String,

    #[arg(long, env = "GOFILE_API_TOKEN", default_value = "")]
    gofile_token: String,

    #[arg(long, default_value = "")]
    callback_url: String,

    #[arg(long, default_value = "fa")]
    lang: String,

    #[arg(long, default_value = "ch_title", value_parser = ["ch_title", "ch_only"])]
    filename_format: String,

    #[arg(long, default_value_t = false)]
    resolve_manga: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct FragmentPart {
    url: String,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct FragmentLayout {
    w: u32,
    h: u32,
    parts: Vec<FragmentPart>,
}

#[derive(Debug, Clone, PartialEq)]
enum PageItem {
    Single(String),
    Strips(Vec<String>),
    Fragments(FragmentLayout),
    ScrambledGrid {
        url: String,
        grid_size: u32,
        perm: Vec<usize>,
    },
}

#[derive(Debug)]
#[allow(dead_code)]
enum AppError {
    ChapterLocked(String),
    CloudflareBlocked(String),
    Other(String),
}

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AppError::ChapterLocked(m) | AppError::CloudflareBlocked(m) | AppError::Other(m) => {
                write!(f, "{m}")
            }
        }
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

fn format_with_commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (count, c) in s.chars().rev().enumerate() {
        if count > 0 && count % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out.chars().rev().collect()
}

#[allow(clippy::too_many_arguments)]
fn build_final_log(
    job_id: i64,
    chat_id: &str,
    title: &str,
    label: &str,
    chapter_url: &str,
    archive_format: &str,
    delivery_mode: &str,
    status: &str,
    duration_sec: f64,
    pages_found: usize,
    images_downloaded: usize,
    file_size: Option<u64>,
    error_msg: Option<&str>,
    traceback_str: Option<&str>,
) -> String {
    let size_str = file_size
        .map(|s| format!("{} bytes", format_with_commas(s)))
        .unwrap_or_else(|| "N/A".to_string());
    let now_str = Utc::now().format("%Y-%m-%d %H:%M:%S UTC").to_string();
    let summary = error_msg.unwrap_or("Download completed and delivered successfully.");

    let mut lines = vec![
        "=== AmoDL Final Download Report ===".to_string(),
        format!("Job ID: {job_id}"),
        format!("Chat ID: {chat_id}"),
        format!("Title: {title}"),
        format!("Chapter: {label}"),
        format!("URL: {chapter_url}"),
        format!("Format: {} | Delivery: {delivery_mode}", archive_format.to_uppercase()),
        format!("Status: {}", status.to_uppercase()),
        format!("Duration: {duration_sec:.1}s"),
        format!("Pages Discovered: {pages_found}"),
        format!("Pages Downloaded: {images_downloaded}"),
        format!("File Size: {size_str}"),
        format!("Timestamp: {now_str}"),
        String::new(),
        "--- [Result Summary] ---".to_string(),
        summary.to_string(),
    ];

    if let Some(tb) = traceback_str {
        if !tb.trim().is_empty() {
            lines.push(String::new());
            lines.push("--- [Traceback / Diagnostics] ---".to_string());
            lines.push(tb.trim().to_string());
        }
    }
    lines.join("\n")
}

// ─────────────────────────────────────────────────────────────────────────────
// 1. Manifest Loader & Page Extractor
// ─────────────────────────────────────────────────────────────────────────────

fn load_manifests(repo_root: &Path) -> Vec<Value> {
    let pattern = repo_root
        .join("resources")
        .join("extensions")
        .join("*.pcext.json");
    let mut manifests = Vec::new();
    if let Ok(paths) = glob::glob(&pattern.to_string_lossy()) {
        for entry in paths.flatten() {
            match fs::read_to_string(&entry)
                .and_then(|s| serde_json::from_str::<Value>(&s).map_err(Into::into))
            {
                Ok(data) => manifests.push(data),
                Err(e) => eprintln!("Error loading {}: {e}", entry.display()),
            }
        }
    }
    manifests
}

fn clean_host(url_str: &str) -> Option<String> {
    let parsed = Url::parse(url_str).ok()?;
    let host = parsed.host_str()?.to_lowercase();
    Some(host.strip_prefix("www.").unwrap_or(&host).to_string())
}

fn host_matches(host: &str, candidate: &str) -> bool {
    !candidate.is_empty() && (host == candidate || host.ends_with(&format!(".{candidate}")))
}

fn find_matching_manifest<'a>(manifests: &'a [Value], chapter_url: &str) -> Option<&'a Value> {
    let host = clean_host(chapter_url)?;
    for m in manifests {
        if let Some(mid) = m.get("id").and_then(|v| v.as_str()) {
            if host_matches(&host, &mid.to_lowercase()) {
                return Some(m);
            }
        }
        if let Some(base_url) = m.get("baseUrl").and_then(|v| v.as_str()) {
            if let Some(base_host) = clean_host(base_url) {
                if host_matches(&host, &base_host) {
                    return Some(m);
                }
            }
        }
        if let Some(alt_urls) = m.pointer("/config/alt_urls").and_then(|v| v.as_array()) {
            for alt in alt_urls.iter().filter_map(|v| v.as_str()) {
                if let Some(alt_host) = clean_host(alt) {
                    if host_matches(&host, &alt_host) {
                        return Some(m);
                    }
                }
            }
        }
    }
    None
}

fn dedup_strings(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|x| seen.insert(x.clone()))
        .collect()
}

// ─────────────────────────────────────────────────────────────────────────────
// Comix (comix.li / comix.st / comix.ws, formerly comix.to)
//
// Pages come from GET /api/v1/chapters/{id}?v=0&w=0 signed with a `_` token
// under a per-build key (kid + 1088 bytes of material) that the site's
// secure-<build>-*.js chunk builds; answers are X-Enc: 3 (2-byte rotation +
// raw deflate under a rotating XOR mask). Protocol facts were cross-checked
// against the Keiyoushi extension's SiteKey/SecureKey (Apache-2.0).
//
// Unlike other clients, the key is NOT read by executing the site's chunk:
// the material segments sit in the chunk as plain fields and the segment
// table is a VM function blob that is decoded statically below (custom
// base64, XOR key derivation, RE blob parse, opcode un-permutation). Every
// stage validates and fails closed, so a build that changes the VM constants
// yields a clear error instead of a wrong key. Site code is never executed.
// ─────────────────────────────────────────────────────────────────────────────

const COMIX_HOSTS: [&str; 4] = ["comix.li", "comix.st", "comix.ws", "comix.to"];
const COMIX_MATERIAL_SIZE: usize = 1088;
const COMIX_MASK_SIZE: usize = 1024;

fn is_comix_host(host: &str) -> bool {
    COMIX_HOSTS.iter().any(|d| host_matches(host, d))
}

fn comix_origin_for_host(host: &str) -> &'static str {
    if host_matches(host, "comix.st") {
        "https://comix.st"
    } else if host_matches(host, "comix.ws") {
        "https://comix.ws"
    } else {
        "https://comix.li"
    }
}

/// Parses /title/{hid}[-slug]/{chapterId}[-chapter-n] on a Comix host.
/// Returns (api_origin, hid, chapter_id); comix.to links are served from
/// comix.li because comix.to only shows the domain-move page now.
fn parse_comix_chapter_url(chapter_url: &str) -> Option<(String, String, String)> {
    let parsed = Url::parse(chapter_url).ok()?;
    let host = parsed.host_str()?.to_lowercase();
    if !is_comix_host(&host) {
        return None;
    }
    let re = Regex::new(r"^/title/([0-9a-z]{2,8})(?:-[^/]*)?/([0-9]{1,12})(?:-[^/]*)?/?$")
        .expect("constant pattern");
    let path = parsed.path().to_lowercase();
    let caps = re.captures(&path)?;
    Some((
        comix_origin_for_host(&host).to_string(),
        caps[1].to_string(),
        caps[2].to_string(),
    ))
}

/// Parses /title/{hid}[-slug]/chapter-{num} on a Comix host (used when the
/// worker cannot query the chapter list API itself).
fn parse_comix_chapter_number_url(chapter_url: &str) -> Option<(String, String, f64)> {
    let parsed = Url::parse(chapter_url).ok()?;
    let host = parsed.host_str()?.to_lowercase();
    if !is_comix_host(&host) {
        return None;
    }
    let re = Regex::new(r"^/title/([0-9a-z]{2,8})(?:-[^/]*)?/chapter-(\d+(?:\.\d+)?)/?$")
        .expect("constant pattern");
    let path = parsed.path().to_lowercase();
    let caps = re.captures(&path)?;
    let num: f64 = caps[2].parse().ok()?;
    if !num.is_finite() || num < 0.0 {
        return None;
    }
    Some((
        comix_origin_for_host(&host).to_string(),
        caps[1].to_string(),
        num,
    ))
}

#[derive(Clone)]
struct ComixKey {
    kid: String,
    material: Vec<u8>,
}

fn comix_sha256_compress(state: &mut [u32; 8], block: &[u8; 64]) {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut w = [0u32; 64];
    for t in 0..16 {
        w[t] = u32::from_be_bytes([
            block[t * 4],
            block[t * 4 + 1],
            block[t * 4 + 2],
            block[t * 4 + 3],
        ]);
    }
    for t in 16..64 {
        let s0 = w[t - 15].rotate_right(7) ^ w[t - 15].rotate_right(18) ^ (w[t - 15] >> 3);
        let s1 = w[t - 2].rotate_right(17) ^ w[t - 2].rotate_right(19) ^ (w[t - 2] >> 10);
        w[t] = w[t - 16]
            .wrapping_add(s0)
            .wrapping_add(w[t - 7])
            .wrapping_add(s1);
    }
    let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h) = (
        state[0], state[1], state[2], state[3], state[4], state[5], state[6], state[7],
    );
    for t in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let t1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(K[t])
            .wrapping_add(w[t]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    for (slot, v) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
        *slot = slot.wrapping_add(v);
    }
}

/// SHA-256 continuing from a pre-absorbed state (one 64-byte block already
/// compressed into `state_bytes`); `total_len` counts that block too.
fn comix_sha256_from(state_bytes: &[u8], msg: &[u8], total_len: usize) -> [u8; 32] {
    let mut data = msg.to_vec();
    data.push(0x80);
    while (total_len + data.len() - msg.len()) % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&((total_len as u64) * 8).to_be_bytes());
    let mut state = [0u32; 8];
    for i in 0..8 {
        state[i] = u32::from_be_bytes([
            state_bytes[i * 4],
            state_bytes[i * 4 + 1],
            state_bytes[i * 4 + 2],
            state_bytes[i * 4 + 3],
        ]);
    }
    for block in data.as_chunks::<64>().0 {
        comix_sha256_compress(&mut state, block);
    }
    let mut out = [0u8; 32];
    for i in 0..8 {
        out[i * 4..i * 4 + 4].copy_from_slice(&state[i].to_be_bytes());
    }
    out
}

fn comix_sign(key: &ComixKey, path: &str, params: &[(String, String)]) -> String {
    let mut entries: Vec<String> = params
        .iter()
        .filter(|(k, _)| k != "_")
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    entries.sort();
    let canonical = if entries.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{}", entries.join("&"))
    };
    let msg = format!("z|{canonical}");
    let inner = comix_sha256_from(&key.material[0..32], msg.as_bytes(), 64 + msg.len());
    let outer = comix_sha256_from(&key.material[32..64], &inner, 64 + 32);
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    format!("{}~{}", key.kid, URL_SAFE_NO_PAD.encode(&outer[..12]))
}

fn comix_decrypt(key: &ComixKey, body: &[u8], limit: usize) -> Result<Vec<u8>, String> {
    if body.len() < 2 {
        return Err("پاسخ رمزگذاری‌شده Comix کوتاه‌تر از ۲ بایت است".to_string());
    }
    let rotation = (u16::from_be_bytes([body[0], body[1]]) as usize) % COMIX_MASK_SIZE;
    let mask = &key.material[64..64 + COMIX_MASK_SIZE];
    let deflated: Vec<u8> = body[2..]
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ mask[(rotation + i) % COMIX_MASK_SIZE])
        .collect();
    use std::io::Read as _;
    let mut decoder = flate2::read::DeflateDecoder::new(&deflated[..]);
    let mut out = Vec::new();
    decoder
        .by_ref()
        .take(limit as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| format!("رمزگشایی پاسخ Comix ناموفق بود: {e}"))?;
    if out.len() > limit {
        return Err("پاسخ Comix از سقف اندازه مجاز بزرگ‌تر است".to_string());
    }
    Ok(out)
}

fn comix_parse_pages(payload: &Value, hid: &str) -> Result<Vec<PageItem>, AppError> {
    let result = payload.get("result").unwrap_or(payload);
    if let Some(url) = result.get("url").and_then(|v| v.as_str()) {
        if let Some(owner) = url
            .strip_prefix("/title/")
            .and_then(|rest| rest.split(['-', '/']).next())
        {
            if !owner.is_empty() && owner != hid {
                return Err(AppError::Other(
                    "این چپتر Comix متعلق به مانگای دیگری است".to_string(),
                ));
            }
        }
    }
    let pages = result
        .get("pages")
        .ok_or_else(|| AppError::Other("پاسخ Comix فهرست صفحه‌ها را ندارد".to_string()))?;
    let base = pages
        .get("baseUrl")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim_end_matches('/');
    let items = pages
        .get("items")
        .and_then(|v| v.as_array())
        .ok_or_else(|| AppError::Other("پاسخ Comix فهرست صفحه‌ها را ندارد".to_string()))?;
    let mut out = Vec::new();
    for item in items {
        let Some(raw) = item.get("url").and_then(|v| v.as_str()) else {
            continue;
        };
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let url = if raw.starts_with("http://") || raw.starts_with("https://") {
            raw.to_string()
        } else {
            format!("{base}/{}", raw.trim_start_matches('/'))
        };
        out.push(PageItem::Single(url));
    }
    if out.is_empty() {
        return Err(AppError::Other(
            "Comix برای این چپتر هیچ صفحه‌ای برنگرداند (ممکن است قفل باشد)".to_string(),
        ));
    }
    Ok(out)
}

// --- Static key extraction from the secure chunk (no site code is run) ---

const COMIX_VM_ALPHA: &str = "Fq3fuG20gyH5wIjSibDZxC+dU6s/J4RPolk9zmNcELW8aMXTOArvQKhVY7Bptne1";
const COMIX_VM_STRKEY_MULT: i64 = 713405829;
const COMIX_VM_FLAGS_XOR: u32 = 4284820822;

fn comix_i32(x: i64) -> i32 {
    (x & 0xFFFF_FFFF) as u32 as i32
}

fn comix_vm_ow() -> u32 {
    fn step(dc: i64, dh: i64, shift: u32) -> i64 {
        let dc = comix_i32(dc ^ (((dc as u32) >> shift) as i64)) as i64;
        let v = dc * (65535 & dh) + ((comix_i32(dc * (dh >> 16)) as i64) << 16);
        (comix_i32(v) as u32) as i64
    }
    let dc = step(2799605470, 4048520463, 16);
    let dc = step(dc, 388256123, 13);
    comix_i32(dc ^ ((comix_i32(dc) >> 16) as i64)) as u32
}

/// Decodes a JS string literal starting at `pos` (a quote byte).
/// Returns (code points, position just past the closing quote).
fn comix_js_string(src: &[u8], pos: usize) -> Option<(Vec<u32>, usize)> {
    let quote = *src.get(pos)?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let mut i = pos + 1;
    let mut out: Vec<u32> = Vec::new();
    while i < src.len() {
        let b = src[i];
        if b == quote {
            return Some((out, i + 1));
        }
        if b == b'\n' {
            return None;
        }
        if b != b'\\' {
            // UTF-8 sequence
            let s = std::str::from_utf8(&src[i..]).ok()?;
            let ch = s.chars().next()?;
            out.push(ch as u32);
            i += ch.len_utf8();
            continue;
        }
        i += 1;
        let esc = *src.get(i)?;
        i += 1;
        match esc {
            b'n' => out.push(10),
            b'r' => out.push(13),
            b't' => out.push(9),
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'v' => out.push(11),
            b'0' => out.push(0),
            b'x' => {
                let hex = std::str::from_utf8(src.get(i..i + 2)?).ok()?;
                out.push(u32::from_str_radix(hex, 16).ok()?);
                i += 2;
            }
            b'u' => {
                if src.get(i) == Some(&b'{') {
                    let end = src[i..].iter().position(|&c| c == b'}')? + i;
                    let hex = std::str::from_utf8(&src[i + 1..end]).ok()?;
                    out.push(u32::from_str_radix(hex, 16).ok()?);
                    i = end + 1;
                } else {
                    let hex = std::str::from_utf8(src.get(i..i + 4)?).ok()?;
                    let mut cp = u32::from_str_radix(hex, 16).ok()?;
                    i += 4;
                    if (0xD800..0xDC00).contains(&cp)
                        && src.get(i) == Some(&b'\\')
                        && src.get(i + 1) == Some(&b'u')
                    {
                        let hex2 = std::str::from_utf8(src.get(i + 2..i + 6)?).ok()?;
                        let lo = u32::from_str_radix(hex2, 16).ok()?;
                        if (0xDC00..0xE000).contains(&lo) {
                            cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                            i += 6;
                        }
                    }
                    out.push(cp);
                }
            }
            b'\n' => {}
            other => out.push(other as u32),
        }
    }
    None
}

fn comix_codepoints_to_string(cps: &[u32]) -> Option<String> {
    cps.iter().map(|&cp| char::from_u32(cp)).collect()
}

enum ComixArrayElem {
    Str(String),
    Call(i64),
}

/// Tries to parse an array literal at `pos` ('[') whose elements are string
/// literals or single-number calls like `x(123)`. Returns elements and the
/// position just past ']'.
fn comix_js_array(src: &[u8], pos: usize) -> Option<(Vec<ComixArrayElem>, usize)> {
    if src.get(pos) != Some(&b'[') {
        return None;
    }
    let mut i = pos + 1;
    let mut elems = Vec::new();
    loop {
        while i < src.len() && src[i].is_ascii_whitespace() {
            i += 1;
        }
        match src.get(i) {
            Some(b']') => return Some((elems, i + 1)),
            Some(b'"') | Some(b'\'') => {
                let (cps, next) = comix_js_string(src, i)?;
                elems.push(ComixArrayElem::Str(comix_codepoints_to_string(&cps)?));
                i = next;
            }
            Some(b) if b.is_ascii_alphabetic() || *b == b'_' || *b == b'$' => {
                let start = i;
                while i < src.len()
                    && (src[i].is_ascii_alphanumeric() || src[i] == b'_' || src[i] == b'$')
                {
                    i += 1;
                }
                if src.get(i) != Some(&b'(') || start == i {
                    return None;
                }
                i += 1;
                let nstart = i;
                if src.get(i) == Some(&b'-') {
                    i += 1;
                }
                while i < src.len() && src[i].is_ascii_digit() {
                    i += 1;
                }
                if src.get(i) != Some(&b')') {
                    return None;
                }
                let n: i64 = std::str::from_utf8(&src[nstart..i]).ok()?.parse().ok()?;
                i += 1;
                elems.push(ComixArrayElem::Call(n));
            }
            _ => return None,
        }
        while i < src.len() && src[i].is_ascii_whitespace() {
            i += 1;
        }
        match src.get(i) {
            Some(b',') => i += 1,
            Some(b']') => return Some((elems, i + 1)),
            _ => return None,
        }
        if elems.len() > 4096 {
            return None;
        }
    }
}

fn comix_unrotate_pool(pool: &[String]) -> Result<Vec<String>, String> {
    if pool.len() <= (477 - 261) as usize {
        return Err("جدول رشته‌های Comix کوتاه‌تر از حد انتظار است؛ ساختار build عوض شده است".to_string());
    }
    fn lead_int(s: &str) -> f64 {
        let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            f64::NAN
        } else {
            digits.parse().unwrap_or(f64::NAN)
        }
    }
    for r in 0..pool.len() {
        let a: Vec<&String> = pool[r..].iter().chain(pool[..r].iter()).collect();
        let w = |idx: i64| lead_int(a[(idx - 261) as usize]);
        let v = w(440) / 1.0
            + w(338) / 2.0 * (-w(473) / 3.0)
            + -w(341) / 4.0
            + -w(311) / 5.0 * (w(477) / 6.0)
            + -w(465) / 7.0
            + w(386) / 8.0
            + w(411) / 9.0;
        if v == 849487.0 {
            return Ok(a.into_iter().cloned().collect());
        }
    }
    Err("چرخش جدول رشته‌های Comix پیدا نشد؛ ساختار build عوض شده است".to_string())
}

fn comix_vm_b64(s: &str) -> Result<Vec<u8>, String> {
    let bytes = s.as_bytes();
    if bytes.len() % 4 != 0 || bytes.is_empty() {
        return Err("داده رمزگذاری‌شده Comix طول معتبر ندارد".to_string());
    }
    let mut table = [255u8; 128];
    for (i, c) in COMIX_VM_ALPHA.bytes().enumerate() {
        table[c as usize] = i as u8;
    }
    let pad = if bytes[bytes.len() - 1] != b'=' {
        0
    } else if bytes[bytes.len() - 2] == b'=' {
        2
    } else {
        1
    };
    let mut out = vec![0u8; 3 * bytes.len() / 4 - pad];
    let mut x2 = 0usize;
    for chunk in bytes.as_chunks::<4>().0 {
        let mut v = [0u8; 4];
        for (j, &c) in chunk.iter().enumerate() {
            v[j] = if c == b'=' {
                0
            } else if (c as usize) < 128 && table[c as usize] != 255 {
                table[c as usize]
            } else {
                return Err("داده رمزگذاری‌شده Comix نویسه نامعتبر دارد".to_string());
            };
        }
        let triple = [
            (v[0] << 2) | (v[1] >> 4),
            ((v[1] & 15) << 4) | (v[2] >> 2),
            ((v[2] & 3) << 6) | v[3],
        ];
        for t in triple {
            if x2 < out.len() {
                out[x2] = t;
                x2 += 1;
            }
        }
    }
    Ok(out)
}

fn comix_vm_xor_key(table: &[String]) -> Result<Vec<u8>, String> {
    let h = format!("{:08x}", comix_vm_ow());
    let dl = format!("{h}Mozilla");
    let raw = comix_vm_b64(
        table
            .len()
            .checked_sub(2)
            .and_then(|i| table.get(i))
            .ok_or("جدول توابع Comix ناقص است")?,
    )?;
    if raw.len() < 8 {
        return Err("کلید جدول توابع Comix ناقص است".to_string());
    }
    let x3: Vec<u8> = raw
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ h.as_bytes()[i % h.len()])
        .collect();
    let x4 = u32::from_le_bytes([x3[0], x3[1], x3[2], x3[3]]);
    let iters = 8 + (u32::from_le_bytes([x3[4], x3[5], x3[6], x3[7]]) % 25);
    let mut x7 = x4;
    for _ in 0..iters {
        x7 ^= x7 << 5;
        x7 ^= x7 >> 17;
        x7 ^= x7 << 13;
    }
    Ok(format!("{dl}{x7:08x}").into_bytes())
}

#[derive(Clone, Debug, PartialEq)]
enum ComixConst {
    Null,
    Undefined,
    Bool(bool),
    Num(f64),
    Str(String),
    Other,
}

struct ComixBlob {
    consts: Vec<ComixConst>,
    instr: Vec<(u32, i64)>,
    xl: u32,
    xf: u32,
}

struct ComixReader<'a> {
    d: &'a [u8],
    p: usize,
}

impl ComixReader<'_> {
    fn byte(&mut self) -> Result<u8, String> {
        let v = *self
            .d
            .get(self.p)
            .ok_or("داده VM مربوط به Comix ناقص است")?;
        self.p += 1;
        Ok(v)
    }
    fn u16(&mut self) -> Result<u16, String> {
        Ok(self.byte()? as u16 | ((self.byte()? as u16) << 8))
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(self.u16()? as u32 | ((self.u16()? as u32) << 16))
    }
    fn varint(&mut self) -> Result<i64, String> {
        let d = self.varint_unsigned()? as u32;
        Ok(((d >> 1) as i64) ^ -((d & 1) as i64))
    }
    fn varint_unsigned(&mut self) -> Result<i64, String> {
        let (mut d, mut shift) = (0u64, 0u32);
        loop {
            let b = self.byte()?;
            d |= ((b & 127) as u64) << shift;
            shift += 7;
            if b < 128 {
                break;
            }
            if shift > 35 {
                return Err("varint نامعتبر در داده VM مربوط به Comix".to_string());
            }
        }
        Ok((d & 0xFFFF_FFFF) as i64)
    }
    fn utf8(&mut self) -> Result<String, String> {
        let n = self.varint()?;
        if n < 0 || self.p + n as usize > self.d.len() {
            return Err("رشته نامعتبر در داده VM مربوط به Comix".to_string());
        }
        let raw = &self.d[self.p..self.p + n as usize];
        self.p += n as usize;
        String::from_utf8(raw.to_vec())
            .map_err(|_| "رشته نامعتبر در داده VM مربوط به Comix".to_string())
    }
    fn encstr(&mut self, idx: usize, key: u32) -> Result<String, String> {
        let n = self.varint()?;
        if n < 0 || self.p + n as usize > self.d.len() {
            return Err("رشته نامعتبر در داده VM مربوط به Comix".to_string());
        }
        let raw = &self.d[self.p..self.p + n as usize];
        self.p += n as usize;
        let mut x = ((key as i32) ^ comix_i32(COMIX_VM_STRKEY_MULT * idx as i64)) as u32;
        if x == 0 {
            x = 1;
        }
        let mut out = Vec::with_capacity(raw.len());
        for &b in raw {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            out.push(b ^ (x & 255) as u8);
        }
        String::from_utf8(out).map_err(|_| "رشته نامعتبر در داده VM مربوط به Comix".to_string())
    }
}

fn comix_parse_blob(data: &[u8]) -> Result<ComixBlob, String> {
    // Flag bits of the VM version this was read from.
    const F_RP: u32 = 16384;
    const F_RV: u32 = 512;
    const F_RZ: u32 = 2097152;
    const F_RF: u32 = 4;
    const F_RY: u32 = 8;
    const F_RV2: u32 = 1048576;
    const F_RU2: u32 = 4194304;
    const F_RY2: u32 = 524288;
    const F_RL: u32 = 8192;
    const F_RU: u32 = 131072;
    const F_RA: u32 = 2048;
    const F_RZ2: u32 = 2;
    const F_RF2: u32 = 262144;
    const F_RR: u32 = 64;
    const F_RD: u32 = 1024;
    const F_RQ: u32 = 65536;
    const F_D1: u32 = 1;
    const F_D2: u32 = 32;
    const F_D9: u32 = 4096;
    const F_DK: u32 = 256;
    const F_DR: u32 = 32768;
    const F_DD: u32 = 128;
    const F_DX: u32 = 8388608;

    let mut r = ComixReader { d: data, p: 0 };
    r.byte()?;
    let flags = COMIX_VM_FLAGS_XOR ^ r.u32()?;
    let x3 = r.varint()?;
    let x4 = r.varint()?;
    let mut xf = 0u32;
    if flags & F_DK != 0 {
        for _ in 0..r.varint()? {
            r.varint()?;
            r.varint()?;
        }
    }
    if flags & F_RZ2 != 0 {
        xf = r.u32()?;
    }
    if flags & F_RR != 0 {
        r.varint()?;
    }
    let strkey = if flags & F_RD != 0 { r.u32()? } else { 0 };
    let xl = if flags & F_RQ != 0 { r.u32()? } else { 0 };
    if flags & F_RA != 0 {
        r.varint()?;
    }
    if flags & F_RL != 0 {
        r.varint()?;
    }
    if flags & F_DX != 0 {
        r.u32()?;
    }
    if flags & F_RV2 != 0 {
        r.u32()?;
    }
    if flags & F_D9 != 0 {
        r.varint()?;
    }
    let _ = (F_RY2, F_RF, F_RY, F_DR, F_D2, F_RU2, F_RZ, F_RP, F_DD, F_RV);

    let n_consts = r.varint()?;
    if !(0..=100_000).contains(&n_consts) {
        return Err("تعداد ثابت‌های VM مربوط به Comix نامعتبر است".to_string());
    }
    let mut consts = Vec::new();
    for i in 0..n_consts as usize {
        let t = r.byte()?;
        consts.push(match t {
            3 => ComixConst::Null,
            6 => ComixConst::Undefined,
            0 => ComixConst::Bool(false),
            1 => ComixConst::Bool(true),
            4 => {
                let b = r.byte()? as i16;
                ComixConst::Num(if b > 127 { b - 256 } else { b } as f64)
            }
            11 => {
                let v = r.u16()? as i32;
                ComixConst::Num(if v > 32767 { v - 65536 } else { v } as f64)
            }
            10 => ComixConst::Num(r.u32()? as i32 as f64),
            9 => {
                let lo = r.u32()? as u64;
                let hi = r.u32()? as u64;
                ComixConst::Num(f64::from_bits(lo | (hi << 32)))
            }
            7 => ComixConst::Str(if strkey != 0 {
                r.encstr(i, strkey)?
            } else {
                r.utf8()?
            }),
            2 => {
                r.utf8()?;
                ComixConst::Other
            }
            8 => {
                r.utf8()?;
                r.utf8()?;
                ComixConst::Other
            }
            5 => {
                let n = r.varint()?;
                if n < 0 || r.p + n as usize > data.len() {
                    return Err("تابع تو در توی VM مربوط به Comix نامعتبر است".to_string());
                }
                let sub = data[r.p..r.p + n as usize].to_vec();
                r.p += n as usize;
                comix_parse_blob(&sub)?;
                ComixConst::Other
            }
            _ => return Err(format!("برچسب ثابت ناشناخته در VM مربوط به Comix: {t}")),
        });
    }
    let n_instr = r.varint()?;
    if !(0..=1_000_000).contains(&n_instr) {
        return Err("تعداد دستورهای VM مربوط به Comix نامعتبر است".to_string());
    }
    if flags & F_RU != 0 {
        return Err("قالب دستور فشرده VM مربوط به Comix پشتیبانی نمی‌شود".to_string());
    }
    let mode = ((5683i64.wrapping_mul(x3)
        ^ 48679i64.wrapping_mul(x4)
        ^ 42487i64.wrapping_mul(n_instr)
        ^ 54241i64.wrapping_mul(consts.len() as i64))
        & 0xFFFF_FFFF)
        & 3;
    let xd = |r: &mut ComixReader| -> Result<u32, String> {
        let b = r.byte()? as u32;
        if b < 248 {
            Ok(b)
        } else {
            Ok(248 + (((b - 248) << 8) | r.byte()? as u32))
        }
    };
    let mut ops = Vec::new();
    let mut args = Vec::new();
    match mode {
        2 => {
            for _ in 0..n_instr {
                args.push(r.varint_unsigned()? - 1);
            }
            for _ in 0..n_instr {
                ops.push(xd(&mut r)?);
            }
        }
        1 => {
            for _ in 0..n_instr {
                args.push(r.varint_unsigned()? - 1);
                ops.push(xd(&mut r)?);
            }
        }
        3 => {
            for _ in 0..n_instr {
                ops.push(xd(&mut r)?);
                args.push(r.varint_unsigned()? - 1);
            }
        }
        _ => {
            for _ in 0..n_instr {
                ops.push(xd(&mut r)?);
            }
            for _ in 0..n_instr {
                args.push(r.varint_unsigned()? - 1);
            }
        }
    }
    if flags & F_RF2 != 0 {
        for _ in 0..r.varint()? {
            r.varint_unsigned()?;
            r.varint()?;
        }
    }
    if flags & F_D1 != 0 {
        for _ in 0..r.varint()? {
            r.varint()?;
            r.varint()?;
            r.varint()?;
            r.varint()?;
        }
    }
    if r.p != data.len() {
        return Err("تجزیه داده VM مربوط به Comix کامل مصرف نشد".to_string());
    }
    Ok(ComixBlob {
        consts,
        instr: ops.into_iter().zip(args).collect(),
        xl,
        xf,
    })
}

fn comix_vm_rs(dc_in: i64, dh: i64) -> u32 {
    let dc = comix_i32(dc_in ^ (((dc_in as u32) >> 16) as i64)) ^ comix_i32(dh);
    let dc = (338313u64 * (dc as u32 as u64)) & 0xFFFF_FFFF;
    comix_i32(dc as i64 ^ ((dc >> 13) as i64)) as u32
}

fn comix_perm_tables(seed: u32) -> Vec<Vec<u32>> {
    fn mul(a: u32, b: i32) -> u32 {
        ((a as f64) * (b as f64)).rem_euclid(4294967296.0) as u32
    }
    let mut dh = 2433294567u32 ^ seed;
    dh = mul(3304888433, comix_i32((dh ^ (dh >> 15)) as i64));
    dh = mul(2427657035, comix_i32((dh ^ (dh >> 13)) as i64));
    let mult1 = 513 | dh;
    dh = mul(761858381, comix_i32((dh ^ (dh >> 17)) as i64));
    dh = mul(1957519503, comix_i32((dh ^ (dh >> 11)) as i64));
    let mult2 = 8193 | dh;
    let mut tables = Vec::new();
    for h in 0..8i64 {
        let mut x1: Vec<u32> = (0..512).collect();
        let mut x2 = comix_vm_rs(
            (seed as i32 ^ comix_i32(h * mult1 as i64)) as i64,
            mult2 as i64,
        );
        for x4 in (1..512u32).rev() {
            x2 = comix_vm_rs((x2 ^ x4) as i64, mult2 as i64);
            let x5 = (x2 % (x4 + 1)) as usize;
            x1.swap(x4 as usize, x5);
        }
        let mut inv = vec![0u32; 512];
        for (i, &v) in x1.iter().enumerate() {
            inv[v as usize] = i as u32;
        }
        tables.push(inv);
    }
    tables
}

/// Splits top-level comma-separated arguments starting immediately after `(`.
fn comix_split_call_args(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let limit = usize::min(bytes.len(), 4096);
    let mut args = Vec::new();
    let mut depth_paren = 0usize;
    let mut depth_brack = 0usize;
    let mut depth_brace = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < limit {
        match bytes[i] {
            b'"' | b'\'' => {
                let q = bytes[i];
                i += 1;
                while i < limit {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == q {
                        break;
                    }
                    i += 1;
                }
            }
            b'(' => depth_paren += 1,
            b')' => {
                if depth_paren == 0 && depth_brack == 0 && depth_brace == 0 {
                    let part = s[start..i].trim();
                    if !part.is_empty() {
                        args.push(part);
                    }
                    return args;
                }
                depth_paren = depth_paren.saturating_sub(1);
            }
            b'[' => depth_brack += 1,
            b']' => depth_brack = depth_brack.saturating_sub(1),
            b'{' => depth_brace += 1,
            b'}' => depth_brace = depth_brace.saturating_sub(1),
            b',' if depth_paren == 0 && depth_brack == 0 && depth_brace == 0 => {
                args.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    args
}

/// Returns the balanced substring starting at `s[0]` (one of `(`, `[`, `{`).
fn comix_balanced_slice(s: &str, open: u8, close: u8) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&open) {
        return None;
    }
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                let q = bytes[i];
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == q {
                        break;
                    }
                    i += 1;
                }
            }
            b if b == open => depth += 1,
            b if b == close => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&s[..=i]);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Finds a VM wrapper call in `segment` supporting both:
/// - old: `name(this, <index>, ..., {"_$EPDZVS": ...})`
/// - new: `name(this, <capturesObj|void 0>, <index>, ...)` with randomized `"_$..."` keys.
fn comix_vm_call(segment: &str) -> Option<(i64, Vec<String>)> {
    let re = Regex::new(r"[A-Za-z_$][\w$]*\(this,").ok()?;
    let m = re.find(segment)?;
    let open_idx = segment[m.start()..].find('(')? + m.start();
    let args = comix_split_call_args(&segment[open_idx + 1..]);
    let (index, cap_obj) = if let Some(idx) = args.get(1).and_then(|a| a.parse::<i64>().ok()).filter(|&n| n >= 0) {
        let obj = args
            .iter()
            .skip(2)
            .copied()
            .find(|a| a.starts_with('{') && a.contains("\"_$"));
        (idx, obj)
    } else if let Some(idx) = args.get(2).and_then(|a| a.parse::<i64>().ok()).filter(|&n| n >= 0) {
        let obj = args
            .get(1)
            .copied()
            .filter(|a| a.starts_with('{') && a.contains("\"_$"));
        (idx, obj)
    } else {
        return None;
    };

    let mut names = Vec::new();
    if let Some(obj) = cap_obj {
        let key_re = Regex::new(r#""_\$[A-Za-z0-9_]+"\s*:"#).ok()?;
        if let Some(km) = key_re.find(obj) {
            let after_colon = obj[km.end()..].trim_start();
            if after_colon.starts_with('[') {
                if let Some(arr) = comix_balanced_slice(after_colon, b'[', b']') {
                    names = arr[1..arr.len() - 1]
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                }
            } else if let Some(rest) = after_colon.strip_prefix("Object.defineProperties") {
                let rest = rest.trim_start();
                if let Some(call_body) = comix_balanced_slice(rest, b'(', b')') {
                    let name_re =
                        Regex::new(r#""value":([A-Za-z_$][\w$]*)|return ([A-Za-z_$][\w$]*)"#).ok()?;
                    for c in name_re.captures_iter(call_body) {
                        if let Some(nm) = c.get(1).or_else(|| c.get(2)) {
                            names.push(nm.as_str().to_string());
                        }
                    }
                }
            }
        }
    }
    Some((index, names))
}

fn comix_function_segment<'a>(chunk: &'a str, name: &str) -> Option<&'a str> {
    let needle = format!("function {name}(");
    let start = chunk.find(&needle)?;
    Some(&chunk[start..usize::min(chunk.len(), start + 4000)])
}

fn comix_var_vm_index(chunk: &str, name: &str) -> Option<i64> {
    let re = Regex::new(&format!(
        r"(?:^|[,;])\s*(?:var\s+)?{}\s*=\s*\(\(\)\s*=>\s*",
        regex::escape(name)
    ))
    .ok()?;
    let m = re.find(chunk)?;
    let slice = &chunk[m.end()..usize::min(chunk.len(), m.end() + 4000)];
    comix_vm_call(slice).map(|(idx, _)| idx)
}

enum ComixField {
    Bytes(Vec<i64>),
    Text(Vec<u32>),
}

fn comix_data_fields(chunk: &str, object: &str) -> HashMap<String, ComixField> {
    let mut fields = HashMap::new();
    let re = match Regex::new(&format!(
        r"(?:^|[,;])\s*{}\.([A-Za-z_$][\w$]*)\s*=",
        regex::escape(object)
    )) {
        Ok(re) => re,
        Err(_) => return fields,
    };
    let bytes = chunk.as_bytes();
    for caps in re.captures_iter(chunk) {
        let field = caps[1].to_string();
        let mut pos = caps.get(0).unwrap().end();
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        match bytes.get(pos) {
            Some(b'[') => {
                // Number array.
                let mut i = pos + 1;
                let mut nums = Vec::new();
                let mut ok = true;
                loop {
                    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    if bytes.get(i) == Some(&b']') {
                        break;
                    }
                    let start = i;
                    if bytes.get(i) == Some(&b'-') {
                        i += 1;
                    }
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                    if start == i {
                        ok = false;
                        break;
                    }
                    match std::str::from_utf8(&bytes[start..i])
                        .ok()
                        .and_then(|s| s.parse::<i64>().ok())
                    {
                        Some(n) => nums.push(n),
                        None => {
                            ok = false;
                            break;
                        }
                    }
                    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    match bytes.get(i) {
                        Some(b',') => i += 1,
                        Some(b']') => break,
                        _ => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok && !nums.is_empty() {
                    fields.insert(field, ComixField::Bytes(nums));
                }
            }
            Some(b'"') | Some(b'\'') => {
                if let Some((cps, _)) = comix_js_string(bytes, pos) {
                    fields.insert(field, ComixField::Text(cps));
                }
            }
            _ => {}
        }
    }
    fields
}

/// Statically extracts (kid, material) from a secure chunk. Never executes it.
fn comix_extract_key_static(chunk: &str) -> Result<ComixKey, String> {
    let kid_re = Regex::new(
        r#"["']kid["']\s*:\s*["']([^"']+)["']\s*,\s*["']material["']\s*:\s*([A-Za-z_$][\w$]*)"#,
    )
    .map_err(|e| e.to_string())?;
    let caps = kid_re
        .captures(chunk)
        .ok_or("شیء کلید Comix در chunk پیدا نشد؛ ساختار build عوض شده است")?;
    let kid = caps[1].to_string();
    let material_fn = caps[2].to_string();

    let seg = comix_function_segment(chunk, &material_fn)
        .ok_or("تابع material مربوط به Comix پیدا نشد")?;
    let (_, caps_names) =
        comix_vm_call(seg).ok_or("فراخوانی VM تابع material مربوط به Comix پیدا نشد")?;
    if caps_names.len() < 2 {
        return Err("captureهای تابع material مربوط به Comix ناقص است".to_string());
    }
    let segments_var = &caps_names[0];
    let decode_fn = &caps_names[1];
    let segments_index =
        comix_var_vm_index(chunk, segments_var).ok_or("شاخص تابع segmentهای Comix پیدا نشد")?;
    let decode_seg =
        comix_function_segment(chunk, decode_fn).ok_or("تابع decode مربوط به Comix پیدا نشد")?;
    let (_, decode_caps) =
        comix_vm_call(decode_seg).ok_or("فراخوانی VM تابع decode مربوط به Comix پیدا نشد")?;
    let data_object = decode_caps
        .first()
        .ok_or("شیء داده Comix پیدا نشد")?
        .clone();
    let fields = comix_data_fields(chunk, &data_object);

    // Max top-level VM index and the string pool / function tables.
    let vm_re = Regex::new(r"[A-Za-z_$][\w$]*\(this,").map_err(|e| e.to_string())?;
    let max_vm_index = vm_re
        .find_iter(chunk)
        .filter_map(|m| {
            comix_vm_call(&chunk[m.start()..usize::min(chunk.len(), m.start() + 2000)])
                .map(|(idx, _)| idx)
        })
        .max()
        .ok_or("فراخوانی VM در chunk مربوط به Comix پیدا نشد")?;

    let bytes = chunk.as_bytes();
    let mut pool: Option<Vec<String>> = None;
    let mut tables: Vec<Vec<ComixArrayElem>> = Vec::new();
    for pos in 0..bytes.len() {
        if bytes[pos] != b'[' {
            continue;
        }
        // Cheap pre-filter: next non-space must start a string or a call.
        let mut j = pos + 1;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        match bytes.get(j) {
            Some(b'"') | Some(b'\'') => {}
            Some(b) if b.is_ascii_alphabetic() || *b == b'_' || *b == b'$' => {}
            _ => continue,
        }
        let Some((elems, _)) = comix_js_array(bytes, pos) else {
            continue;
        };
        if elems.len() < 50 {
            continue;
        }
        if elems.iter().all(|e| matches!(e, ComixArrayElem::Str(_))) {
            let strs: Vec<String> = elems
                .into_iter()
                .map(|e| match e {
                    ComixArrayElem::Str(s) => s,
                    ComixArrayElem::Call(_) => unreachable!(),
                })
                .collect();
            if pool.as_ref().is_none_or(|p| strs.len() > p.len()) {
                pool = Some(strs);
            }
        } else {
            tables.push(elems);
        }
    }
    let pool = pool.ok_or("جدول رشته‌های Comix پیدا نشد")?;
    let pool = comix_unrotate_pool(&pool)?;
    let table_elems = tables
        .into_iter()
        .find(|t| t.len() as i64 == max_vm_index + 3)
        .ok_or("جدول توابع Comix پیدا نشد")?;
    let mut table: Vec<String> = Vec::new();
    for elem in table_elems {
        match elem {
            ComixArrayElem::Str(s) => table.push(s),
            ComixArrayElem::Call(wi) => {
                let idx = (wi - 261) as usize;
                table.push(
                    pool.get(idx)
                        .ok_or("ارجاع جدول توابع Comix بیرون از جدول رشته‌هاست")?
                        .clone(),
                );
            }
        }
    }

    let key = comix_vm_xor_key(&table)?;
    let blob_enc = table
        .get(segments_index as usize)
        .ok_or("تابع segmentهای Comix در جدول نیست")?;
    let raw = comix_vm_b64(blob_enc)?;
    let blob_bytes: Vec<u8> = raw
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ key[i % key.len()])
        .collect();
    let blob = comix_parse_blob(&blob_bytes)?;

    let tables_perm = if blob.xf != 0 {
        Some(comix_perm_tables(blob.xf))
    } else {
        None
    };
    let mut loads: Vec<&ComixConst> = Vec::new();
    for (pc, (op, operand)) in blob.instr.iter().enumerate() {
        let mut sh = op ^ blob.xl;
        if let Some(tables) = &tables_perm {
            let idx = (((641369i64.wrapping_mul((pc as i64 + 1) ^ blob.xf as i32 as i64))
                & 0xFFFF_FFFF)
                >> 13)
                & 7;
            sh = *tables[idx as usize]
                .get(sh as usize)
                .ok_or("opcode نامعتبر در VM مربوط به Comix")?;
        }
        if [29u32, 56, 105].contains(&sh) {
            let const_idx = ((operand ^ blob.xl as i64) & 0xFF_FFFF) as usize;
            loads.push(
                blob.consts
                    .get(const_idx)
                    .ok_or("ارجاع ثابت نامعتبر در VM مربوط به Comix")?,
            );
        }
    }
    if loads.len() % 8 != 0 || loads.is_empty() {
        return Err("توالی segmentهای کلید Comix معتبر نیست".to_string());
    }

    let mut material = vec![0u8; COMIX_MATERIAL_SIZE];
    let mut covered = vec![0u8; COMIX_MATERIAL_SIZE];
    for group in loads.as_chunks::<8>().0 {
        fn as_str(c: &ComixConst) -> Option<&str> {
            match c {
                ComixConst::Str(s) => Some(s.as_str()),
                _ => None,
            }
        }
        let as_num = |c: &ComixConst| match c {
            ComixConst::Num(n) => Some(*n as i64),
            _ => None,
        };
        if as_str(group[1]) != Some("id")
            || as_str(group[3]) != Some("start")
            || as_str(group[5]) != Some("mask")
            || as_str(group[7]) != Some("enc")
        {
            return Err("الگوی segment کلید Comix ناشناخته است".to_string());
        }
        let seg_id = as_str(group[0]).ok_or("شناسه segment کلید Comix نامعتبر است")?;
        let start = as_num(group[2]).ok_or("شروع segment کلید Comix نامعتبر است")?;
        let mask = as_num(group[4]).ok_or("mask segment کلید Comix نامعتبر است")?;
        let enc = as_num(group[6]).ok_or("enc segment کلید Comix نامعتبر است")?;
        let field = fields
            .get(seg_id)
            .ok_or("داده segment کلید Comix پیدا نشد")?;
        let raw: Vec<i64> = match (enc, field) {
            (1, ComixField::Text(cps)) => cps.iter().map(|&cp| cp as i64 - 33).collect(),
            (2, ComixField::Bytes(nums)) => nums.iter().skip(1).copied().collect(),
            (0, ComixField::Bytes(nums)) => nums.clone(),
            _ => return Err("قالب داده segment کلید Comix ناشناخته است".to_string()),
        };
        if start < 0 || start as usize + raw.len() > COMIX_MATERIAL_SIZE {
            return Err("segment کلید Comix بیرون از محدوده است".to_string());
        }
        for (j, b) in raw.iter().enumerate() {
            material[start as usize + j] = ((b ^ mask) & 255) as u8;
            covered[start as usize + j] += 1;
        }
    }
    if covered.iter().any(|&c| c != 1) {
        return Err("segmentهای کلید Comix دقیقاً کل material را پوشش نمی‌دهند".to_string());
    }
    Ok(ComixKey { kid, material })
}

struct ComixFetch {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn comix_fetch(
    client: &Client,
    url: &str,
    referer: &str,
    json: bool,
    limit: usize,
) -> Result<ComixFetch, AppError> {
    let req = client
        .get(url)
        .header("User-Agent", USER_AGENT)
        .header("Referer", referer)
        .header(
            "Accept",
            if json {
                "application/json"
            } else {
                "text/html,application/xhtml+xml,*/*;q=0.8"
            },
        )
        .header("X-Requested-With", "XMLHttpRequest")
        .header("X-Rt", "0")
        .timeout(Duration::from_secs(25));
    match req.send().await {
        Ok(res) => {
            let status = res.status().as_u16();
            let headers = res
                .headers()
                .iter()
                .map(|(k, v)| {
                    (
                        k.as_str().to_lowercase(),
                        v.to_str().unwrap_or("").to_string(),
                    )
                })
                .collect();
            let body = res
                .bytes()
                .await
                .map_err(|e| AppError::Other(format!("دریافت پاسخ Comix ناموفق بود: {e}")))?
                .to_vec();
            if body.len() > limit {
                return Err(AppError::Other(
                    "پاسخ Comix از سقف اندازه مجاز بزرگ‌تر است".to_string(),
                ));
            }
            Ok(ComixFetch {
                status,
                headers,
                body,
            })
        }
        Err(reqwest_err) => {
            // Fall back to system curl (it honours proxy environment variables
            // that reqwest was not built with). Tokens are stripped from the
            // child environment and `--` guards the URL.
            let accept = if json {
                "application/json"
            } else {
                "text/html,application/xhtml+xml,*/*;q=0.8"
            };
            let out = Command::new("curl")
                .args([
                    "-sS",
                    "-i",
                    "--max-time",
                    "25",
                    "-A",
                    USER_AGENT,
                    "-H",
                    &format!("Referer: {referer}"),
                    "-H",
                    &format!("Accept: {accept}"),
                    "-H",
                    "X-Requested-With: XMLHttpRequest",
                    "-H",
                    "X-Rt: 0",
                    "--",
                    url,
                ])
                .env_remove("TELEGRAM_BOT_TOKEN")
                .env_remove("GOFILE_API_TOKEN")
                .output()
                .await
                .map_err(|_| {
                    AppError::Other(format!("اتصال به Comix ناموفق بود: {reqwest_err}"))
                })?;
            if !out.status.success() {
                return Err(AppError::Other(format!(
                    "اتصال به Comix ناموفق بود: {reqwest_err}"
                )));
            }
            let mut raw = out.stdout;
            // A proxy CONNECT answer precedes the real response in -i output.
            loop {
                let head_end = raw
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .map(|i| (i, 4))
                    .or_else(|| raw.windows(2).position(|w| w == b"\n\n").map(|i| (i, 2)));
                let Some((split0, sep)) = head_end else { break };
                let first_line = String::from_utf8_lossy(&raw[..split0])
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_string();
                if first_line.contains("Connection Established")
                    || first_line.starts_with("HTTP/1.1 1")
                {
                    raw = raw[split0 + sep..].to_vec();
                } else {
                    break;
                }
            }
            let split = raw
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .ok_or_else(|| AppError::Other("پاسخ Comix قابل تجزیه نیست".to_string()))?;
            let head = String::from_utf8_lossy(&raw[..split]).to_string();
            let mut lines = head.lines();
            let status: u16 = lines
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| AppError::Other("پاسخ Comix قابل تجزیه نیست".to_string()))?;
            let headers = lines
                .filter_map(|l| l.split_once(':'))
                .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string()))
                .collect();
            let body = raw[split + 4..].to_vec();
            if body.len() > limit {
                return Err(AppError::Other(
                    "پاسخ Comix از سقف اندازه مجاز بزرگ‌تر است".to_string(),
                ));
            }
            Ok(ComixFetch {
                status,
                headers,
                body,
            })
        }
    }
}

static COMIX_KEY_CACHE: std::sync::Mutex<Option<(String, String, ComixKey, Instant)>> =
    std::sync::Mutex::new(None);

const COMIX_KEY_TTL_SECS: u64 = 600;

fn comix_disk_cache_path() -> std::path::PathBuf {
    let dir = std::env::var_os("AMODL_CALLBACK_MARKER_DIR")
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    dir.join("amodl_comix_key_cache.json")
}

fn comix_read_disk_key_from(path: &std::path::Path) -> Option<ComixKey> {
    let data = std::fs::read(path).ok()?;
    let val: Value = serde_json::from_slice(&data).ok()?;
    let saved_at = val.get("saved_at").and_then(|v| v.as_u64())?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    if now.saturating_sub(saved_at) >= COMIX_KEY_TTL_SECS {
        return None;
    }
    let kid = val.get("kid").and_then(|v| v.as_str())?.to_string();
    let mat_b64 = val.get("material_b64").and_then(|v| v.as_str())?;
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let material = STANDARD.decode(mat_b64).ok()?;
    if kid.is_empty() || material.len() != COMIX_MATERIAL_SIZE {
        return None;
    }
    Some(ComixKey { kid, material })
}

fn comix_write_disk_key_to(path: &std::path::Path, key: &ComixKey) {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
        return;
    };
    let payload = serde_json::json!({
        "kid": key.kid,
        "material_b64": STANDARD.encode(&key.material),
        "saved_at": now.as_secs(),
    });
    let Ok(bytes) = serde_json::to_vec(&payload) else {
        return;
    };
    let _ = std::fs::write(path, bytes);
}

async fn comix_load_key(client: &Client, origin: &str, force: bool) -> Result<ComixKey, AppError> {
    if !force {
        if let Ok(cache) = COMIX_KEY_CACHE.lock() {
            if let Some((_, _, key, at)) = &*cache {
                if at.elapsed() < Duration::from_secs(COMIX_KEY_TTL_SECS) {
                    return Ok(key.clone());
                }
            }
        }
        if let Some(key) = comix_read_disk_key_from(&comix_disk_cache_path()) {
            if let Ok(mut cache) = COMIX_KEY_CACHE.lock() {
                *cache = Some((origin.to_string(), String::new(), key.clone(), Instant::now()));
            }
            return Ok(key);
        }
    }
    let browse = comix_fetch(client, &format!("{origin}/browse"), origin, false, 4 << 20).await?;
    if browse.status != 200 {
        let msg = format!(
            "صفحه Comix برای خواندن کلید build پاسخ {} داد",
            browse.status
        );
        return Err(if matches!(browse.status, 403 | 429 | 503) {
            AppError::CloudflareBlocked(msg)
        } else {
            AppError::Other(msg)
        });
    }
    let browse_html = String::from_utf8_lossy(&browse.body);
    let main_re = Regex::new(r#"["'](/assets/build/[^"']+/main-[^"']+\.js)["']"#)
        .map_err(|e| AppError::Other(e.to_string()))?;
    let main_path = main_re
        .captures(&browse_html)
        .ok_or_else(|| AppError::Other("باندل اصلی Comix پیدا نشد".to_string()))?[1]
        .to_string();
    let main = comix_fetch(
        client,
        &format!("{origin}{main_path}"),
        origin,
        false,
        4 << 20,
    )
    .await?;
    if main.status != 200 {
        let msg = format!("باندل اصلی Comix پاسخ {} داد", main.status);
        return Err(if matches!(main.status, 403 | 429 | 503) {
            AppError::CloudflareBlocked(msg)
        } else {
            AppError::Other(msg)
        });
    }
    let main_js = String::from_utf8_lossy(&main.body);
    let secure_re =
        Regex::new(r"\./(secure-[\w-]+\.js)").map_err(|e| AppError::Other(e.to_string()))?;
    let secure_name = secure_re
        .captures(&main_js)
        .ok_or_else(|| AppError::Other("chunk امنیتی Comix پیدا نشد".to_string()))?[1]
        .to_string();
    let dist = main_path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    let secure = comix_fetch(
        client,
        &format!("{origin}{dist}/{secure_name}"),
        origin,
        false,
        4 << 20,
    )
    .await?;
    if secure.status != 200 {
        let msg = format!("chunk امنیتی Comix پاسخ {} داد", secure.status);
        return Err(if matches!(secure.status, 403 | 429 | 503) {
            AppError::CloudflareBlocked(msg)
        } else {
            AppError::Other(msg)
        });
    }
    let chunk = String::from_utf8_lossy(&secure.body).to_string();
    let key = match comix_extract_key_static(&chunk) {
        Ok(k) => k,
        Err(static_err) => match comix_extract_key_via_node_vm(&chunk, origin).await {
            Ok(k) => k,
            Err(vm_err) => {
                eprintln!("[ComixDiag] chunk={secure_name} static_err={static_err} vm_err={vm_err}");
                return Err(AppError::Other(vm_err));
            }
        },
    };
    comix_write_disk_key_to(&comix_disk_cache_path(), &key);
    if let Ok(mut cache) = COMIX_KEY_CACHE.lock() {
        *cache = Some((origin.to_string(), secure_name, key.clone(), Instant::now()));
    }
    Ok(key)
}

async fn comix_extract_key_via_node_vm(chunk: &str, origin: &str) -> Result<ComixKey, String> {
    const HARNESS_JS: &str = r#"
const fs = require('fs');
const vm = require('vm');
const input = JSON.parse(fs.readFileSync(0, 'utf8'));
let code = String(input.chunk || '');
const origin = String(input.origin || 'https://comix.li');
const hostname = new URL(origin).hostname;

code = code.replace(/export\s*\{([^}]*)\}\s*;?\s*$/g, (_, list) => {
  const names = list
    .split(',')
    .map((p) => p.trim().split(/\s+as\s+/i)[0].trim())
    .filter((n) => /^[A-Za-z_$][\w$]*$/.test(n));
  return names.length ? `;__EXPORTS__.push(${names.join(',')});` : ';';
});

const loc = {
  href: origin + '/browse',
  origin,
  hostname,
  host: hostname,
  protocol: 'https:',
  pathname: '/browse',
  search: '',
  hash: '',
  port: '',
  toString() { return origin + '/browse'; },
};
const noop = () => {};
const makeStorage = () => {
  const m = new Map();
  return {
    getItem: (k) => (m.has(k) ? m.get(k) : null),
    setItem: (k, v) => { m.set(String(k), String(v)); },
    removeItem: (k) => { m.delete(String(k)); },
    clear: () => { m.clear(); },
    key: (i) => Array.from(m.keys())[i] ?? null,
    get length() { return m.size; },
  };
};
const makeElem = () => ({
  style: {},
  children: [],
  setAttribute: noop,
  getAttribute: () => null,
  removeAttribute: noop,
  appendChild: (c) => c,
  removeChild: (c) => c,
  addEventListener: noop,
  removeEventListener: noop,
  getContext: () => null,
  toDataURL: () => '',
  getBoundingClientRect: () => ({ top: 0, left: 0, right: 0, bottom: 0, width: 0, height: 0 }),
  classList: { add: noop, remove: noop, toggle: noop, contains: () => false },
});
const missing = [];
const trackMissing = (obj, label) => new Proxy(obj, {
  get(t, p, r) {
    if (typeof p === 'string' && !(p in t) && p !== 'then' && p !== 'toJSON') {
      if (missing.length < 15) missing.push(`${label}.${p}`);
    }
    return Reflect.get(t, p, r);
  },
});
const navObj = trackMissing({
  userAgent: 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36',
  appCodeName: 'Mozilla',
  appName: 'Netscape',
  appVersion: '5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36',
  product: 'Gecko',
  vendor: 'Google Inc.',
  language: 'en-US',
  languages: ['en-US', 'en'],
  platform: 'Win32',
  webdriver: false,
  cookieEnabled: true,
  onLine: true,
  hardwareConcurrency: 8,
  maxTouchPoints: 0,
}, 'nav');
const docObj = trackMissing({
  cookie: '',
  location: loc,
  URL: loc.href,
  documentURI: loc.href,
  domain: hostname,
  referrer: origin + '/',
  readyState: 'complete',
  hidden: false,
  visibilityState: 'visible',
  head: makeElem(),
  body: makeElem(),
  documentElement: makeElem(),
  createElement: () => makeElem(),
  createElementNS: () => makeElem(),
  createTextNode: () => ({}),
  getElementById: () => null,
  querySelector: () => null,
  querySelectorAll: () => [],
  getElementsByTagName: () => [],
  getElementsByClassName: () => [],
  addEventListener: noop,
  removeEventListener: noop,
  dispatchEvent: () => true,
}, 'doc');
const sandbox = {
  navigator: navObj,
  location: loc,
  origin,
  document: docObj,
  screen: { width: 1920, height: 1080, availWidth: 1920, availHeight: 1040, colorDepth: 24, pixelDepth: 24 },
  history: { length: 1, state: null, pushState: noop, replaceState: noop, back: noop, forward: noop, go: noop },
  localStorage: makeStorage(),
  sessionStorage: makeStorage(),
  devicePixelRatio: 1,
  innerWidth: 1920,
  innerHeight: 1080,
  outerWidth: 1920,
  outerHeight: 1080,
  matchMedia: () => ({ matches: false, addListener: noop, removeListener: noop, addEventListener: noop, removeEventListener: noop }),
  getComputedStyle: () => ({ getPropertyValue: () => '' }),
  requestAnimationFrame: () => 0,
  cancelAnimationFrame: noop,
  addEventListener: noop,
  removeEventListener: noop,
  dispatchEvent: () => true,
  atob: globalThis.atob,
  btoa: globalThis.btoa,
  TextEncoder: globalThis.TextEncoder,
  TextDecoder: globalThis.TextDecoder,
  URL: globalThis.URL,
  URLSearchParams: globalThis.URLSearchParams,
  setTimeout: () => 0,
  clearTimeout: noop,
  setInterval: () => 0,
  clearInterval: noop,
  queueMicrotask: noop,
  performance: { now: () => 0, timeOrigin: 0 },
  crypto: { getRandomValues: (a) => { for (let i = 0; i < a.length; i++) a[i] = (i * 31) & 0xff; return a; } },
  console: { log() {}, warn() {}, error() {}, info() {}, debug() {} },
  __EXPORTS__: [],
};
sandbox.window = sandbox;
sandbox.self = sandbox;
sandbox.globalThis = sandbox;

const ctx = vm.createContext(sandbox);
try {
  vm.runInContext(code, ctx, { timeout: 3000 });
} catch (e) {
  const msg = e && e.message ? String(e.message) : String(e);
  const name = e && e.name ? String(e.name) : 'Error';
  const rawStack = e && e.stack ? String(e.stack) : '';
  const rawFrames = rawStack.split('\n').filter((l) => l.trim().startsWith('at ')).slice(0, 6).map((l) => l.trim());
  const frames = rawFrames.join(' | ');
  const m = rawStack.match(/evalmachine\.<anonymous>:(\d+):(\d+)/);
  let snippet = '';
  const lines = code.split('\n');
  if (m) {
    const col = Math.max(0, parseInt(m[2], 10) - 1);
    const line = lines[parseInt(m[1], 10) - 1] || '';
    snippet = line.slice(Math.max(0, col - 120), col + 120).replace(/\s+/g, ' ');
  }
  process.stderr.write(`${name}: ${msg} | missing=${missing.join(',')} | frames=${frames} | at=${snippet}`);
  process.exit(3);
}

function tryExtract(obj) {
  if (!obj || typeof obj !== 'object') return null;
  if (typeof obj.kid === 'string' && obj.kid.length > 0 && obj.material != null) {
    const raw = typeof obj.material === 'function' ? obj.material() : obj.material;
    if (raw == null) return null;
    const buf = ArrayBuffer.isView(raw) ? Buffer.from(raw.buffer, raw.byteOffset, raw.byteLength)
      : Array.isArray(raw) || typeof raw.length === 'number' ? Buffer.from(raw)
      : null;
    if (buf && buf.length === 1088) {
      return { kid: obj.kid, material_b64: buf.toString('base64') };
    }
  }
  return null;
}

const candidates = [];
for (const e of sandbox.__EXPORTS__) candidates.push(e);
for (const k of Object.keys(sandbox)) {
  if (k === 'window' || k === 'self' || k === 'globalThis' || k === '__EXPORTS__') continue;
  candidates.push(sandbox[k]);
}
for (const c of candidates) {
  try {
    const direct = tryExtract(c);
    if (direct) {
      process.stdout.write(JSON.stringify(direct));
      process.exit(0);
    }
    if (c && typeof c === 'object' && !ArrayBuffer.isView(c)) {
      for (const k of Object.keys(c)) {
        const nested = tryExtract(c[k]);
        if (nested) {
          process.stdout.write(JSON.stringify(nested));
          process.exit(0);
        }
      }
    }
  } catch {}
}
process.stderr.write('no valid (kid, 1088-byte material) found in sandbox');
process.exit(2);
"#;

    let mut child = Command::new("node")
        .args(["-e", HARNESS_JS])
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("راه‌اندازی Node VM برای Comix ناموفق بود: {e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        let payload = serde_json::json!({ "chunk": chunk, "origin": origin });
        let bytes = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
        stdin
            .write_all(&bytes)
            .await
            .map_err(|e| format!("ارسال chunk به Node VM ناموفق بود: {e}"))?;
        let _ = stdin.flush().await;
    }

    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .map_err(|_| "اجرای Node VM برای Comix تایم‌اوت شد".to_string())?
        .map_err(|e| format!("خواندن خروجی Node VM برای Comix ناموفق بود: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let msg = stderr.trim();
        return Err(format!(
            "استخراج کلید Comix با Node VM ناموفق بود: {}",
            if msg.is_empty() { "unknown error" } else { msg }
        ));
    }

    let parsed: Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("خروجی JSON از Node VM معتبر نیست: {e}"))?;
    let kid = parsed
        .get("kid")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or("kid در خروجی Node VM نامعتبر است")?
        .to_string();
    let mat_b64 = parsed
        .get("material_b64")
        .and_then(|v| v.as_str())
        .ok_or("material_b64 در خروجی Node VM پیدا نشد")?;
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let material = STANDARD
        .decode(mat_b64)
        .map_err(|e| format!("decode کلید Comix ناموفق بود: {e}"))?;
    if material.len() != COMIX_MATERIAL_SIZE {
        return Err(format!(
            "طول کلید Comix نامعتبر است: {}",
            material.len()
        ));
    }
    Ok(ComixKey { kid, material })
}

async fn comix_api_get(
    client: &Client,
    origin: &str,
    path: &str,
    params: &[(String, String)],
    referer: &str,
) -> Result<Value, AppError> {
    let mut force = false;
    loop {
        let key = comix_load_key(client, origin, force).await?;
        let token = comix_sign(&key, path, params);
        let mut all_params: Vec<(&str, &str)> = params
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        all_params.push(("_", token.as_str()));
        let url = Url::parse_with_params(&format!("{origin}/api/v1{path}"), &all_params)
            .map_err(|e| AppError::Other(format!("آدرس API Comix معتبر نیست: {e}")))?
            .to_string();
        let res = comix_fetch(client, &url, referer, true, 8 << 20).await?;
        let enc = res
            .headers
            .get("x-enc")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if res.status == 200 {
            // Some relays strip x-enc; an encrypted body is not JSON, so
            // sniff that too instead of trusting the header alone.
            let looks_encrypted = !res
                .body
                .iter()
                .find(|b| !b.is_ascii_whitespace())
                .is_some_and(|b| *b == b'{' || *b == b'[');
            let plain = if enc == "3" || (enc.is_empty() && looks_encrypted) {
                comix_decrypt(&key, &res.body, 8 << 20).map_err(AppError::Other)?
            } else if enc.is_empty() {
                res.body.clone()
            } else {
                return Err(AppError::Other(format!(
                    "نسخه رمزگذاری پاسخ Comix پشتیبانی نمی‌شود: x-enc {enc}"
                )));
            };
            return serde_json::from_slice(&plain)
                .map_err(|e| AppError::Other(format!("پاسخ Comix JSON معتبر نیست: {e}")));
        }
        let code = serde_json::from_slice::<Value>(&res.body)
            .ok()
            .and_then(|v| {
                v.get("code")
                    .and_then(|c| c.as_str())
                    .map(|s| s.to_string())
            })
            .unwrap_or_default();
        let token_refused =
            ["missing_token", "invalid_token", "key_retired"].contains(&code.as_str());
        if token_refused && !force {
            // The build (and its key) rotates several times a day: read the
            // current key once more and replay.
            force = true;
            continue;
        }
        if res.status == 429 || code.contains("captcha") || code.contains("waf") {
            return Err(AppError::CloudflareBlocked(
                "Comix درخواست را با چالش ضدربات (WAF) مسدود کرد".to_string(),
            ));
        }
        if res.status == 404 {
            return Err(AppError::Other(
                "این چپتر در Comix یافت نشد (HTTP 404)".to_string(),
            ));
        }
        if token_refused {
            return Err(AppError::Other(
                "Comix توکن امضا را رد کرد؛ کلید build شاید تازه عوض شده باشد".to_string(),
            ));
        }
        return Err(AppError::Other(format!(
            "Comix پاسخ HTTP {} داد{}",
            res.status,
            if code.is_empty() {
                String::new()
            } else {
                format!(" ({code})")
            }
        )));
    }
}

fn comix_item_number(item: &Value) -> Option<f64> {
    let raw = item
        .get("number")
        .or_else(|| item.get("chapterNumber"))
        .or_else(|| item.get("num"))?;
    let num = raw
        .as_f64()
        .or_else(|| raw.as_str().and_then(|s| s.trim().parse::<f64>().ok()))?;
    (num.is_finite() && num >= 0.0).then_some(num)
}

fn comix_better_chapter(
    best: Option<(String, bool)>,
    cand_id: String,
    cand_locked: bool,
) -> (String, bool) {
    let Some((prev_id, prev_locked)) = best else {
        return (cand_id, cand_locked);
    };
    if prev_locked && !cand_locked {
        (cand_id, cand_locked)
    } else if prev_locked == cand_locked
        && cand_id.parse::<u64>().unwrap_or(0) > prev_id.parse::<u64>().unwrap_or(0)
    {
        (cand_id, cand_locked)
    } else {
        (prev_id, prev_locked)
    }
}

fn comix_pick_chapter_id_from_items(items: &[Value], target_num: f64) -> Option<(String, bool)> {
    let mut best: Option<(String, bool)> = None;
    for item in items {
        let Some(id) = item.get("id").and_then(|v| {
            v.as_u64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(|s| s.trim().to_string()))
        }) else {
            continue;
        };
        if id.is_empty() || id.len() > 12 || !id.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Some(num) = comix_item_number(item) else {
            continue;
        };
        if (num - target_num).abs() >= 1e-6 {
            continue;
        }
        let is_locked = [
            "isLocked",
            "locked",
            "isPaid",
            "paid",
            "isPremium",
            "premium",
        ]
        .iter()
        .any(|k| item.get(*k).and_then(|v| v.as_bool()).unwrap_or(false));
        best = Some(comix_better_chapter(best, id, is_locked));
    }
    best
}

async fn comix_resolve_chapter_id(
    client: &Client,
    origin: &str,
    hid: &str,
    target_num: f64,
) -> Result<String, AppError> {
    let order = if target_num <= 25.0 { "asc" } else { "desc" };
    let path = format!("/manga/{hid}/chapters");
    let referer = format!("{origin}/title/{hid}");
    let mut best: Option<(String, bool)> = None;
    for page in 1..=30u32 {
        let params = vec![
            ("order[number]".to_string(), order.to_string()),
            ("limit".to_string(), "100".to_string()),
            ("page".to_string(), page.to_string()),
        ];
        let payload = comix_api_get(client, origin, &path, &params, &referer).await?;
        let items = payload
            .pointer("/result/items")
            .or_else(|| payload.get("items"))
            .or_else(|| payload.pointer("/result/chapters"))
            .and_then(|v| v.as_array())
            .map(|a| a.as_slice())
            .unwrap_or(&[]);
        if let Some((cand_id, cand_locked)) = comix_pick_chapter_id_from_items(items, target_num) {
            best = Some(comix_better_chapter(best, cand_id, cand_locked));
            if matches!(best, Some((_, false))) {
                break;
            }
        }
        let passed_target = best.is_some()
            && items.iter().filter_map(comix_item_number).any(|n| {
                if order == "asc" {
                    n > target_num + 1e-6
                } else {
                    n < target_num - 1e-6
                }
            });
        let meta = payload.pointer("/result/meta");
        let has_next = meta
            .and_then(|m| m.get("hasNext"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let last_page = meta
            .and_then(|m| m.get("lastPage"))
            .and_then(|v| v.as_u64())
            .unwrap_or(page as u64);
        if passed_target || !has_next || (page as u64) >= last_page || page >= 30 {
            break;
        }
        // Pace page requests: rapid paging trips the site WAF captcha.
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    best.map(|(id, _)| id)
        .ok_or_else(|| AppError::Other(format!("چپتر {target_num} در Comix یافت نشد")))
}

async fn extract_comix_pages_on_origin(
    client: &Client,
    origin: &str,
    hid: &str,
    chapter_id_or_num: Result<&str, f64>,
) -> Result<Vec<PageItem>, AppError> {
    let chapter_id = match chapter_id_or_num {
        Ok(id) => id.to_string(),
        Err(num) => comix_resolve_chapter_id(client, origin, hid, num).await?,
    };
    let path = format!("/chapters/{chapter_id}");
    let params = vec![
        ("v".to_string(), "0".to_string()),
        ("w".to_string(), "0".to_string()),
    ];
    let referer = format!("{origin}/title/{hid}");
    let payload = comix_api_get(client, origin, &path, &params, &referer).await?;
    comix_parse_pages(&payload, hid)
}

async fn extract_comix_pages(
    client: &Client,
    chapter_url: &str,
) -> Result<Vec<PageItem>, AppError> {
    let (primary, hid, direct_id, target_num) =
        if let Some((origin, hid, id)) = parse_comix_chapter_url(chapter_url) {
            (origin, hid, Some(id), None)
        } else if let Some((origin, hid, num)) = parse_comix_chapter_number_url(chapter_url) {
            (origin, hid, None, Some(num))
        } else {
            return Err(AppError::Other("لینک چپتر Comix معتبر نیست".to_string()));
        };

    let mut origins = vec![primary.as_str()];
    for mirror in ["https://comix.li", "https://comix.ws", "https://comix.st"] {
        if !origins.contains(&mirror) {
            origins.push(mirror);
        }
    }

    let mut last_err = AppError::Other("دریافت صفحات Comix ناموفق بود".to_string());
    for origin in origins {
        let target = match (&direct_id, target_num) {
            (Some(id), _) => Ok(id.as_str()),
            (None, Some(num)) => Err(num),
            (None, None) => unreachable!(),
        };
        match extract_comix_pages_on_origin(client, origin, &hid, target).await {
            Ok(pages) => return Ok(pages),
            Err(e @ AppError::CloudflareBlocked(_)) => {
                eprintln!("[Comix] {origin} blocked ({e}); trying next mirror...");
                last_err = e;
            }
            Err(e) => return Err(e),
        }
    }
    Err(last_err)
}

async fn extract_mangadex_pages(client: &Client, chapter_url: &str) -> Vec<PageItem> {
    let cid = MANGADEX_RE1
        .captures(chapter_url)
        .or_else(|| MANGADEX_RE2.captures(chapter_url))
        .and_then(|c| c.get(1).map(|m| m.as_str().to_string()));
    let Some(cid) = cid else { return vec![] };

    let api_url = format!("https://api.mangadex.org/at-home/server/{cid}");
    let Ok(res) = client
        .get(&api_url)
        .header("User-Agent", "AmoDL/0.3")
        .timeout(Duration::from_secs(15))
        .send()
        .await
    else {
        return vec![];
    };
    if !res.status().is_success() {
        return vec![];
    }
    let Ok(data) = res.json::<Value>().await else {
        return vec![];
    };
    let base_url = data.get("baseUrl").and_then(|v| v.as_str()).unwrap_or("");
    let ch_hash = data
        .pointer("/chapter/hash")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let (folder, filenames) = if let Some(fns) = data.pointer("/chapter/data").and_then(|v| v.as_array()) {
        ("data", fns)
    } else if let Some(fns) = data.pointer("/chapter/dataSaver").and_then(|v| v.as_array()) {
        ("data-saver", fns)
    } else {
        return vec![];
    };

    filenames
        .iter()
        .filter_map(|fn_val| fn_val.as_str())
        .map(|fn_str| PageItem::Single(format!("{base_url}/{folder}/{ch_hash}/{fn_str}")))
        .collect()
}

async fn extract_senkuro_pages(client: &Client, chapter_url: &str) -> Vec<PageItem> {
    let mut mid: Option<String> = None;
    let mut cid: Option<String> = None;

    if let Some((m, c)) = chapter_url.split_once('|') {
        mid = Some(m.to_string());
        cid = Some(c.to_string());
    } else if let Ok(parsed) = Url::parse(chapter_url) {
        let path_parts: Vec<&str> = parsed.path().split('/').filter(|p| !p.is_empty()).collect();
        if let Some(ch_idx) = path_parts.iter().position(|&p| p == "chapter") {
            if ch_idx + 1 < path_parts.len() {
                cid = Some(path_parts[ch_idx + 1].to_string());
            }
            if ch_idx > 0 {
                let m_candidate = path_parts[ch_idx - 1];
                if m_candidate.starts_with("TUFOR0E") {
                    mid = Some(m_candidate.to_string());
                } else {
                    let q_search = "query($q:String,$o:Int){ mangaTachiyomiSearch(query:$q, offset:$o){ mangas { id slug } } }";
                    if let Ok(s_res) = client
                        .post("https://api.senkuro.com/graphql")
                        .header("User-Agent", USER_AGENT)
                        .json(&json!({
                            "query": q_search,
                            "variables": { "q": m_candidate.replace('-', " "), "o": 0 }
                        }))
                        .timeout(Duration::from_secs(15))
                        .send()
                        .await
                    {
                        if let Ok(s_data) = s_res.json::<Value>().await {
                            if let Some(mangas) = s_data
                                .pointer("/data/mangaTachiyomiSearch/mangas")
                                .and_then(|v| v.as_array())
                            {
                                for m in mangas {
                                    if m.get("slug").and_then(|v| v.as_str()) == Some(m_candidate) {
                                        mid = m.get("id").and_then(|v| v.as_str()).map(String::from);
                                        break;
                                    }
                                }
                                if mid.is_none() {
                                    mid = mangas
                                        .first()
                                        .and_then(|m| m.get("id"))
                                        .and_then(|v| v.as_str())
                                        .map(String::from);
                                }
                            }
                        }
                    }
                }
            }
        } else if let Some(last) = path_parts.last() {
            cid = Some((*last).to_string());
        }
    }

    let (Some(mid), Some(cid)) = (mid, cid) else {
        return vec![];
    };

    let q_pages = "query($m:ID!,$c:ID!){ mangaTachiyomiChapterPages(mangaId:$m, chapterId:$c){ pages { url } } }";
    let Ok(p_res) = client
        .post("https://api.senkuro.com/graphql")
        .header("User-Agent", USER_AGENT)
        .json(&json!({
            "query": q_pages,
            "variables": { "m": mid, "c": cid }
        }))
        .timeout(Duration::from_secs(20))
        .send()
        .await
    else {
        return vec![];
    };
    let Ok(p_data) = p_res.json::<Value>().await else {
        return vec![];
    };
    let Some(pages) = p_data
        .pointer("/data/mangaTachiyomiChapterPages/pages")
        .and_then(|v| v.as_array())
    else {
        return vec![];
    };

    pages
        .iter()
        .filter_map(|p| p.get("url").and_then(|u| u.as_str()))
        .filter(|u| !u.is_empty() && !u.contains("tachiyomi-op"))
        .map(|u| PageItem::Single(u.to_string()))
        .collect()
}

async fn extract_webtoons_pages(client: &Client, chapter_url: &str) -> Vec<PageItem> {
    let Ok(res) = client
        .get(chapter_url)
        .header("User-Agent", USER_AGENT)
        .header("Referer", "https://www.webtoons.com/")
        .timeout(Duration::from_secs(20))
        .send()
        .await
    else {
        return vec![];
    };
    if !res.status().is_success() {
        return vec![];
    }
    let Ok(text) = res.text().await else {
        return vec![];
    };
    let doc = Html::parse_document(&text);
    let Ok(sel) = Selector::parse("#_imageList img, img._images, img.viewer_img") else {
        return vec![];
    };

    let mut urls = Vec::new();
    let mut seen = HashSet::new();
    for img in doc.select(&sel) {
        let el = img.value();
        let u = el
            .attr("data-url")
            .or_else(|| el.attr("data-src"))
            .or_else(|| el.attr("src"));
        if let Some(u) = u {
            if !u.starts_with("data:")
                && u.starts_with("http")
                && !AD_IMG_RE.is_match(u)
                && seen.insert(u.to_string())
            {
                urls.push(PageItem::Single(u.to_string()));
            }
        }
    }
    urls
}

async fn extract_naver_pages(client: &Client, chapter_url: &str) -> Result<Vec<PageItem>, AppError> {
    let mut target_url = chapter_url.to_string();
    if target_url.contains("m.comic.naver.com") {
        target_url = target_url.replace("m.comic.naver.com", "comic.naver.com");
    }

    // If it's a series list URL without &no=, fetch latest chapter via API
    if !target_url.contains("no=") {
        if let Ok(parsed) = Url::parse(&target_url) {
            let title_id = parsed
                .query_pairs()
                .find(|(k, _)| k == "titleId")
                .map(|(_, v)| v.to_string());
            if let Some(tid) = title_id {
                let api_url = format!("https://comic.naver.com/api/article/list?titleId={tid}&page=1&sort=DESC");
                if let Ok(res) = client
                    .get(&api_url)
                    .header("User-Agent", USER_AGENT)
                    .header("Referer", "https://comic.naver.com")
                    .send()
                    .await
                {
                    if let Ok(data) = res.json::<serde_json::Value>().await {
                        if let Some(articles) = data.pointer("/articleList").and_then(|v| v.as_array()) {
                            let target = articles.iter().find(|a| {
                                let charge = a.get("charge").and_then(|v| v.as_bool()).unwrap_or(false);
                                let lock = a.get("thumbnailLock").and_then(|v| v.as_bool()).unwrap_or(false);
                                !charge && !lock
                            }).or_else(|| articles.first());
                            if let Some(art) = target {
                                if let Some(no) = art.get("no").and_then(|v| v.as_i64()) {
                                    target_url = format!("https://comic.naver.com/webtoon/detail?titleId={tid}&no={no}");
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let Ok(res) = client
        .get(&target_url)
        .header("User-Agent", USER_AGENT)
        .header("Referer", "https://comic.naver.com")
        .timeout(Duration::from_secs(20))
        .send()
        .await
    else {
        return Ok(vec![]);
    };

    if !res.status().is_success() {
        return Ok(vec![]);
    }

    // If detail URL was redirected back to /list, it means the chapter is locked/preview
    if target_url.contains("/detail") && res.url().path().contains("/list") {
        return Err(AppError::ChapterLocked(
            "این چپتر در ناور قفل است (نیاز به خرید با کوکی دارد یا جزو پیش‌نمایش‌های پولی است)."
                .to_string(),
        ));
    }

    let Ok(text) = res.text().await else {
        return Ok(vec![]);
    };

    if (text.contains("유료회차") || text.contains("쿠키")) && !text.contains("wt_viewer") {
        return Err(AppError::ChapterLocked("این چپتر در ناور قفل (پولی / نیاز به کوکی) است.".to_string()));
    }

    let doc = Html::parse_document(&text);
    let mut urls = Vec::new();
    let mut seen = HashSet::new();

    if let Ok(sel) = Selector::parse(".wt_viewer img, #comic_view_area img") {
        for el in doc.select(&sel) {
            let v = el.value();
            let u = v.attr("src").or_else(|| v.attr("data-src"));
            if let Some(u) = u {
                if u.starts_with("http")
                    && u.contains("image-comic.pstatic.net")
                    && !u.contains("thumbnail")
                    && !u.contains("banner")
                    && !u.contains("/static/")
                    && seen.insert(u.to_string())
                {
                    urls.push(PageItem::Single(u.trim().to_string()));
                }
            }
        }
    }

    if urls.is_empty() {
        static NAVER_FALLBACK_RE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"(?i)https?://image-comic\.pstatic\.net/webtoon/[^"'\s<>]+\.(?:jpg|jpeg|png|webp)"#).unwrap()
        });
        for m in NAVER_FALLBACK_RE.find_iter(&text) {
            let u = m.as_str();
            if !u.contains("thumbnail") && !u.contains("banner") && !u.contains("/static/") && seen.insert(u.to_string()) {
                urls.push(PageItem::Single(u.to_string()));
            }
        }
    }

    Ok(urls)
}

async fn extract_hipmh_pages(chapter_url: &str, scripts_dir: &Path) -> Vec<PageItem> {
    let decoder_file = scripts_dir.join("hipmh_decoder.js");
    let js_code = r#"
    const fs = require('fs');
    async function resolveApiHid(url, userAgent) {
      let slug = null;
      try {
        const u = new URL(url);
        if (u.searchParams.get('hid')) {
          slug = u.searchParams.get('hid');
        } else if (url.includes('/chapter/')) {
          const part = url.split('/chapter/')[1]?.split(/[?#]/)[0];
          if (part && !/^\d+$/.test(part)) slug = part;
        }
      } catch (e) {
        if (url.includes('/chapter/')) {
          const part = url.split('/chapter/')[1]?.split(/[?#]/)[0];
          if (part && !/^\d+$/.test(part)) slug = part;
        }
      }
      if (slug) {
        slug = slug.replace(/\/+$/, '');
        if (!slug.includes('-')) return slug;
        const parts = slug.split('-');
        try {
          const p1 = Buffer.from(parts[0], 'base64').toString();
          const cMatch = p1.match(/c:(\d+)/);
          if (!cMatch) return slug;
          const cB64 = Buffer.from('c:' + cMatch[1]).toString('base64').replace(/=+$/, '');
          return cB64 + '-' + parts.slice(1).join('-');
        } catch (e) {
          return slug;
        }
      }

      // Fallback for works/.../chapter-NUM or works/.../chapter/NUM
      const chMatch = url.match(/\/chapter[-/](\d+(?:\.\d+)?)/i);
      const worksMatch = url.match(/\/works\/([A-Za-z0-9+/=]+)/);
      if (worksMatch && chMatch) {
        try {
          const rawSlug = Buffer.from(worksMatch[1], 'base64').toString('utf8');
          const midMatch = rawSlug.match(/m:(\d+)/);
          if (midMatch) {
            const mid = midMatch[1];
            const chNum = parseFloat(chMatch[1]);
            const res = await fetch(`https://hipapi1.s3file.top/v1/manga/chapters?mid=${mid}&page=1&per_page=50&order=desc`, {
              headers: { 'User-Agent': userAgent }
            });
            if (res.ok) {
              const d = await res.json();
              const items = d?.data?.items || [];
              let found = items.find(it => parseFloat(it.chapter_number) === chNum);
              if (!found && d?.data?.total_pages > 1) {
                for (let p = 2; p <= Math.min(d.data.total_pages, 20); p++) {
                  const pRes = await fetch(`https://hipapi1.s3file.top/v1/manga/chapters?mid=${mid}&page=${p}&per_page=50&order=desc`, {
                    headers: { 'User-Agent': userAgent }
                  });
                  if (pRes.ok) {
                    const pData = await pRes.json();
                    found = (pData?.data?.items || []).find(it => parseFloat(it.chapter_number) === chNum);
                    if (found) break;
                  }
                }
              }
              if (found && found.hid) {
                return await resolveApiHid('https://reader.hipmh.top/chapter/' + found.hid, userAgent);
              }
            }
          }
        } catch (e) {}
      }
      return null;
    }

    const D = (40503 << 16 | 31153) >>> 0, R = (34283 << 16 | 51819) >>> 0;
    function q(t) {
      if (t == null) return null;
      const l = Number(t);
      return !Number.isFinite(l) || l < 0 || l > 4294967295 ? null : Math.floor(l) >>> 0;
    }
    function removeHoneypot(t, l, u) {
      if (!Array.isArray(t) || t.length <= 0) return t;
      const d = t.length, m = q(l), g = q(u);
      if (m === null || g === null) return t;
      try {
        const L = BigInt(g) * BigInt(D), v = BigInt(d) * BigInt(R);
        let b = Number((L ^ v) % BigInt(d));
        b < 0 && (b += d);
        const h = Number(BigInt(m) ^ BigInt(b));
        if (h < 0 || h >= d) return t;
        const c = [...t];
        c.splice(h, 1);
        return c;
      } catch (e) {
        return t;
      }
    }

    async function run() {
      const chapterUrl = process.env.CHAPTER_URL;
      const userAgent = process.env.USER_AGENT;
      const decoderPath = process.env.DECODER_PATH;
      const imgBase = 'https://hip-cf-1.s3imgs.top';
      const apiHid = await resolveApiHid(chapterUrl, userAgent);
      if (!apiHid) {
        console.error('Failed to derive apiHid from URL:', chapterUrl);
        return [];
      }
      let decCode = '';
      if (fs.existsSync(decoderPath)) {
        decCode = fs.readFileSync(decoderPath, 'utf8');
      } else {
        decCode = await fetch('https://reader.hipmh.top/assets/runtime/chapter-decoder.js').then(r => r.text());
      }
      const vm = require('vm');
      const win = {
        atob: (s) => Buffer.from(s, 'base64').toString('binary'),
        btoa: (s) => Buffer.from(s, 'binary').toString('base64'),
        TextDecoder,
        TextEncoder,
      };
      win.window = win;
      win.self = win;
      win.globalThis = win;
      const sandbox = {
        ...win,
        window: win,
        self: win,
        globalThis: win,
        atob: win.atob,
        btoa: win.btoa,
        TextDecoder,
        TextEncoder,
        Uint8Array,
        ArrayBuffer,
        Buffer,
        console,
      };
      vm.createContext(sandbox);
      vm.runInContext(decCode, sandbox, { timeout: 5000 });
      const decodeFn = sandbox.window.__cimg ? sandbox.window.__cimg.r : null;
      if (!decodeFn) {
        console.error('HipMH decoder function not found');
        return [];
      }
      const apiUrl = 'https://hipapi1.s3file.top/v2/chapter?hid=' + encodeURIComponent(apiHid);
      const data = await fetch(apiUrl, { headers: { 'User-Agent': userAgent, 'Referer': 'https://reader.hipmh.top/' } }).then(r => r.json());
      if (!data || !data.data || !data.data.images) {
        console.error('HipMH API did not return images:', JSON.stringify(data));
        return [];
      }
      const decoded = await decodeFn(data.data.images);
      const cleaned = removeHoneypot(decoded, data.data.order_id, data.data.sid);
      return cleaned.map(p => p.startsWith('http') ? p : imgBase + p);
    }
    run().then(res => console.log(JSON.stringify(res))).catch(err => {
      console.error('HipMH decode exception:', err);
      console.log('[]');
    });
    "#;

    let child = Command::new("node")
        .arg("-e")
        .arg(js_code)
        .env("CHAPTER_URL", chapter_url)
        .env("USER_AGENT", USER_AGENT)
        .env("DECODER_PATH", decoder_file.to_string_lossy().as_ref())
        .kill_on_drop(true)
        .output();

    match tokio::time::timeout(Duration::from_secs(35), child).await {
        Ok(Ok(output)) => {
            if !output.stderr.is_empty() {
                eprintln!("HipMH stderr: {}", String::from_utf8_lossy(&output.stderr));
            }
            if let Ok(urls) = serde_json::from_slice::<Vec<String>>(&output.stdout) {
                return urls.into_iter().map(PageItem::Single).collect();
            }
        }
        Ok(Err(e)) => eprintln!("HipMH decode error: {e}"),
        Err(_) => eprintln!("HipMH node process timed out"),
    }
    vec![]
}

fn is_cloudflare_challenge(html_text: &str) -> bool {
    if html_text.is_empty() {
        return false;
    }
    const CF_SIGNALS: &[&str] = &[
        "<title>Attention Required! | Cloudflare</title>",
        "<title>Just a moment...</title>",
        "cf-turnstile",
        "cf-challenge",
        "_cf_translation",
        "cf-browser-verification",
        "challenges.cloudflare.com",
        "Sorry, you have been blocked",
        "cf-error-details",
    ];
    CF_SIGNALS.iter().any(|sig| html_text.contains(sig))
}

fn resolve_url(base: &str, rel: &str) -> String {
    let trimmed = rel.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return trimmed.to_string();
    }
    if let Ok(base_url) = Url::parse(base) {
        if let Ok(joined) = base_url.join(trimmed) {
            return joined.to_string();
        }
    }
    trimmed.to_string()
}

fn extract_ts_reader_pages(html: &str, chapter_url: &str) -> Result<Vec<String>, AppError> {
    let Some(start) = html.find("ts_reader.run(") else {
        return Ok(vec![]);
    };
    let after_open = start + "ts_reader.run(".len();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escape = false;
    let mut end_idx = None;

    for (offset, c) in html[after_open..].char_indices() {
        if in_str {
            if escape {
                escape = false;
            } else if c == '\\' {
                escape = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        match c {
            '"' => in_str = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    end_idx = Some(after_open + offset + c.len_utf8());
                    break;
                }
            }
            _ => {}
        }
    }

    let Some(end) = end_idx else {
        return Ok(vec![]);
    };

    let Ok(data) = serde_json::from_str::<Value>(&html[after_open..end]) else {
        return Ok(vec![]);
    };
    if data.get("protected").and_then(|v| v.as_bool()) == Some(true) {
        return Err(AppError::ChapterLocked(
            "این چپتر توسط سایت قفل و محافظت شده است.".to_string(),
        ));
    }

    if let Some(sources) = data.get("sources").and_then(|v| v.as_array()) {
        for src in sources {
            if let Some(imgs) = src.get("images").and_then(|v| v.as_array()) {
                let mut valid = Vec::new();
                for u in imgs.iter().filter_map(|v| v.as_str()) {
                    let u_clean = u.trim();
                    if u_clean.is_empty()
                        || u_clean.starts_with("data:")
                        || AD_IMG_RE.is_match(u_clean)
                    {
                        continue;
                    }
                    let final_u = if !chapter_url.is_empty() {
                        resolve_url(chapter_url, u_clean)
                    } else {
                        u_clean.to_string()
                    };
                    valid.push(final_u);
                }
                if !valid.is_empty() {
                    return Ok(dedup_strings(valid));
                }
            }
        }
    }
    Ok(vec![])
}

fn parse_pages_api_response(
    data: &Value,
    base_url: &str,
    items_path: &str,
    img_field: Option<&str>,
) -> Result<Vec<PageItem>, AppError> {
    let mut cur = data;
    for p in items_path.split('.') {
        if let Some(next) = cur.get(p) {
            cur = next;
        } else {
            return Ok(vec![]);
        }
    }

    let mut urls = Vec::new();
    if let Some(arr) = cur.as_array() {
        for it in arr {
            if let Some(s) = it.as_str() {
                let u = s.trim();
                if !u.is_empty() {
                    urls.push(resolve_url(base_url, u));
                }
            } else if let (Some(field), Some(obj)) = (img_field, it.as_object()) {
                if let Some(s) = obj.get(field).and_then(|v| v.as_str()) {
                    let u = s.trim();
                    if !u.is_empty() {
                        urls.push(resolve_url(base_url, u));
                    }
                }
            }
        }
    }

    if urls.is_empty() {
        let requires_purchase = data.get("requiresPurchase").and_then(|v| v.as_bool()) == Some(true)
            || data.get("requires_purchase").and_then(|v| v.as_bool()) == Some(true);
        let is_locked = data.get("isLocked").and_then(|v| v.as_bool()) == Some(true)
            || data.get("is_locked").and_then(|v| v.as_bool()) == Some(true)
            || data.get("locked").and_then(|v| v.as_bool()) == Some(true);
        let is_not_free = data.get("isFree").and_then(|v| v.as_bool()) == Some(false)
            || data.get("is_free").and_then(|v| v.as_bool()) == Some(false);
        if requires_purchase || is_locked || is_not_free {
            return Err(AppError::ChapterLocked(
                "این چپتر قفل/پولی (نیازمند سکه یا خرید) است و هنوز رایگان نشده است."
                    .to_string(),
            ));
        }
    }

    Ok(dedup_strings(urls).into_iter().map(PageItem::Single).collect())
}

async fn extract_pages_api(
    client: &Client,
    chapter_url: &str,
    manifest: &Value,
) -> Result<Vec<PageItem>, AppError> {
    let Some(pages_api) = manifest.pointer("/config/pagesApi") else {
        return Ok(vec![]);
    };
    if pages_api
        .get("jsDecoder")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return Ok(vec![]);
    }

    let url_parts: Vec<&str> = chapter_url.trim_end_matches('/').split('/').collect();
    let chapter_slug = url_parts.last().copied().unwrap_or("");
    let manga_slug = if url_parts.len() >= 2 {
        url_parts[url_parts.len() - 2]
    } else {
        ""
    };
    let base_url = manifest
        .get("baseUrl")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim_end_matches('/');

    let Some(url_tpl) = pages_api.get("url").and_then(|v| v.as_str()) else {
        return Ok(vec![]);
    };

    let api_url = url_tpl
        .replace("{chapterSlug}", chapter_slug)
        .replace("{mangaSlug}", manga_slug)
        .replace("{baseUrl}", base_url);

    let ua = manifest
        .get("user_agent")
        .and_then(|v| v.as_str())
        .unwrap_or(USER_AGENT);

    let req = if let Some(body_obj) = pages_api.get("body").and_then(|v| v.as_object()) {
        let mut form_data = HashMap::new();
        for (k, v) in body_obj {
            if let Some(v_str) = v.as_str() {
                form_data.insert(
                    k.clone(),
                    v_str
                        .replace("{chapterSlug}", chapter_slug)
                        .replace("{mangaSlug}", manga_slug)
                        .replace("{baseUrl}", base_url),
                );
            }
        }
        client.post(&api_url).form(&form_data)
    } else {
        client.get(&api_url)
    };

    let Ok(res) = req
        .header("User-Agent", ua)
        .header("Referer", chapter_url)
        .header("X-Requested-With", "XMLHttpRequest")
        .timeout(Duration::from_secs(20))
        .send()
        .await
    else {
        return Ok(vec![]);
    };

    if !res.status().is_success() {
        return Ok(vec![]);
    }

    let Ok(data) = res.json::<Value>().await else {
        return Ok(vec![]);
    };

    let items_path = pages_api
        .get("items")
        .and_then(|v| v.as_str())
        .unwrap_or("data");
    let img_field = pages_api.get("image_field").and_then(|v| v.as_str());
    parse_pages_api_response(&data, base_url, items_path, img_field)
}

fn extract_valir_or_rsc_pages(html_text: &str, base_url: &str) -> Vec<String> {
    let mut pages = Vec::new();
    for cap in VALIR_RE.captures_iter(html_text) {
        if let Some(m) = cap.get(1) {
            let mut clean_url = m
                .as_str()
                .replace(r"\/", "/")
                .replace(r#"\""#, "\"")
                .trim()
                .to_string();
            if clean_url.starts_with("//") {
                clean_url = format!("https:{clean_url}");
            } else if !clean_url.starts_with("http") {
                clean_url = resolve_url(base_url, &clean_url);
            }
            if !AD_IMG_RE.is_match(&clean_url) {
                pages.push(clean_url);
            }
        }
    }
    let deduped = dedup_strings(pages);
    let p_pages: Vec<String> = deduped
        .iter()
        .filter(|s| s.contains("/p-"))
        .cloned()
        .collect();
    let chosen = if p_pages.len() >= 2 {
        p_pages
    } else {
        deduped
    };
    if chosen.len() >= 2 {
        return chosen;
    }

    // Fallback: Next.js RSC manga series images (e.g. Kayn Scans, ElfToon)
    let mut series_pages = Vec::new();
    for cap in NEXT_SERIES_IMG_RE.captures_iter(html_text) {
        if let Some(m) = cap.get(0) {
            let path = m.as_str();
            let lower = path.to_ascii_lowercase();
            if lower.contains("/cover-")
                || lower.contains("avatar")
                || lower.contains("logo")
                || lower.contains("thumb")
                || lower.contains("ogimage")
            {
                continue;
            }
            series_pages.push(path.to_string());
        }
    }

    let p_pages: Vec<String> = series_pages
        .iter()
        .filter(|s| s.contains("/p-"))
        .cloned()
        .collect();
    let chosen = if p_pages.len() >= 2 {
        p_pages
    } else {
        series_pages
    };

    let resolved: Vec<String> = chosen
        .into_iter()
        .map(|rel| resolve_url(base_url, &rel))
        .collect();
    let deduped = dedup_strings(resolved);
    if deduped.len() >= 2 {
        deduped
    } else {
        vec![]
    }
}

fn extract_cw_pages(html: &str) -> Vec<String> {
    if let Some(caps) = CW_PAGES_RE.captures(html) {
        let b64_text = caps[1].trim();
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        if let Ok(raw) = STANDARD.decode(b64_text) {
            if raw.len() > 16 {
                let mut out = vec![0u8; raw.len() - 16];
                for i in 0..out.len() {
                    out[i] = raw[i + 16] ^ raw[i % 16];
                }
                if let Ok(json_str) = std::str::from_utf8(&out) {
                    if let Ok(urls) = serde_json::from_str::<Vec<String>>(json_str) {
                        return dedup_strings(urls);
                    }
                }
            }
        }
    }
    vec![]
}

async fn extract_ajax_pages(
    client: &Client,
    html_text: &str,
    chapter_url: &str,
    manifest: Option<&Value>,
) -> Vec<PageItem> {
    let Some(cfg) = manifest.and_then(|m| m.pointer("/config/ajax_pages")) else {
        return vec![];
    };
    let id_rx = cfg.get("id_rx").and_then(|v| v.as_str());
    let Some(url_template) = cfg.get("url").and_then(|v| v.as_str()) else {
        return vec![];
    };
    let items_key = cfg.get("items").and_then(|v| v.as_str()).unwrap_or("pages");
    let field_key = cfg
        .get("image_field")
        .and_then(|v| v.as_str())
        .unwrap_or("imageUrl");

    let mut ch_id: Option<String> = None;
    if let Some(rx_str) = id_rx {
        if let Ok(re) = Regex::new(rx_str) {
            ch_id = re
                .captures(html_text)
                .and_then(|c| c.get(1).map(|m| m.as_str().to_string()));
        }
    }
    if ch_id.is_none() {
        ch_id = AJAX_RE_CH
            .captures(html_text)
            .and_then(|c| c.get(1).map(|m| m.as_str().to_string()));
    }
    if ch_id.is_none() {
        ch_id = AJAX_RE_FALLBACK
            .captures(html_text)
            .and_then(|c| c.get(1).map(|m| m.as_str().to_string()));
    }

    let Some(ch_id) = ch_id else { return vec![] };
    let Ok(parsed) = Url::parse(chapter_url) else {
        return vec![];
    };
    let base = format!("{}://{}", parsed.scheme(), parsed.host_str().unwrap_or(""));
    let api_url = url_template
        .replace("{baseUrl}", &base)
        .replace("{id}", &ch_id);

    let Ok(res) = client
        .get(&api_url)
        .header("User-Agent", USER_AGENT)
        .header("Referer", chapter_url)
        .timeout(Duration::from_secs(20))
        .send()
        .await
    else {
        return vec![];
    };
    if !res.status().is_success() {
        return vec![];
    }
    let Ok(data) = res.json::<Value>().await else {
        return vec![];
    };

    let items = if let Some(obj) = data.as_object() {
        obj.get(items_key).and_then(|v| v.as_array()).cloned().unwrap_or_default()
    } else if let Some(arr) = data.as_array() {
        arr.clone()
    } else {
        vec![]
    };

    let strip_cfg = cfg.get("strip_join");
    let mut pages = Vec::new();

    for it in &items {
        if let (Some(scfg), Some(it_obj)) = (strip_cfg, it.as_object()) {
            if it_obj.get("isRedacted").and_then(|v| v.as_bool()).unwrap_or(false) {
                continue;
            }
            let parts_key = scfg
                .get("parts")
                .and_then(|v| v.as_str())
                .unwrap_or("strips");
            if let Some(strips) = it_obj.get(parts_key).and_then(|v| v.as_array()) {
                if strips.len() > 1 {
                    let strip_field = scfg
                        .get("url")
                        .and_then(|v| v.as_str())
                        .unwrap_or("imageUrl");
                    let order_field = scfg
                        .get("order")
                        .and_then(|v| v.as_str())
                        .unwrap_or("xOffsetPct");
                    let mut sorted_strips = strips.clone();
                    sorted_strips.sort_by(|a, b| {
                        let oa = a.get(order_field).and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let ob = b.get(order_field).and_then(|v| v.as_f64()).unwrap_or(0.0);
                        oa.partial_cmp(&ob).unwrap_or(std::cmp::Ordering::Equal)
                    });
                    let strip_urls: Vec<String> = sorted_strips
                        .iter()
                        .filter_map(|s| s.get(strip_field).and_then(|v| v.as_str()))
                        .map(|u| u.trim())
                        .filter(|u| !u.is_empty())
                        .map(|u| resolve_url(&base, u))
                        .filter(|u| !u.is_empty() && u != &base && u != &format!("{base}/") && !AD_IMG_RE.is_match(u))
                        .collect();
                    if strip_urls.len() >= 2 {
                        pages.push(PageItem::Strips(strip_urls));
                        continue;
                    }
                }
            }
        }

        let raw_u = if let Some(obj) = it.as_object() {
            if obj.get("isRedacted").and_then(|v| v.as_bool()).unwrap_or(false) {
                continue;
            }
            obj.get(field_key).and_then(|v| v.as_str())
        } else {
            it.as_str()
        };

        if let Some(raw_u) = raw_u {
            let trimmed = raw_u.trim();
            if trimmed.is_empty() {
                continue;
            }
            let u = resolve_url(&base, trimmed);
            if u.starts_with("http") && u != base && u != format!("{base}/") && !AD_IMG_RE.is_match(&u) {
                pages.push(PageItem::Single(u));
            }
        }
    }

    if pages.len() >= 2 {
        pages
    } else {
        vec![]
    }
}

const CURL_STATUS_MARKER: &str = "\n__AMODL_STATUS__:";

fn split_status_marker(raw: &str) -> (Option<u16>, String) {
    if let Some(idx) = raw.rfind(CURL_STATUS_MARKER) {
        let body = raw[..idx].to_string();
        let status_str = raw[idx + CURL_STATUS_MARKER.len()..].trim();
        let status = status_str.parse::<u16>().ok();
        return (status, body);
    }
    (None, raw.to_string())
}

fn http_not_found_error(status: u16) -> AppError {
    AppError::Other(format!(
        "صفحه چپتر در سورس یافت نشد (HTTP {status}). ممکن است لینک چپتر اشتباه باشد یا حذف شده باشد."
    ))
}

async fn fetch_html_via_cffi_with_status(url: &str) -> (Option<u16>, Option<String>) {
    let py_code = r#"
import sys, site, importlib
try:
    import curl_cffi
except ImportError:
    import subprocess
    subprocess.run([sys.executable, "-m", "pip", "install", "--quiet", "--no-cache-dir", "--break-system-packages", "curl_cffi"], check=True)
    u = site.getusersitepackages()
    if u not in sys.path:
        sys.path.insert(0, u)
    importlib.invalidate_caches()
from curl_cffi import requests
url = sys.argv[1]
try:
    r = requests.get(url, impersonate="chrome120", timeout=20)
    if r.status_code == 200 or r.status_code in (403, 404, 410, 503):
        sys.stdout.write(r.text)
    sys.stdout.write(f"\n__AMODL_STATUS__:{r.status_code}")
except Exception as e:
    sys.stderr.write(f"[AmoDL] cffi fetch error: {e}\n")
"#;
    let Ok(out) = Command::new("python3")
        .args(["-c", py_code, url])
        .output()
        .await
    else {
        return (None, None);
    };
    if !out.stderr.is_empty() {
        eprintln!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    if out.status.success() && !out.stdout.is_empty() {
        let raw = String::from_utf8_lossy(&out.stdout).to_string();
        let (status, body) = split_status_marker(&raw);
        let body_opt = if body.is_empty() { None } else { Some(body) };
        return (status, body_opt);
    }
    (None, None)
}

async fn fetch_html_resilient(
    client: &Client,
    chapter_url: &mut String,
    referer: &str,
) -> Result<String, AppError> {
    let mut html_text = String::new();
    let mut last_http_status: Option<u16> = None;

    if let Ok(res) = client
        .get(chapter_url.as_str())
        .header("User-Agent", USER_AGENT)
        .header("Referer", referer)
        .timeout(Duration::from_secs(25))
        .send()
        .await
    {
        let status = res.status();
        let code = status.as_u16();
        if status.is_success() {
            *chapter_url = res.url().to_string();
            html_text = res.text().await.unwrap_or_default();
        } else {
            last_http_status = Some(code);
            let body = res.text().await.unwrap_or_default();
            if is_cloudflare_challenge(&body) {
                html_text = body;
            } else if code == 404 || code == 410 {
                return Err(http_not_found_error(code));
            }
        }
    }

    // shortcut: uses system curl binary as fallback instead of Python curl_cffi Chrome JA3 impersonation, upgrade to `rquest` crate if strict JA3 spoofing is needed.
    if html_text.is_empty() {
        if let Ok(out) = Command::new("curl")
            .args([
                "-sSL",
                "-w",
                "\n__AMODL_STATUS__:%{http_code}",
                "--max-time",
                "25",
                "-A",
                USER_AGENT,
                chapter_url.as_str(),
            ])
            .output()
            .await
        {
            let raw = String::from_utf8_lossy(&out.stdout).to_string();
            let (status_opt, body) = split_status_marker(&raw);
            if let Some(code) = status_opt.filter(|&c| c > 0) {
                if (200..300).contains(&code) {
                    if !body.is_empty() {
                        html_text = body;
                    }
                } else {
                    last_http_status = Some(code);
                    if is_cloudflare_challenge(&body) {
                        html_text = body;
                    } else if code == 404 || code == 410 {
                        return Err(http_not_found_error(code));
                    }
                }
            } else if !body.is_empty() {
                html_text = body;
            }
        }
    }

    if html_text.is_empty() || is_cloudflare_challenge(&html_text) {
        let (cffi_status, cffi_body) = fetch_html_via_cffi_with_status(chapter_url.as_str()).await;
        if let Some(code) = cffi_status {
            if (200..300).contains(&code) {
                if let Some(body) = cffi_body {
                    html_text = body;
                }
            } else {
                last_http_status = Some(code);
                if let Some(body) = cffi_body {
                    if is_cloudflare_challenge(&body) {
                        html_text = body;
                    } else if code == 404 || code == 410 {
                        return Err(http_not_found_error(code));
                    }
                } else if code == 404 || code == 410 {
                    return Err(http_not_found_error(code));
                }
            }
        } else if let Some(body) = cffi_body {
            html_text = body;
        }
    }

    if html_text.is_empty() {
        if let Some(code) = last_http_status {
            return Err(AppError::Other(format!(
                "دریافت صفحه از سورس با خطای HTTP {code} مواجه شد."
            )));
        }
        return Err(AppError::Other(
            "دریافت محتوای صفحه با خطا مواجه شد یا سورس در دسترس نیست.".to_string(),
        ));
    }

    if is_cloudflare_challenge(&html_text) {
        let msg = if html_text.contains("Sorry, you have been blocked") {
            "آی‌پی سرور توسط فایروال ضدربات (Cloudflare WAF) این سورس مسدود (Block) شده است. لطفاً از سورس‌های دیگر استفاده کنید.".to_string()
        } else {
            "این سورس دارای سیستم ضدربات Cloudflare Turnstile است و در حال حاضر دانلود خودکار آن مسدود می‌باشد.".to_string()
        };
        return Err(AppError::CloudflareBlocked(msg));
    }

    Ok(html_text)
}

fn ensure_not_noveldex_novel_url(chapter_url: &str) -> Result<(), AppError> {
    let host_lower = Url::parse(chapter_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_lowercase()))
        .unwrap_or_default();
    if host_lower.contains("noveldex.")
        && chapter_url.to_ascii_lowercase().contains("/series/novel/")
    {
        return Err(AppError::Other(
            "لینک رمان (Novel) پشتیبانی نمی‌شود؛ فقط بخش کمیک/مانهوای NovelDex قابل دانلود است."
                .to_string(),
        ));
    }
    Ok(())
}

fn extract_next_data_initial_chapter_pages(html_text: &str, chapter_url: &str) -> Vec<String> {
    let doc = Html::parse_document(html_text);
    let Ok(next_sel) = Selector::parse("script#__NEXT_DATA__") else {
        return vec![];
    };
    let Some(script_el) = doc.select(&next_sel).next() else {
        return vec![];
    };
    let raw_json: String = script_el.text().collect();
    let Ok(val) = serde_json::from_str::<Value>(&raw_json) else {
        return vec![];
    };
    let Some(ch) = val.pointer("/props/pageProps/initialChapter") else {
        return vec![];
    };
    let raw_items = ch
        .get("images")
        .and_then(|v| v.as_array())
        .or_else(|| ch.get("pages").and_then(|v| v.as_array()));
    let Some(items) = raw_items else {
        return vec![];
    };

    let mut urls = Vec::with_capacity(items.len());
    for item in items {
        let cand = item
            .as_str()
            .or_else(|| item.get("url").and_then(|v| v.as_str()))
            .map(str::trim)
            .unwrap_or("");
        if cand.starts_with("http://") || cand.starts_with("https://") || cand.starts_with('/') {
            let resolved = resolve_url(chapter_url, cand);
            if resolved.starts_with("http://") || resolved.starts_with("https://") {
                urls.push(resolved);
            }
        }
    }
    dedup_strings(urls)
}

fn extract_mangak_title_id(raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if !(host == "mangak.io" || host.ends_with(".mangak.io")) {
        return None;
    }
    let segs: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    if segs.len() < 2 || segs[0] != "titles" {
        return None;
    }
    let id = segs[1].split('-').next().unwrap_or("").trim();
    (!id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric())).then(|| id.to_string())
}

fn stale_mangak_chapter_number(raw_url: &str) -> Option<f64> {
    let parsed = Url::parse(raw_url.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if !(host == "mangak.io" || host.ends_with(".mangak.io")) {
        return None;
    }
    let segs: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    if segs.len() != 3 || segs[0] != "titles" {
        return None;
    }
    let ch_lower = segs[2].to_ascii_lowercase();
    let num_str = ch_lower.strip_prefix("chapter-")?;
    num_str.parse::<f64>().ok().filter(|n| n.is_finite())
}

async fn resolve_mangak_api_chapter_url(
    client: &Client,
    api_origin: &str,
    chapter_url: &str,
) -> Option<String> {
    let title_id = extract_mangak_title_id(chapter_url)?;
    let target_num = stale_mangak_chapter_number(chapter_url).or_else(|| {
        let lower = chapter_url.to_ascii_lowercase();
        let pos = lower.rfind("-chapter-")?;
        let suffix = lower[pos + "-chapter-".len()..].trim_end_matches('/');
        suffix.split(['/', '?', '#']).next()?.parse::<f64>().ok()
    })?;
    let endpoint = format!("{}/titles/{}/chapters?limit=500", api_origin.trim_end_matches('/'), title_id);
    let res = client
        .get(&endpoint)
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/json")
        .header("Referer", "https://mangak.io/")
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let body: Value = res.json().await.ok()?;
    let chapters = body.pointer("/data/chapters").and_then(|v| v.as_array())?;
    for ch in chapters {
        let num = ch
            .get("number")
            .and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok())));
        if num == Some(target_num) {
            if let Some(rel) = ch.get("url").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                return Some(resolve_url("https://mangak.io/", rel));
            }
        }
    }
    None
}

async fn extract_html_pages(
    client: &Client,
    mut chapter_url: String,
    manifest: Option<&Value>,
) -> Result<Vec<PageItem>, AppError> {
    ensure_not_noveldex_novel_url(&chapter_url)?;

    if let Some(m) = manifest {
        if m.pointer("/config/pagesApi").is_some() {
            let api_pages = extract_pages_api(client, &chapter_url, m).await?;
            if !api_pages.is_empty() {
                return Ok(api_pages);
            }
        }
    }

    let referer = chapter_url.clone();
    let html_text = fetch_html_resilient(client, &mut chapter_url, &referer).await?;
    ensure_not_noveldex_novel_url(&chapter_url)?;
    let host_lower = Url::parse(&chapter_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_lowercase()))
        .unwrap_or_default();

    if host_lower.contains("lunatoons.") && LUNATOONS_LOCK_RE.is_match(&html_text) {
        return Err(AppError::ChapterLocked(
            "این چپتر در Lunatoons قفل (نیازمند سکه) است و هنوز رایگان نشده است.".to_string(),
        ));
    }

    if html_text.contains(r#""isRedacted":true"#)
        || html_text.contains(r#"\"isRedacted\":true"#)
        || html_text.contains(r#""isRedacted": true"#)
        || html_text.contains(r#"\"isRedacted\": true"#)
    {
        return Err(AppError::ChapterLocked(
            "این چپتر قفل/پولی (نیازمند سکه برای مطالعه) است و هنوز رایگان نشده است.".to_string(),
        ));
    }


    let ts_pages = extract_ts_reader_pages(&html_text, &chapter_url)?;
    if !ts_pages.is_empty() {
        return Ok(ts_pages.into_iter().map(PageItem::Single).collect());
    }

    let cw_pages = extract_cw_pages(&html_text);
    if !cw_pages.is_empty() {
        return Ok(cw_pages.into_iter().map(PageItem::Single).collect());
    }

    if let Some(vt_pages) = extract_vinetheme_pages(client, &chapter_url, &html_text).await? {
        return Ok(vt_pages);
    }

    let next_ch_pages = extract_next_data_initial_chapter_pages(&html_text, &chapter_url);
    if !next_ch_pages.is_empty() {
        return Ok(next_ch_pages.into_iter().map(PageItem::Single).collect());
    }

    let rsc_pages = extract_valir_or_rsc_pages(&html_text, &chapter_url);
    if rsc_pages.len() >= 2 {
        return Ok(rsc_pages.into_iter().map(PageItem::Single).collect());
    }

    let ajax_pages = extract_ajax_pages(client, &html_text, &chapter_url, manifest).await;
    if ajax_pages.len() >= 2 {
        return Ok(ajax_pages);
    }

    let doc = Html::parse_document(&html_text);

    // GenzToons / Meowing uid reader pattern
    if let Ok(uid_sel) = Selector::parse("#pages img[uid], img.myImage[uid], div#pages img[uid]") {
        let mut uid_urls = Vec::new();
        for el in doc.select(&uid_sel) {
            let v = el.value();
            if let Some(uid) = v.attr("uid").or_else(|| v.attr("data-uid")) {
                let clean_uid = uid.trim().trim_start_matches('/');
                if !clean_uid.is_empty() {
                    let full_url = if clean_uid.starts_with("http") {
                        clean_uid.to_string()
                    } else {
                        format!("https://cdn.meowing.org/uploads/{clean_uid}")
                    };
                    uid_urls.push(full_url);
                }
            }
        }
        let deduped = dedup_strings(uid_urls);
        if deduped.len() >= 2 {
            return Ok(deduped.into_iter().map(PageItem::Single).collect());
        }
    }
    if let Some(pages_cfg) = manifest.and_then(|m| m.get("pages")) {
        if let Some(sel_str) = pages_cfg.get("image_selector").and_then(|v| v.as_str()) {
            let attr = pages_cfg
                .get("image_attr")
                .and_then(|v| v.as_str())
                .unwrap_or("src");
            if let Ok(sel) = Selector::parse(sel_str) {
                let mut urls = Vec::new();
                for el in doc.select(&sel) {
                    let v = el.value();
                    let pick = |a: &str| {
                        v.attr(a).filter(|s| !s.trim().starts_with("data:") && !s.trim().is_empty())
                    };
                    let u = pick(attr)
                        .or_else(|| pick("data-original-src"))
                        .or_else(|| pick("data-original"))
                        .or_else(|| pick("data-src"))
                        .or_else(|| pick("data-lazy-src"))
                        .or_else(|| pick("data-default-src"))
                        .or_else(|| pick("data-cfsrc"))
                        .or_else(|| pick("src"));
                    if let Some(u) = u {
                        if !AD_IMG_RE.is_match(u) {
                            urls.push(resolve_url(&chapter_url, u.trim()));
                        }
                    }
                }
                let deduped = dedup_strings(urls);
                if deduped.len() >= 2 {
                    return Ok(deduped.into_iter().map(PageItem::Single).collect());
                }
            }
        }
    }

    let candidates: &[(&str, &[&str])] = &[
        (
            "img[data-reader-page-image], [data-reader-page-image] img, img[data-reader-index], [data-reader-index] img, img[data-comic-page='true'], img.r-page-img",
            &["src", "data-src", "data-original-src", "data-original", "data-lazy-src"],
        ),
        (
            "#strip-reader img.reader-page, img.reader-page",
            &["src", "data-src", "data-original-src", "data-original", "data-lazy-src"],
        ),
        (
            ".reader__pages img, .reader__item img",
            &["src", "data-src", "data-original-src", "data-original", "data-lazy-src"],
        ),
        (
            "div.chapter-body img, div.reading-content img, .wp-manga-chapter-img",
            &["data-original-src", "data-original", "data-src", "data-lazy-src", "src"],
        ),
        (
            ".comic-contain img, .comic-contain amp-img, amp-img.comic-contain__item",
            &["data-original-src", "data-original", "data-src", "src"],
        ),
        (
            "#readerarea img, .readerarea img, div#readerarea img",
            &["data-original-src", "data-original", "data-src", "data-lazy-src", "src"],
        ),
        (
            "div#chapter-content img, div.chapter-images img",
            &["data-original-src", "data-original", "data-src", "data-lazy-src", "src"],
        ),
        (
            ".page-break img, .chapter-image img, div[class*='page'] img",
            &["data-original-src", "data-original", "data-src", "data-lazy-src", "src"],
        ),
        (
            "#chapter-reader img, img.chapter-img, div.reader-area img, img.mgr-page",
            &["data-original-src", "data-original", "data-src", "data-lazy-src", "src"],
        ),
        (
            "img[src*='chapter'], img[data-src*='chapter'], img.imgholder",
            &["data-original-src", "data-original", "data-src", "src"],
        ),
    ];

    for (sel_str, attrs) in candidates {
        if let Ok(sel) = Selector::parse(sel_str) {
            let mut urls = Vec::new();
            for el in doc.select(&sel) {
                let v = el.value();
                let u = attrs.iter().find_map(|a| {
                    v.attr(a).filter(|s| !s.trim().starts_with("data:") && !s.trim().is_empty())
                });
                if let Some(u) = u {
                    if !AD_IMG_RE.is_match(u) {
                        urls.push(resolve_url(&chapter_url, u.trim()));
                    }
                }
            }
            let deduped = dedup_strings(urls);
            if deduped.len() >= 2 {
                return Ok(deduped.into_iter().map(PageItem::Single).collect());
            }
        }
    }

    // If no reader pages were found, verify if chapter is locked/premium
    let lock_selectors = [
        ".lock-container",
        ".lock-card",
        ".lock-status",
        ".fa-coins",
        "[class*='chapter-lock']",
        "[class*='coin-lock']",
        "[class*='early-access']",
        "[class*='badge-locked']",
        "[data-bs-target*='locked']",
    ];
    for ls in lock_selectors {
        if let Ok(sel) = Selector::parse(ls) {
            for el in doc.select(&sel) {
                let in_modal = el.ancestors().any(|a| {
                    if let Some(elem) = a.value().as_element() {
                        elem.id() == Some("lockedChapterModal") || elem.classes().any(|c| c == "modal")
                    } else {
                        false
                    }
                });
                if in_modal {
                    continue;
                }
                let txt: String = el.text().collect::<Vec<_>>().join(" ").trim().to_string();
                let detail = if txt.is_empty() {
                    String::new()
                } else {
                    let truncated: String = txt.chars().take(80).collect();
                    format!(" ({truncated})")
                };
                return Err(AppError::ChapterLocked(format!("این چپتر قفل است{detail}")));
            }
        }
    }

    if host_lower.contains("luacomic.org")
        && !html_text.contains("data-comic-page")
        && LUACOMIC_PAID_RE.is_match(&html_text)
    {
        return Err(AppError::ChapterLocked(
            "این چپتر در LuaComic پولی است و هنوز رایگان نشده است.".to_string(),
        ));
    }

    if is_clean_html_locked(&html_text) {
        return Err(AppError::ChapterLocked(
            "این چپتر قفل/پولی (Premium یا نیازمند سکه) است و هنوز رایگان نشده است.".to_string(),
        ));
    }

    if let Ok(title_sel) = Selector::parse("title") {
        if let Some(title_el) = doc.select(&title_sel).next() {
            let title_txt: String = title_el.text().collect();
            if PREM_RE.is_match(&title_txt) {
                return Err(AppError::ChapterLocked(
                    "این چپتر پولی (Premium/Early Access) است و هنوز رایگان نشده است."
                        .to_string(),
                ));
            }
        }
    }

    Ok(vec![])
}

fn decode_percent_lossy(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_iken_chapter_url(chapter_url: &str) -> Option<(String, String, String)> {
    let parsed = Url::parse(chapter_url.trim()).ok()?;
    let host = parsed.host_str()?.to_lowercase();
    let clean_host = host
        .strip_prefix("www.")
        .or_else(|| host.strip_prefix("api."))
        .unwrap_or(&host);
    let api_origin = match clean_host {
        "vortexscans.org" => "https://api.vortexscans.org",
        "nyxscans.com" => "https://api.nyxscans.com",
        _ => return None,
    };
    let segs: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    if segs.len() < 3 || !segs[0].eq_ignore_ascii_case("series") {
        return None;
    }
    let manga_slug = decode_percent_lossy(segs[1]);
    let chapter_slug = decode_percent_lossy(segs[2]);
    if manga_slug.is_empty() || chapter_slug.is_empty() {
        return None;
    }
    Some((api_origin.to_string(), manga_slug, chapter_slug))
}

fn parse_iken_chapter_json(v: &Value) -> Result<Vec<PageItem>, AppError> {
    let Some(ch) = v.get("chapter") else {
        return Ok(vec![]);
    };
    let price = ch.get("price").and_then(|x| x.as_i64()).unwrap_or(0);
    let is_purchased = ch.get("isPurchased").and_then(|x| x.as_bool()) == Some(true);
    let is_accessible = ch.get("isAccessible").and_then(|x| x.as_bool());
    let is_locked = ch.get("isLocked").and_then(|x| x.as_bool()) == Some(true)
        || ch.get("isPermanentlyLocked").and_then(|x| x.as_bool()) == Some(true)
        || ch.get("isLockedByCoins").and_then(|x| x.as_bool()) == Some(true)
        || is_accessible == Some(false)
        || (price > 0 && !is_purchased && is_accessible != Some(true));
    if is_locked {
        return Err(AppError::ChapterLocked(
            "این چپتر قفل است (نیاز به سکه برای آزادسازی دارد).".to_string(),
        ));
    }
    let Some(images) = ch.get("images").and_then(|x| x.as_array()) else {
        return Ok(vec![]);
    };
    let mut items: Vec<(i64, usize, String)> = images
        .iter()
        .enumerate()
        .filter_map(|(idx, img)| {
            let url = img.get("url").and_then(|u| u.as_str())?.trim().to_string();
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                return None;
            }
            let order = img
                .get("order")
                .and_then(|o| o.as_i64())
                .unwrap_or(idx as i64);
            Some((order, idx, url))
        })
        .collect();
    items.sort_by_key(|(order, idx, _)| (*order, *idx));

    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for (_, _, url) in items {
        if seen.insert(url.clone()) {
            out.push(PageItem::Single(url));
        }
    }
    Ok(out)
}

async fn extract_iken_api_pages(client: &Client, chapter_url: &str) -> Result<Vec<PageItem>, AppError> {
    let Some((api_origin, manga_slug, chapter_slug)) = parse_iken_chapter_url(chapter_url) else {
        return Ok(vec![]);
    };
    let site_origin = api_origin.replace("://api.", "://");
    let Ok(api_url) = Url::parse_with_params(
        &format!("{api_origin}/api/chapter"),
        &[("mangaslug", manga_slug.as_str()), ("chapterslug", chapter_slug.as_str())],
    ) else {
        return Ok(vec![]);
    };
    let Ok(res) = client
        .get(api_url)
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/json")
        .header("Origin", &site_origin)
        .header("Referer", format!("{site_origin}/"))
        .timeout(Duration::from_secs(20))
        .send()
        .await
    else {
        return Ok(vec![]);
    };
    if !res.status().is_success() {
        return Ok(vec![]);
    }
    let Ok(v) = res.json::<Value>().await else {
        return Ok(vec![]);
    };
    parse_iken_chapter_json(&v)
}

async fn extract_vortex_pages(client: &Client, chapter_url: &str) -> Result<Vec<PageItem>, AppError> {
    let Ok(res) = client
        .get(chapter_url)
        .header("User-Agent", USER_AGENT)
        .header("Referer", "https://vortexscans.org/")
        .timeout(Duration::from_secs(25))
        .send()
        .await
    else {
        return Ok(vec![]);
    };
    if !res.status().is_success() {
        return Ok(vec![]);
    }
    let Ok(text) = res.text().await else {
        return Ok(vec![]);
    };

    if MADARA_LOCK_RE.is_match(&text) {
        return Err(AppError::ChapterLocked(
            "این چپتر قفل است (نیاز به سکه برای آزادسازی دارد).".to_string(),
        ));
    }

    let doc = Html::parse_document(&text);
    let mut urls = Vec::new();
    let mut seen = HashSet::new();

    if let Ok(sel) = Selector::parse("img[data-reader-page-image='true'], img[alt*='Page']") {
        for img in doc.select(&sel) {
            let v = img.value();
            let u = v
                .attr("src")
                .or_else(|| v.attr("data-src"))
                .or_else(|| v.attr("data-cfsrc"))
                .or_else(|| v.attr("data-lazy-src"));
            if let Some(u) = u {
                let u_trim = u.trim();
                if !u_trim.starts_with("data:")
                    && u_trim.starts_with("http")
                    && u_trim.contains("upload/series/")
                    && !AD_IMG_RE.is_match(u_trim)
                    && !FEAT_RE.is_match(u_trim)
                    && seen.insert(u_trim.to_string())
                {
                    urls.push(PageItem::Single(u_trim.to_string()));
                }
            }
        }
    }

    if urls.is_empty() {
        if let Ok(sel) = Selector::parse("img") {
            for img in doc.select(&sel) {
                let v = img.value();
                let u = v.attr("src").or_else(|| v.attr("data-src")).unwrap_or("");
                let u_trim = u.trim();
                if u_trim.contains("storage.vortexscans.org/upload/series/")
                    && !AD_IMG_RE.is_match(u_trim)
                    && !FEAT_RE.is_match(u_trim)
                    && seen.insert(u_trim.to_string())
                {
                    urls.push(PageItem::Single(u_trim.to_string()));
                }
            }
        }
    }

    Ok(urls)
}

fn is_asura_chapter_locked(chap: &Value) -> bool {
    if chap.get("is_premium").and_then(|v| v.as_bool()) != Some(true) {
        return false;
    }
    if let Some(until) = chap
        .get("early_access_until")
        .or_else(|| chap.get("unlock_at"))
        .and_then(|v| v.as_str())
    {
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(until) {
            return dt.with_timezone(&Utc) > Utc::now();
        }
    }
    true
}

fn asura_locked_error(chap: &Value) -> AppError {
    let until_str = chap
        .get("early_access_until")
        .or_else(|| chap.get("unlock_at"))
        .and_then(|v| v.as_str())
        .map(|u| format!(" (زمان آزادسازی: {u})"))
        .unwrap_or_default();
    AppError::ChapterLocked(format!(
        "این چپتر در Asura Scans پولی (Early Access) است و هنوز رایگان نشده است{until_str}."
    ))
}

fn extract_asura_pages_from_chap(chap: &Value) -> Vec<PageItem> {
    let mut pages = Vec::new();
    if let Some(raw_pages) = chap.get("pages").and_then(|v| v.as_array()) {
        for p in raw_pages {
            if let Some(u) = p.get("url").and_then(|v| v.as_str()) {
                pages.push(PageItem::Single(u.trim().to_string()));
            } else if let Some(u) = p.as_str() {
                pages.push(PageItem::Single(u.trim().to_string()));
            }
        }
    }
    pages
}

async fn fetch_asura_chapter_pages(client: &Client, api_url: &str) -> Result<Vec<PageItem>, AppError> {
    let Ok(res) = client
        .get(api_url)
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(15))
        .send()
        .await
    else {
        return Ok(vec![]);
    };
    if !res.status().is_success() {
        return Ok(vec![]);
    }
    let Ok(data) = res.json::<Value>().await else {
        return Ok(vec![]);
    };
    let Some(chap) = data.pointer("/data/chapter") else {
        return Ok(vec![]);
    };
    if is_asura_chapter_locked(chap) {
        return Err(asura_locked_error(chap));
    }
    let pages = extract_asura_pages_from_chap(chap);
    if !pages.is_empty() {
        return Ok(pages);
    }

    // CDN caches /chapters/{id} for 10m; if early_access_until passed but stale response had is_premium=true and empty pages, bust cache once.
    if chap.get("is_premium").and_then(|v| v.as_bool()) == Some(true) {
        let busted = format!("{api_url}?_cb={}", Utc::now().timestamp_millis());
        if let Ok(b_res) = client
            .get(&busted)
            .header("User-Agent", USER_AGENT)
            .header("Accept", "application/json")
            .header("Cache-Control", "no-cache")
            .timeout(Duration::from_secs(15))
            .send()
            .await
        {
            if b_res.status().is_success() {
                if let Ok(b_data) = b_res.json::<Value>().await {
                    if let Some(b_chap) = b_data.pointer("/data/chapter") {
                        if is_asura_chapter_locked(b_chap) {
                            return Err(asura_locked_error(b_chap));
                        }
                        return Ok(extract_asura_pages_from_chap(b_chap));
                    }
                }
            }
        }
    }
    Ok(vec![])
}

async fn extract_asura_pages(client: &Client, chapter_url: &str) -> Result<Vec<PageItem>, AppError> {
    let Ok(parsed) = Url::parse(chapter_url) else {
        return Ok(vec![]);
    };
    let segments: Vec<&str> = parsed.path().split('/').filter(|s| !s.is_empty()).collect();
    let mut slug = None;
    let mut ch_num = None;

    for (idx, &s) in segments.iter().enumerate() {
        let s_lower = s.to_lowercase();
        if (s_lower == "comics" || s_lower == "series") && idx + 1 < segments.len() {
            slug = Some(segments[idx + 1].to_lowercase());
        }
        if (s_lower == "chapter" || s_lower == "ch") && idx + 1 < segments.len() {
            let next = segments[idx + 1].to_lowercase();
            ch_num = Some(
                next.strip_prefix("chapter-")
                    .or_else(|| next.strip_prefix("ch-"))
                    .unwrap_or(&next)
                    .to_string(),
            );
        } else if s_lower.starts_with("chapter-") {
            ch_num = Some(s_lower.strip_prefix("chapter-").unwrap_or(&s_lower).to_string());
        } else if s_lower.starts_with("ch-") {
            ch_num = Some(s_lower.strip_prefix("ch-").unwrap_or(&s_lower).to_string());
        }
    }

    if slug.is_none() && segments.len() >= 2 {
        slug = Some(segments[segments.len() - 2].to_lowercase());
    }
    if ch_num.is_none() && !segments.is_empty() {
        let last = segments.last().copied().unwrap_or("").to_lowercase();
        ch_num = Some(
            last.strip_prefix("chapter-")
                .or_else(|| last.strip_prefix("ch-"))
                .unwrap_or(&last)
                .to_string(),
        );
    }

    let (Some(slug), Some(ch_num)) = (slug, ch_num) else {
        return Ok(vec![]);
    };

    let mut slugs_to_try = vec![slug.clone()];
    if let Some(pos) = slug.rfind('-') {
        let suffix = &slug[pos + 1..];
        if suffix.len() >= 6 && suffix.chars().all(|c| c.is_ascii_hexdigit()) {
            slugs_to_try.push(slug[..pos].to_string());
        }
    }

    for s_try in &slugs_to_try {
        let api_url = format!("https://api.asurascans.com/api/series/{s_try}/chapters/{ch_num}");
        let pages = fetch_asura_chapter_pages(client, &api_url).await?;
        if !pages.is_empty() {
            return Ok(pages);
        }
    }

    // Fallback: Query chapter list to find by number/slug
    for s_try in &slugs_to_try {
        let list_url = format!("https://api.asurascans.com/api/series/{s_try}/chapters");
        let Ok(res) = client
            .get(&list_url)
            .header("User-Agent", USER_AGENT)
            .header("Accept", "application/json")
            .timeout(Duration::from_secs(15))
            .send()
            .await
        else {
            continue;
        };

        if res.status().is_success() {
            if let Ok(data) = res.json::<Value>().await {
                if let Some(chapters) = data.get("data").and_then(|v| v.as_array()) {
                    let target_num = ch_num.parse::<f64>().ok();
                    for c in chapters {
                        let matches_num = target_num.is_some() && c.get("number").and_then(|v| v.as_f64()) == target_num;
                        let matches_slug = c.get("slug").and_then(|v| v.as_str()) == Some(&ch_num)
                            || c.get("slug").and_then(|v| v.as_str()) == Some(&format!("chapter-{ch_num}"));
                        if matches_num || matches_slug {
                            if is_asura_chapter_locked(c) {
                                return Err(asura_locked_error(c));
                            }
                            if let Some(chap_id) = c.get("id").and_then(|v| v.as_i64()) {
                                let c_url = format!("https://api.asurascans.com/api/series/{s_try}/chapters/{chap_id}");
                                let pages = fetch_asura_chapter_pages(client, &c_url).await?;
                                if !pages.is_empty() {
                                    return Ok(pages);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(vec![])
}

fn split_js_top_level_args(s: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    let mut in_str: Option<char> = None;
    let mut esc = false;
    for ch in s.chars() {
        if let Some(q) = in_str {
            cur.push(ch);
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == q {
                in_str = None;
            }
        } else {
            match ch {
                '"' | '\'' => {
                    in_str = Some(ch);
                    cur.push(ch);
                }
                '(' | '[' | '{' => {
                    depth += 1;
                    cur.push(ch);
                }
                ')' | ']' | '}' => {
                    depth -= 1;
                    cur.push(ch);
                }
                ',' if depth == 0 => {
                    args.push(cur.trim().to_string());
                    cur.clear();
                }
                _ => cur.push(ch),
            }
        }
    }
    if !cur.trim().is_empty() {
        args.push(cur.trim().to_string());
    }
    args
}

fn parse_js_literal(tok: &str) -> Value {
    let t = tok.trim();
    if t == "true" {
        return Value::Bool(true);
    }
    if t == "false" {
        return Value::Bool(false);
    }
    if t == "null" || t == "void 0" || t == "undefined" {
        return Value::Null;
    }
    if t.starts_with('"') && t.ends_with('"') {
        if let Ok(s) = serde_json::from_str::<String>(t) {
            return Value::String(s);
        }
    }
    if let Ok(n) = t.parse::<i64>() {
        return Value::Number(n.into());
    }
    Value::String(t.to_string())
}

fn parse_kuaikan_comic_html(html: &str) -> Result<Vec<String>, AppError> {
    let marker = "window.__NUXT__=(function(";
    let Some(start) = html.find(marker) else {
        return Ok(vec![]);
    };
    let p_start = start + marker.len();
    let Some(p_end_rel) = html[p_start..].find("){") else {
        return Ok(vec![]);
    };
    let p_end = p_start + p_end_rel;
    let params: Vec<&str> = html[p_start..p_end].split(',').map(|s| s.trim()).collect();

    let after_params = &html[p_end + 1..];
    let script_end = after_params.find("</script>").unwrap_or(after_params.len());
    let chunk = after_params[..script_end].trim_end();

    let mut depth = 0i32;
    let mut in_str: Option<char> = None;
    let mut esc = false;
    let mut body_end = None;
    for (idx, ch) in chunk.char_indices() {
        if let Some(q) = in_str {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == q {
                in_str = None;
            }
        } else {
            match ch {
                '"' | '\'' => in_str = Some(ch),
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        body_end = Some(idx);
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    let Some(body_end) = body_end else {
        return Ok(vec![]);
    };

    let body = &chunk[1..body_end];
    let mut args_str = chunk[body_end + 1..].trim();
    args_str = args_str.trim_end_matches(';').trim_end();
    args_str = args_str.strip_suffix(')').unwrap_or(args_str).trim_end();
    args_str = args_str.strip_suffix(')').unwrap_or(args_str).trim_end();
    let Some(args_inner) = args_str.strip_prefix('(') else {
        return Ok(vec![]);
    };

    let raw_args = split_js_top_level_args(args_inner);
    let mut env = HashMap::new();
    for (p, a) in params.iter().zip(raw_args.iter()) {
        env.insert(*p, parse_js_literal(a));
    }

    let resolve = |tok: &str| -> Value {
        let t = tok.trim();
        env.get(t).cloned().unwrap_or_else(|| parse_js_literal(t))
    };

    if let Ok(re_lock) = Regex::new(r"comicInfo:\{[^}]*?locked:([^,}]+)") {
        if let Some(c) = re_lock.captures(body) {
            if resolve(&c[1]).as_bool() == Some(true) {
                return Err(AppError::ChapterLocked(
                    "این چپتر در Kuaikan قفل/پولی (VIP یا نیازمند کوین) است و هنوز رایگان نشده است."
                        .to_string(),
                ));
            }
        }
    }
    if let Ok(re_status) = Regex::new(r"status:([^,}]+)") {
        if let Some(c) = re_status.captures(body) {
            if resolve(&c[1]).as_i64() == Some(10103) {
                return Err(AppError::ChapterLocked(
                    "این چپتر در Kuaikan قفل/پولی (VIP یا نیازمند کوین) است و هنوز رایگان نشده است."
                        .to_string(),
                ));
            }
        }
    }

    let mut urls = Vec::new();
    if let Some(imgs_start) = body.find("comic_images:[") {
        let after = &body[imgs_start + "comic_images:[".len()..];
        if let Some(imgs_end) = after.find(']') {
            let arr_str = &after[..imgs_end];
            if let Ok(item_re) = Regex::new(r"\{[^}]*?url:([^,}]+)(?:,[^}]*?url1280:([^,}]+))?[^}]*\}") {
                for cap in item_re.captures_iter(arr_str) {
                    let u1280 = cap
                        .get(2)
                        .and_then(|m| resolve(m.as_str()).as_str().map(|s| s.to_string()))
                        .filter(|s| s.starts_with("http"));
                    let u640 = cap
                        .get(1)
                        .and_then(|m| resolve(m.as_str()).as_str().map(|s| s.to_string()))
                        .filter(|s| s.starts_with("http"));
                    if let Some(u) = u1280.or(u640) {
                        urls.push(
                            u.replace(r"\u002F", "/")
                                .replace(r"\/", "/")
                                .replace("&amp;", "&"),
                        );
                    }
                }
            }
        }
    }

    Ok(dedup_strings(urls))
}

async fn extract_kuaikan_pages(client: &Client, chapter_url: &str) -> Result<Vec<PageItem>, AppError> {
    let cid_re = Regex::new(r"(?:/web/comic/|/webs/comic-next/|/mobile/comics/)(\d+)").unwrap();
    let Some(cid) = cid_re.captures(chapter_url).and_then(|c| c.get(1)).map(|m| m.as_str()) else {
        return Ok(vec![]);
    };
    let target = format!("https://www.kuaikanmanhua.com/webs/comic-next/{cid}");
    let Ok(res) = client
        .get(&target)
        .header("User-Agent", USER_AGENT)
        .header("Referer", "https://www.kuaikanmanhua.com/")
        .timeout(Duration::from_secs(20))
        .send()
        .await
    else {
        return Ok(vec![]);
    };
    if !res.status().is_success() {
        return Ok(vec![]);
    }
    let html = res.text().await.unwrap_or_default();
    let urls = parse_kuaikan_comic_html(&html)?;
    Ok(urls.into_iter().map(PageItem::Single).collect())
}

fn decode_acqq_data(data: &str, nonce: &str) -> Option<String> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    static NONCE_SPLIT_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\d+[a-zA-Z]+").unwrap());

    let chunks: Vec<&str> = NONCE_SPLIT_RE.find_iter(nonce).map(|m| m.as_str()).collect();
    if chunks.is_empty() {
        return None;
    }
    let mut chars: Vec<char> = data.chars().collect();
    for chunk in chunks.iter().rev() {
        let digit_len = chunk.bytes().take_while(|b| b.is_ascii_digit()).count();
        let loc = chunk[..digit_len].parse::<usize>().ok()? & 255;
        let len = chunk.len() - digit_len;
        if loc < chars.len() {
            let end = (loc + len).min(chars.len());
            chars.drain(loc..end);
        }
    }
    let cleaned: String = chars
        .into_iter()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '+' || *c == '/' || *c == '=')
        .collect();
    let decoded = STANDARD.decode(cleaned.as_bytes()).ok()?;
    String::from_utf8(decoded).ok()
}

fn eval_simple_string_concat(expr: &str) -> Option<String> {
    let mut out = String::new();
    for part in expr.split('+') {
        let t = part.trim();
        if (t.starts_with('\'') && t.ends_with('\'')) || (t.starts_with('"') && t.ends_with('"')) {
            out.push_str(&t[1..t.len() - 1]);
        } else {
            return None;
        }
    }
    Some(out)
}

async fn eval_acqq_nonces(exprs: &[String]) -> Vec<String> {
    if exprs.is_empty() {
        return vec![];
    }
    let js = r#"
const fs = require('fs');
const vm = require('vm');
const exprs = JSON.parse(fs.readFileSync(0, 'utf8'));
const out = [];
const docStub = {
  children: [{}],
  childNodes: [{}],
  documentElement: {},
  body: {},
  getElementsByTagName: () => [{}],
  getElementById: () => ({}),
  querySelector: () => ({}),
  querySelectorAll: () => [{}],
  createElement: () => ({}),
};
for (const expr of exprs) {
  try {
    const val = String(
      vm.runInNewContext(
        'var window = this, self = this; (' + expr + ')',
        { document: docStub },
        { timeout: 200 }
      )
    );
    if (/^[0-9a-fA-F]{16,}$/.test(val)) out.push(val);
  } catch {}
}
console.log(JSON.stringify(out));
"#;
    if let Ok(mut child) = Command::new("node")
        .args(["-e", js])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            let payload = serde_json::to_vec(exprs).unwrap_or_default();
            let _ = stdin.write_all(&payload).await;
            let _ = stdin.flush().await;
        }
        if let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output()).await {
            if out.status.success() {
                if let Ok(vals) = serde_json::from_slice::<Vec<String>>(&out.stdout) {
                    if !vals.is_empty() {
                        return vals;
                    }
                }
            }
        }
    }
    exprs
        .iter()
        .filter_map(|e| eval_simple_string_concat(e))
        .filter(|s| s.len() >= 16 && s.chars().all(|c| c.is_ascii_hexdigit()))
        .collect()
}

fn parse_acqq_payload(data: &str, nonces: &[String]) -> Result<Vec<PageItem>, AppError> {
    const PLACEHOLDER_HASH: &str = "a1827afc3b8d37cfd3f7242cc713f5751";
    let mut parsed_json: Option<Value> = None;
    for nonce in nonces.iter().rev() {
        if let Some(raw) = decode_acqq_data(data, nonce) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if v.get("picture").and_then(|p| p.as_array()).is_some() {
                    parsed_json = Some(v);
                    break;
                }
            }
        }
    }
    let Some(v) = parsed_json else {
        return Ok(vec![]);
    };

    let pics = v
        .get("picture")
        .and_then(|p| p.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[]);
    let is_locked = v
        .get("chapter")
        .and_then(|c| c.get("canRead"))
        .and_then(|b| b.as_bool())
        == Some(false)
        || v.get("chapter")
            .and_then(|c| c.get("is_app_chapter"))
            .and_then(|b| b.as_i64())
            == Some(1)
        || (v.get("chapter")
            .and_then(|c| c.get("vipStatus"))
            .and_then(|b| b.as_i64())
            == Some(2)
            && pics.len() == 1)
        || (pics.len() == 1
            && pics[0]
                .get("url")
                .and_then(|u| u.as_str())
                .map(|u| u.contains(PLACEHOLDER_HASH))
                == Some(true));
    if is_locked {
        return Err(AppError::ChapterLocked(
            "این چپتر در ac.qq.com قفل (VIP / پولی) است.".to_string(),
        ));
    }

    let pages: Vec<PageItem> = pics
        .iter()
        .filter_map(|p| p.get("url").and_then(|u| u.as_str()))
        .filter(|u| u.starts_with("http") && !u.contains(PLACEHOLDER_HASH))
        .map(|u| PageItem::Single(u.to_string()))
        .collect();
    Ok(pages)
}

async fn parse_acqq_html(html: &str) -> Result<Vec<PageItem>, AppError> {
    static DATA_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"var\s+DATA\s*=\s*'([^']+)'"#).unwrap());
    static WIN_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"window\s*\[[^\]]+\]\s*=\s*([^;]+);"#).unwrap());

    if is_cloudflare_challenge(html) {
        return Err(AppError::CloudflareBlocked(
            "صفحه توسط Cloudflare مسدود شده است.".to_string(),
        ));
    }
    let Some(data) = DATA_RE.captures(html).and_then(|c| c.get(1)).map(|m| m.as_str()) else {
        return Ok(vec![]);
    };
    let exprs: Vec<String> = WIN_RE
        .captures_iter(html)
        .filter_map(|c| c.get(1).map(|m| m.as_str().trim().to_string()))
        .collect();
    let nonces = eval_acqq_nonces(&exprs).await;
    parse_acqq_payload(data, &nonces)
}

async fn fetch_acqq_via_curl(chapter_url: &str) -> Option<String> {
    let out = Command::new("curl")
        .args([
            "-sSL",
            "--max-time",
            "25",
            "-A",
            USER_AGENT,
            "-e",
            "https://ac.qq.com/",
            chapter_url,
        ])
        .output()
        .await
        .ok()?;
    let body = String::from_utf8_lossy(&out.stdout).to_string();
    (!body.is_empty()).then_some(body)
}

async fn extract_acqq_pages(client: &Client, chapter_url: &str) -> Result<Vec<PageItem>, AppError> {
    if let Ok(res) = client
        .get(chapter_url)
        .header("User-Agent", USER_AGENT)
        .header("Referer", "https://ac.qq.com/")
        .timeout(Duration::from_secs(20))
        .send()
        .await
    {
        if res.status().is_success() {
            let html = res.text().await.unwrap_or_default();
            let pages = parse_acqq_html(&html).await?;
            if !pages.is_empty() {
                return Ok(pages);
            }
        }
    }
    if let Some(curl_html) = fetch_acqq_via_curl(chapter_url).await {
        return parse_acqq_html(&curl_html).await;
    }
    Ok(vec![])
}

fn parse_magus_pages(html: &str, chapter_url: &str) -> Result<Vec<PageItem>, AppError> {
    let doc = Html::parse_document(html);
    let mut urls = Vec::new();
    if let Ok(sel) = Selector::parse(
        "img[data-reader-page-image], [data-reader-page-image] img, img[data-reader-index]",
    ) {
        let attrs = ["src", "data-src", "data-original-src", "data-original", "data-lazy-src"];
        for img in doc.select(&sel) {
            let v = img.value();
            let raw = attrs
                .iter()
                .find_map(|a| v.attr(a).map(str::trim).filter(|s| !s.is_empty() && !s.starts_with("data:")));
            if let Some(u) = raw {
                let full = resolve_url(chapter_url, u);
                if !AD_IMG_RE.is_match(&full) && !FEAT_RE.is_match(&full) {
                    urls.push(full);
                }
            }
        }
    }
    let deduped = dedup_strings(urls);
    if !deduped.is_empty() {
        return Ok(deduped.into_iter().map(PageItem::Single).collect());
    }

    let is_ts_locked = [
        "isLocked:!0",
        "isLocked:true",
        "isLockedByCoins:!0",
        "isPermanentlyLocked:!0",
        "isShortLinkLocked:!0",
        "isAccessible:!1",
    ]
    .iter()
    .any(|pat| html.contains(pat));
    if is_ts_locked || is_clean_html_locked(html) {
        return Err(AppError::ChapterLocked(
            "این چپتر قفل/پولی (نیازمند سکه در Magus Manga) است و هنوز رایگان نشده است.".to_string(),
        ));
    }

    Ok(vec![])
}

fn mangahub_random_key() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0x1234_5678_9abc_def0);
    format!("{:032x}", nanos ^ 0x9e37_79b9_7f4a_7c15_u128)
}

fn extract_mangahub_chapter_ref(chapter_url: &str) -> Option<(String, String)> {
    let u = Url::parse(chapter_url.trim()).ok()?;
    let mut segs = u.path_segments()?;
    let (Some("chapter"), Some(slug), Some(ch_seg)) = (segs.next(), segs.next(), segs.next())
    else {
        return None;
    };
    let num_str = ch_seg.strip_prefix("chapter-").unwrap_or(ch_seg);
    let num: f64 = num_str.parse().ok()?;
    let clean_num = if (num - num.trunc()).abs() < f64::EPSILON {
        format!("{}", num as i64)
    } else {
        num.to_string()
    };
    Some((slug.to_string(), clean_num))
}

fn parse_mangahub_pages_json(pages_str: &str) -> Result<Vec<PageItem>, AppError> {
    let val: serde_json::Value = serde_json::from_str(pages_str)
        .map_err(|e| AppError::Other(format!("MangaHub invalid pages JSON: {e}")))?;
    let paths: Vec<String> = match val {
        serde_json::Value::Object(map) => {
            if let (Some(serde_json::Value::String(prefix)), Some(serde_json::Value::Array(items))) =
                (map.get("p"), map.get("i"))
            {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| format!("{prefix}{s}")))
                    .collect()
            } else {
                map.values()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            }
        }
        serde_json::Value::Array(items) => items
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    };

    Ok(paths
        .into_iter()
        .map(|p| {
            let url = if p.starts_with("http://") || p.starts_with("https://") {
                p
            } else {
                format!("https://imgx.mghcdn.com/{}", p.trim_start_matches('/'))
            };
            PageItem::Single(url)
        })
        .collect())
}

fn decrypt_mangahub_pages_json(
    pages: &str,
    crypto_val: &serde_json::Value,
) -> Result<String, AppError> {
    use aes_gcm::aead::{Aead, KeyInit};
    use aes_gcm::{Aes256Gcm, Nonce};
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;

    let decode = |s: &str| -> Result<Vec<u8>, AppError> {
        URL_SAFE_NO_PAD
            .decode(s.trim_end_matches('='))
            .map_err(|e| AppError::Other(format!("MangaHub base64 error: {e}")))
    };

    let parts: Vec<&str> = pages.split(':').collect();
    if parts.len() < 6 {
        return Err(AppError::Other("MangaHub invalid enc:v1 payload".into()));
    }
    let key_id = parts[2];
    let key_b64 = crypto_val
        .get("keys")
        .and_then(|k| k.get(key_id))
        .and_then(|v| v.as_str())
        .or_else(|| {
            let matches_id = crypto_val
                .get("keyId")
                .and_then(|v| v.as_str())
                .map_or(true, |id| id == key_id);
            if matches_id {
                crypto_val.get("key").and_then(|v| v.as_str())
            } else {
                None
            }
        })
        .ok_or_else(|| AppError::Other(format!("MangaHub crypto key not found: {key_id}")))?;

    let key_bytes = decode(key_b64)?;
    let iv_bytes = decode(parts[3])?;
    let auth_tag = decode(parts[4])?;
    let mut ciphertext = decode(parts[5])?;
    ciphertext.extend_from_slice(&auth_tag);

    let cipher = Aes256Gcm::new_from_slice(&key_bytes)
        .map_err(|e| AppError::Other(format!("MangaHub AES key error: {e}")))?;
    let plain = cipher
        .decrypt(Nonce::from_slice(&iv_bytes), ciphertext.as_ref())
        .map_err(|e| AppError::Other(format!("MangaHub AES decrypt error: {e}")))?;
    String::from_utf8(plain).map_err(|e| AppError::Other(format!("MangaHub UTF-8 error: {e}")))
}

const VINETHEME_FRAG_PREFIX: &str = "amodl-frag=";
const VINETHEME_MAX_PIXELS: u64 = 64 * 1024 * 1024;

#[derive(Debug, serde::Deserialize)]
struct VineThemeFragmentRect {
    idx: usize,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

#[derive(Debug, serde::Deserialize)]
struct VineThemeFragmentMapPayload {
    w: u32,
    h: u32,
    fragments: Vec<VineThemeFragmentRect>,
}

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];

    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() + 8) % 64 != 0 {
        padded.push(0);
    }
    padded.extend_from_slice(&((data.len() as u64).wrapping_mul(8)).to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, slot) in w[..16].iter_mut().enumerate() {
            let b = i * 4;
            *slot = u32::from_be_bytes([chunk[b], chunk[b + 1], chunk[b + 2], chunk[b + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (s, v) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *s = s.wrapping_add(v);
        }
    }

    let mut out = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn sha512_bytes(data: &[u8]) -> [u8; 64] {
    const K: [u64; 80] = [
        0x428a2f98d728ae22, 0x7137449123ef65cd, 0xb5c0fbcfec4d3b2f, 0xe9b5dba58189dbbc,
        0x3956c25bf348b538, 0x59f111f1b605d019, 0x923f82a4af194f9b, 0xab1c5ed5da6d8118,
        0xd807aa98a3030242, 0x12835b0145706fbe, 0x243185be4ee4b28c, 0x550c7dc3d5ffb4e2,
        0x72be5d74f27b896f, 0x80deb1fe3b1696b1, 0x9bdc06a725c71235, 0xc19bf174cf692694,
        0xe49b69c19ef14ad2, 0xefbe4786384f25e3, 0x0fc19dc68b8cd5b5, 0x240ca1cc77ac9c65,
        0x2de92c6f592b0275, 0x4a7484aa6ea6e483, 0x5cb0a9dcbd41fbd4, 0x76f988da831153b5,
        0x983e5152ee66dfab, 0xa831c66d2db43210, 0xb00327c898fb213f, 0xbf597fc7beef0ee4,
        0xc6e00bf33da88fc2, 0xd5a79147930aa725, 0x06ca6351e003826f, 0x142929670a0e6e70,
        0x27b70a8546d22ffc, 0x2e1b21385c26c926, 0x4d2c6dfc5ac42aed, 0x53380d139d95b3df,
        0x650a73548baf63de, 0x766a0abb3c77b2a8, 0x81c2c92e47edaee6, 0x92722c851482353b,
        0xa2bfe8a14cf10364, 0xa81a664bbc423001, 0xc24b8b70d0f89791, 0xc76c51a30654be30,
        0xd192e819d6ef5218, 0xd69906245565a910, 0xf40e35855771202a, 0x106aa07032bbd1b8,
        0x19a4c116b8d2d0c8, 0x1e376c085141ab53, 0x2748774cdf8eeb99, 0x34b0bcb5e19b48a8,
        0x391c0cb3c5c95a63, 0x4ed8aa4ae3418acb, 0x5b9cca4f7763e373, 0x682e6ff3d6b2b8a3,
        0x748f82ee5defb2fc, 0x78a5636f43172f60, 0x84c87814a1f0ab72, 0x8cc702081a6439ec,
        0x90befffa23631e28, 0xa4506cebde82bde9, 0xbef9a3f7b2c67915, 0xc67178f2e372532b,
        0xca273eceea26619c, 0xd186b8c721c0c207, 0xeada7dd6cde0eb1e, 0xf57d4f7fee6ed178,
        0x06f067aa72176fba, 0x0a637dc5a2c898a6, 0x113f9804bef90dae, 0x1b710b35131c471b,
        0x28db77f523047d84, 0x32caab7b40c72493, 0x3c9ebe0a15c9bebc, 0x431d67c49c100d4c,
        0x4cc5d4becb3e42b6, 0x597f299cfc657e2a, 0x5fcb6fab3ad6faec, 0x6c44198c4a475817,
    ];
    let mut state: [u64; 8] = [
        0x6a09e667f3bcc908, 0xbb67ae8584caa73b, 0x3c6ef372fe94f82b, 0xa54ff53a5f1d36f1,
        0x510e527fade682d1, 0x9b05688c2b3e6c1f, 0x1f83d9abfb41bd6b, 0x5be0cd19137e2179,
    ];

    let mut padded = Vec::with_capacity(data.len() + 144);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() + 16) % 128 != 0 {
        padded.push(0);
    }
    padded.extend_from_slice(&((data.len() as u128).wrapping_mul(8)).to_be_bytes());

    for chunk in padded.chunks_exact(128) {
        let mut w = [0u64; 80];
        for (i, slot) in w[..16].iter_mut().enumerate() {
            let b = i * 8;
            *slot = u64::from_be_bytes([
                chunk[b], chunk[b + 1], chunk[b + 2], chunk[b + 3],
                chunk[b + 4], chunk[b + 5], chunk[b + 6], chunk[b + 7],
            ]);
        }
        for i in 16..80 {
            let s0 = w[i - 15].rotate_right(1) ^ w[i - 15].rotate_right(8) ^ (w[i - 15] >> 7);
            let s1 = w[i - 2].rotate_right(19) ^ w[i - 2].rotate_right(61) ^ (w[i - 2] >> 6);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..80 {
            let s1 = e.rotate_right(14) ^ e.rotate_right(18) ^ e.rotate_right(41);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(28) ^ a.rotate_right(34) ^ a.rotate_right(39);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (s, v) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *s = s.wrapping_add(v);
        }
    }

    let mut out = [0u8; 64];
    for (i, word) in state.iter().enumerate() {
        out[i * 8..i * 8 + 8].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn descramble_grid_image(raw: &[u8], grid_size: u32, perm: &[usize]) -> Option<Vec<u8>> {
    use image::codecs::jpeg::JpegEncoder;
    use image::{GenericImage, GenericImageView, Limits};

    let mut limits = Limits::default();
    limits.max_alloc = Some(512 * 1024 * 1024);
    let mut reader = image::ImageReader::new(Cursor::new(raw))
        .with_guessed_format()
        .ok()?;
    reader.limits(limits);
    let img = reader.decode().ok()?;
    let (w, h) = (img.width(), img.height());
    if (w as u64).saturating_mul(h as u64) > VINETHEME_MAX_PIXELS * 8 {
        return None;
    }
    let expected = (grid_size as usize).checked_mul(grid_size as usize)?;
    if grid_size == 0 || perm.len() != expected || w < grid_size * 8 || h < grid_size * 8 {
        return Some(raw.to_vec());
    }

    let tile_w = ((w >> 3) / grid_size) << 3;
    let tile_h = ((h >> 3) / grid_size) << 3;
    let src = img.into_rgb8();
    // Preserve unscrambled right/bottom remainder pixels outside the grid.
    let mut dst = src.clone();

    for (dst_idx, &src_idx) in perm.iter().enumerate() {
        if src_idx >= expected {
            return None;
        }
        let sx = (src_idx as u32 % grid_size) * tile_w;
        let sy = (src_idx as u32 / grid_size) * tile_h;
        let dx = (dst_idx as u32 % grid_size) * tile_w;
        let dy = (dst_idx as u32 / grid_size) * tile_h;
        let tile = src.view(sx, sy, tile_w, tile_h).to_image();
        dst.copy_from(&tile, dx, dy).ok()?;
    }

    let mut out = Vec::new();
    let encoder = JpegEncoder::new_with_quality(&mut out, 95);
    dst.write_with_encoder(encoder).ok()?;
    Some(out)
}

fn is_magapoke_host(host: &str) -> bool {
    host_matches(host, "pocket.shonenmagazine.com")
}

fn parse_magapoke_episode_id(chapter_url: &str) -> Option<u64> {
    let u = Url::parse(chapter_url.trim()).ok()?;
    let host = u.host_str()?.to_lowercase();
    if !is_magapoke_host(&host) {
        return None;
    }
    let segs: Vec<&str> = u.path_segments()?.filter(|s| !s.is_empty()).collect();
    match segs.as_slice() {
        ["title", title_id, "episode", ep_id]
            if title_id.chars().all(|c| c.is_ascii_digit()) =>
        {
            ep_id.parse::<u64>().ok()
        }
        ["episode", ep_id] => ep_id.parse::<u64>().ok(),
        _ => None,
    }
}

fn magapoke_hash_pair(key: &str, val: &str) -> String {
    format!(
        "{}_{}",
        hex_lower(&sha256_bytes(key.as_bytes())),
        hex_lower(&sha512_bytes(val.as_bytes()))
    )
}

fn magapoke_request_hash(params: &[(&str, &str)]) -> String {
    let mut sorted: Vec<(&str, &str)> = params.to_vec();
    sorted.sort_by_key(|&(k, _)| k);
    let joined = sorted
        .into_iter()
        .map(|(k, v)| magapoke_hash_pair(k, v))
        .collect::<Vec<_>>()
        .join(",");
    let r = hex_lower(&sha256_bytes(joined.as_bytes()));
    let empty_pair = magapoke_hash_pair("", "");
    hex_lower(&sha512_bytes(format!("{r}{empty_pair}").as_bytes()))
}

fn decode_magapoke_seed(title_id: u64, scramble_seed: &str) -> Option<u32> {
    if scramble_seed.is_empty() {
        return None;
    }
    let alphabet = if title_id % 2 == 0 {
        b"svdk0m7acl"
    } else {
        b"q6jtf2xnog"
    };
    let mut num: u32 = 0;
    for &b in scramble_seed.as_bytes() {
        let digit = alphabet.iter().position(|&a| a == b)? as u32;
        num = num.checked_mul(10)?.checked_add(digit)?;
    }
    Some(num)
}

fn magapoke_tile_perm(
    title_id: u64,
    episode_id: u64,
    scramble_seed: &str,
    grid_size: u32,
) -> Option<Vec<usize>> {
    if grid_size == 0 {
        return None;
    }
    let decoded = decode_magapoke_seed(title_id, scramble_seed)?;
    let mut x = decoded ^ (title_id as u32).wrapping_add(episode_id as u32);
    if x == 0 {
        return None;
    }
    let n = (grid_size as usize).checked_mul(grid_size as usize)?;
    let mut pairs = Vec::with_capacity(n);
    for i in 0..n {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        pairs.push((x, i));
    }
    pairs.sort_by_key(|&(v, _)| v);
    Some(pairs.into_iter().map(|(_, i)| i).collect())
}

fn parse_magapoke_viewer_response(
    status: u16,
    payload: &Value,
    fallback_episode_id: u64,
) -> Result<Vec<PageItem>, AppError> {
    let response_code = payload
        .get("response_code")
        .and_then(|v| v.as_i64())
        .unwrap_or(-1);
    let status_str = payload
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let error_message = payload
        .get("error_message")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let err_lower = error_message.to_lowercase();

    if response_code == 3105
        || err_lower.contains("unpurchased")
        || err_lower.contains("purchase")
        || err_lower.contains("ticket")
    {
        return Err(AppError::ChapterLocked(
            "این چپتر در Magazine Pocket پولی/قفل است و نیاز به خرید دارد.".to_string(),
        ));
    }
    if response_code == 3100 || status == 404 {
        return Err(AppError::Other(
            "این چپتر در Magazine Pocket یافت نشد.".to_string(),
        ));
    }
    if !(200..300).contains(&status) || status_str != "success" {
        return Err(AppError::Other(format!(
            "خطای API سایت Magazine Pocket (HTTP {status}, code {response_code}): {error_message}"
        )));
    }

    let page_urls: Vec<String> = payload
        .get("page_list")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(str::trim)
                .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let title_id = payload.get("title_id").and_then(|v| v.as_u64()).unwrap_or(0);
    let episode_id = payload
        .get("episode_id")
        .and_then(|v| v.as_u64())
        .unwrap_or(fallback_episode_id);
    let scramble_seed = payload
        .get("scramble_seed")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let perm = scramble_seed.and_then(|seed| magapoke_tile_perm(title_id, episode_id, seed, 4));
    Ok(page_urls
        .into_iter()
        .map(|url| match &perm {
            Some(p) => PageItem::ScrambledGrid {
                url,
                grid_size: 4,
                perm: p.clone(),
            },
            None => PageItem::Single(url),
        })
        .collect())
}

async fn extract_magapoke_pages(
    client: &Client,
    chapter_url: &str,
) -> Result<Vec<PageItem>, AppError> {
    let episode_id = parse_magapoke_episode_id(chapter_url).ok_or_else(|| {
        AppError::Other("لینک چپتر Magazine Pocket معتبر نیست.".to_string())
    })?;
    let ep_str = episode_id.to_string();
    let hash = magapoke_request_hash(&[("episode_id", &ep_str)]);
    let api_url = format!("https://api.pocket.shonenmagazine.com/web/episode/viewer?episode_id={episode_id}");

    let res = client
        .get(&api_url)
        .header("User-Agent", USER_AGENT)
        .header("Origin", "https://pocket.shonenmagazine.com")
        .header("Referer", "https://pocket.shonenmagazine.com/")
        .header("x-manga-hash", hash)
        .header("x-manga-is-crawler", "false")
        .header("x-manga-platform", "3")
        .header("x-manga-client-id", "0")
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| AppError::Other(format!("خطا در اتصال به API سایت Magazine Pocket: {e}")))?;

    let status = res.status().as_u16();
    let body = res
        .bytes()
        .await
        .map_err(|e| AppError::Other(format!("خطا در خواندن پاسخ API سایت Magazine Pocket: {e}")))?;

    let payload: Value = serde_json::from_slice(&body).map_err(|e| {
        AppError::Other(format!(
            "پاسخ API سایت Magazine Pocket (HTTP {status}) JSON معتبر نیست: {e}"
        ))
    })?;

    parse_magapoke_viewer_response(status, &payload, episode_id)
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        k_block[..32].copy_from_slice(&sha256_bytes(key));
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut inner = Vec::with_capacity(BLOCK + data.len());
    let mut outer = Vec::with_capacity(BLOCK + 32);
    for kb in &k_block {
        inner.push(kb ^ 0x36);
        outer.push(kb ^ 0x5c);
    }
    inner.extend_from_slice(data);
    let inner_hash = sha256_bytes(&inner);
    outer.extend_from_slice(&inner_hash);
    sha256_bytes(&outer)
}

fn decode_b64_any(raw: &str) -> Result<Vec<u8>, String> {
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
    use base64::Engine as _;

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty base64".into());
    }
    STANDARD
        .decode(trimmed)
        .or_else(|_| STANDARD_NO_PAD.decode(trimmed))
        .or_else(|_| URL_SAFE_NO_PAD.decode(trimmed))
        .or_else(|_| URL_SAFE.decode(trimmed))
        .map_err(|e| format!("base64 decode error: {e}"))
}

fn vinetheme_decrypt_fragment_map(
    master_key: &[u8],
    page_id: &str,
    iv_b64: &str,
    map_b64: &str,
) -> Result<String, String> {
    use aes_gcm::aead::{Aead, KeyInit};
    use aes_gcm::{Aes256Gcm, Nonce};

    if master_key.is_empty() || page_id.is_empty() {
        return Err("missing master key or page id".into());
    }
    let iv = decode_b64_any(iv_b64)?;
    let ct = decode_b64_any(map_b64)?;
    if iv.len() != 12 {
        return Err(format!("invalid fragmentMapIv length {}", iv.len()));
    }
    let page_key = hmac_sha256(master_key, page_id.as_bytes());
    let cipher = Aes256Gcm::new_from_slice(&page_key)
        .map_err(|e| format!("AES-GCM key error: {e}"))?;
    let pt = cipher
        .decrypt(Nonce::from_slice(&iv), ct.as_ref())
        .map_err(|e| format!("fragmentMap decrypt error: {e}"))?;
    String::from_utf8(pt).map_err(|e| format!("fragmentMap UTF-8 error: {e}"))
}

fn decode_fragment_url(raw_url: &str) -> Option<FragmentLayout> {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;

    let parsed = Url::parse(raw_url).ok()?;
    let frag = parsed.fragment()?;
    let encoded = frag.strip_prefix(VINETHEME_FRAG_PREFIX)?;
    let bytes = URL_SAFE_NO_PAD.decode(encoded).ok()?;
    let layout: FragmentLayout = serde_json::from_slice(&bytes).ok()?;
    if layout.w == 0 || layout.h == 0 || layout.parts.is_empty() {
        return None;
    }
    Some(layout)
}

fn assemble_fragments(layout: &FragmentLayout, parts: &[Vec<u8>]) -> Option<Vec<u8>> {
    use image::imageops::{self, FilterType};
    use image::{DynamicImage, ImageFormat, Limits, RgbaImage};

    if layout.parts.is_empty() || layout.parts.len() != parts.len() || layout.w == 0 || layout.h == 0 {
        return None;
    }
    if (layout.w as u64).saturating_mul(layout.h as u64) > VINETHEME_MAX_PIXELS * 8 {
        return None;
    }

    let mut canvas = RgbaImage::new(layout.w, layout.h);
    for (spec, raw) in layout.parts.iter().zip(parts) {
        let mut limits = Limits::default();
        limits.max_alloc = Some(512 * 1024 * 1024);
        let mut reader = image::ImageReader::new(Cursor::new(raw))
            .with_guessed_format()
            .ok()?;
        reader.limits(limits);
        let img = reader.decode().ok()?;
        if (img.width() as u64).saturating_mul(img.height() as u64) > VINETHEME_MAX_PIXELS {
            return None;
        }
        let decoded = img.into_rgba8();
        let target_w = spec.w.saturating_add(1).min(layout.w.saturating_add(1)).max(1);
        let target_h = spec.h.saturating_add(1).min(layout.h.saturating_add(1)).max(1);
        if (target_w as u64).saturating_mul(target_h as u64) > VINETHEME_MAX_PIXELS {
            return None;
        }
        if decoded.dimensions() == (target_w, target_h) {
            imageops::overlay(&mut canvas, &decoded, i64::from(spec.x), i64::from(spec.y));
        } else {
            let resized = imageops::resize(&decoded, target_w, target_h, FilterType::Triangle);
            imageops::overlay(&mut canvas, &resized, i64::from(spec.x), i64::from(spec.y));
        }
    }

    let mut out = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(canvas)
        .write_to(&mut out, ImageFormat::Png)
        .ok()?;
    Some(out.into_inner())
}

fn rsc_unescape_runner(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('/') => out.push('/'),
                Some('b') => out.push('\u{0008}'),
                Some('f') => out.push('\u{000C}'),
                Some('u') => {
                    let hex: String = chars.by_ref().take(4).collect();
                    if hex.len() != 4 {
                        continue;
                    }
                    if let Ok(n) = u32::from_str_radix(&hex, 16) {
                        if (0xD800..=0xDBFF).contains(&n) {
                            let mut clone = chars.clone();
                            if clone.next() == Some('\\') && clone.next() == Some('u') {
                                let low_hex: String = clone.by_ref().take(4).collect();
                                if low_hex.len() == 4 {
                                    if let Ok(low) = u32::from_str_radix(&low_hex, 16) {
                                        if (0xDC00..=0xDFFF).contains(&low) {
                                            chars.next();
                                            chars.next();
                                            for _ in 0..4 {
                                                chars.next();
                                            }
                                            let combined =
                                                0x10000 + ((n - 0xD800) << 10) + (low - 0xDC00);
                                            if let Some(ch) = char::from_u32(combined) {
                                                out.push(ch);
                                            }
                                            continue;
                                        }
                                    }
                                }
                            }
                        } else if let Some(ch) = char::from_u32(n) {
                            out.push(ch);
                        }
                    }
                }
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => break,
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn extract_balanced_json_at_runner(
    body: &str,
    from: usize,
    open_b: u8,
    close_b: u8,
    escaped_rsc: bool,
) -> Option<Value> {
    let bytes = body.as_bytes();
    if bytes.get(from).copied() != Some(open_b) {
        return None;
    }
    let mut depth = 0i32;
    let mut in_str = false;
    let mut i = from;
    let mut end = None;

    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if b == b'\\' {
                if escaped_rsc {
                    let mut k = 0usize;
                    while i + k < bytes.len() && bytes[i + k] == b'\\' {
                        k += 1;
                    }
                    if i + k < bytes.len() && bytes[i + k] == b'"' {
                        if (k - 1).is_multiple_of(4) {
                            in_str = false;
                        }
                        i += k + 1;
                        continue;
                    }
                    i += k;
                    continue;
                } else {
                    i += 2;
                    continue;
                }
            } else if !escaped_rsc && b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }

        if escaped_rsc && b == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'"' {
            in_str = true;
            i += 2;
            continue;
        }
        if !escaped_rsc && b == b'"' {
            in_str = true;
            i += 1;
            continue;
        }

        if b == open_b {
            depth += 1;
        } else if b == close_b {
            depth -= 1;
            if depth == 0 {
                end = Some(i);
                break;
            }
        }
        i += 1;
    }

    let end_idx = end?;
    if depth != 0 {
        return None;
    }
    let raw = &body[from..=end_idx];
    if escaped_rsc {
        serde_json::from_str(&rsc_unescape_runner(raw)).ok()
    } else {
        serde_json::from_str(raw).ok()
    }
}

fn extract_vinetheme_chapter_rsc(body: &str) -> Option<(Option<String>, Vec<Value>)> {
    for (needle, escaped) in [(r#"\"chapter\":{"#, true), (r#""chapter":{"#, false)] {
        let mut start = 0usize;
        while let Some(rel) = body[start..].find(needle) {
            let from = start + rel + needle.len() - 1;
            if let Some(obj) = extract_balanced_json_at_runner(body, from, b'{', b'}', escaped) {
                if let Some(pages) = obj.get("pages").and_then(|v| v.as_array()) {
                    if !pages.is_empty() {
                        let chapter_id = obj
                            .get("id")
                            .and_then(|v| v.as_str())
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty());
                        return Some((chapter_id, pages.clone()));
                    }
                }
            }
            start += rel + needle.len();
        }
    }
    None
}

fn build_vinetheme_page_items(
    items: &[Value],
    chapter_url: &str,
    master_key: Option<&[u8]>,
) -> Result<Vec<PageItem>, AppError> {
    let mut out = Vec::with_capacity(items.len());
    for p in items {
        if let Some(frag_map_b64) = p
            .get("fragmentMap")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let key = master_key.ok_or_else(|| {
                AppError::Other("VineTheme fragment master key missing".to_string())
            })?;
            let page_id = p
                .get("id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::Other("VineTheme fragmented page missing id".into()))?;
            let iv_b64 = p
                .get("fragmentMapIv")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    AppError::Other("VineTheme fragmented page missing fragmentMapIv".into())
                })?;

            let decrypted = vinetheme_decrypt_fragment_map(key, page_id, iv_b64, frag_map_b64)
                .map_err(AppError::Other)?;
            let map: VineThemeFragmentMapPayload = serde_json::from_str(&decrypted)
                .map_err(|e| AppError::Other(format!("fragmentMap JSON invalid: {e}")))?;
            if map.w == 0 || map.h == 0 || map.fragments.is_empty() {
                return Err(AppError::Other("fragmentMap geometry invalid".into()));
            }

            let mut url_by_idx = HashMap::new();
            if let Some(frags) = p.get("fragments").and_then(|v| v.as_array()) {
                for f in frags {
                    if let (Some(idx), Some(raw_url)) = (
                        f.get("fragmentIndex").and_then(|v| v.as_u64()),
                        f.get("imageUrl").and_then(|v| v.as_str()),
                    ) {
                        let resolved = resolve_url(chapter_url, raw_url.trim());
                        if resolved.starts_with("http://") || resolved.starts_with("https://") {
                            url_by_idx.insert(idx as usize, resolved);
                        }
                    }
                }
            }

            let mut parts = Vec::with_capacity(map.fragments.len());
            for rect in map.fragments {
                let part_url = url_by_idx.get(&rect.idx).cloned().ok_or_else(|| {
                    AppError::Other(format!("fragment index {} missing imageUrl", rect.idx))
                })?;
                parts.push(FragmentPart {
                    url: part_url,
                    x: rect.x,
                    y: rect.y,
                    w: rect.w,
                    h: rect.h,
                });
            }
            out.push(PageItem::Fragments(FragmentLayout {
                w: map.w,
                h: map.h,
                parts,
            }));
            continue;
        }

        if let Some(raw_url) = p
            .get("imageUrl")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let resolved = resolve_url(chapter_url, raw_url);
            if resolved.starts_with("http://") || resolved.starts_with("https://") {
                out.push(PageItem::Single(resolved));
            }
        }
    }
    Ok(out)
}

async fn fetch_vinetheme_master_key(
    client: &Client,
    chapter_url: &str,
    chapter_id: &str,
) -> Result<Vec<u8>, AppError> {
    let parsed = Url::parse(chapter_url)
        .map_err(|e| AppError::Other(format!("Invalid VineTheme chapter URL: {e}")))?;
    let origin = parsed.origin().ascii_serialization();
    let key_url = format!("{origin}/api/fragments/{chapter_id}/key");

    let mut blocked_by_cf = false;
    if let Ok(res) = client
        .get(&key_url)
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/json")
        .header("Referer", chapter_url)
        .timeout(Duration::from_secs(15))
        .send()
        .await
    {
        let status = res.status().as_u16();
        let text = res.text().await.unwrap_or_default();
        if status == 200 {
            if let Ok(val) = serde_json::from_str::<Value>(&text) {
                if let Some(k) = val.get("key").and_then(|v| v.as_str()) {
                    return decode_b64_any(k).map_err(AppError::Other);
                }
            }
        } else if (status == 403 || status == 503) && is_cloudflare_challenge(&text) {
            blocked_by_cf = true;
        }
    }

    if let Some(raw) = get_json_via_cffi(&key_url, &origin, chapter_url).await {
        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
            if let Some(k) = val.get("key").and_then(|v| v.as_str()) {
                return decode_b64_any(k).map_err(AppError::Other);
            }
        }
        if is_cloudflare_challenge(&raw) {
            blocked_by_cf = true;
        }
    }

    if blocked_by_cf {
        return Err(AppError::CloudflareBlocked(
            "آی‌پی سرور توسط فایروال ضدربات هنگام دریافت کلید تصاویر مسدود شده است.".to_string(),
        ));
    }
    Err(AppError::Other("دریافت کلید fragmentMap از سرور ناموفق بود.".to_string()))
}

async fn extract_vinetheme_pages(
    client: &Client,
    chapter_url: &str,
    html_text: &str,
) -> Result<Option<Vec<PageItem>>, AppError> {
    let Some((chapter_id_opt, items)) = extract_vinetheme_chapter_rsc(html_text) else {
        return Ok(None);
    };

    let has_fragments = items.iter().any(|p| {
        p.get("fragmentMap")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty())
    });

    if !has_fragments {
        let host = Url::parse(chapter_url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_lowercase()))
            .unwrap_or_default();
        let is_vinetheme_host = ["noveldex.", "valirscans.", "kaynscans.", "elftoon.", "vinetheme"]
            .iter()
            .any(|p| host.contains(p));
        if !is_vinetheme_host {
            return Ok(None);
        }
        let pages = build_vinetheme_page_items(&items, chapter_url, None)?;
        return Ok((!pages.is_empty()).then_some(pages));
    }

    let chapter_id = chapter_id_opt
        .ok_or_else(|| AppError::Other("chapter id missing for fragmented VineTheme page".into()))?;
    let master_key = fetch_vinetheme_master_key(client, chapter_url, &chapter_id).await?;
    let pages = build_vinetheme_page_items(&items, chapter_url, Some(&master_key))?;
    if pages.is_empty() {
        return Err(AppError::Other("No fragmented pages extracted".into()));
    }
    Ok(Some(pages))
}

async fn fetch_bytes_via_cffi(url: &str, referer: &str) -> Option<Vec<u8>> {
    let py_code = r#"
import sys, site, importlib
try:
    import curl_cffi
except ImportError:
    import subprocess
    subprocess.run([sys.executable, "-m", "pip", "install", "--quiet", "--no-cache-dir", "--break-system-packages", "curl_cffi"], check=True)
    u = site.getusersitepackages()
    if u not in sys.path:
        sys.path.insert(0, u)
    importlib.invalidate_caches()
from curl_cffi import requests
target_url, referer = sys.argv[1], sys.argv[2]
try:
    headers = {"Accept": "image/avif,image/webp,image/*,*/*;q=0.8"}
    if referer:
        headers["Referer"] = referer
    r = requests.get(target_url, headers=headers, impersonate="chrome124", timeout=20)
    if r.status_code == 200 and len(r.content) >= 32:
        sys.stdout.buffer.write(r.content)
except Exception as e:
    sys.stderr.write(f"[AmoDL] bytes cffi error: {e}\n")
"#;
    let clean_referer = referer.split('#').next().unwrap_or(referer);
    let out = Command::new("python3")
        .args(["-c", py_code, url, clean_referer])
        .output()
        .await
        .ok()?;
    if out.status.success() && out.stdout.len() >= 32 {
        Some(out.stdout)
    } else {
        None
    }
}

async fn post_mangahub_graphql(
    client: &Client,
    query: &str,
    api_key: &str,
) -> Result<serde_json::Value, AppError> {
    let body = serde_json::json!({ "query": query });
    let ua = "AmoDL-Runner/1.0";
    let resp = client
        .post("https://mangahub.io/graphql")
        .header("User-Agent", ua)
        .header("Accept", "application/json")
        .header("Accept-Language", "en-US,en;q=0.5")
        .header("DNT", "1")
        .header("Origin", "https://mangahub.io")
        .header("Referer", "https://mangahub.io/")
        .header("x-mhub-access", api_key)
        .header("Cookie", format!("mhub_access={api_key}"))
        .json(&body)
        .send()
        .await
        .map_err(|e| AppError::Other(format!("MangaHub GraphQL request failed: {e}")))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| AppError::Other(format!("MangaHub GraphQL body error: {e}")))?;
    serde_json::from_str(&text).map_err(|e| {
        let snippet: String = text.chars().take(160).collect();
        AppError::Other(format!(
            "MangaHub non-JSON GraphQL response ({status}): {e} | body={snippet}"
        ))
    })
}

async fn extract_mangahub_pages(client: &Client, chapter_url: &str) -> Result<Vec<PageItem>, AppError> {
    let (slug, num_str) = extract_mangahub_chapter_ref(chapter_url)
        .ok_or_else(|| AppError::Other(format!("Invalid MangaHub chapter URL: {chapter_url}")))?;
    let safe_slug = slug.replace('\\', "\\\\").replace('"', "\\\"");
    let query = format!(
        "{{ chapter(x: m01, slug: \"{safe_slug}\", number: {num_str}) {{ pages mangaID number }} }}"
    );

    let mut key = mangahub_random_key();
    let mut parsed = post_mangahub_graphql(client, &query, &key).await?;
    let err_msg = parsed
        .pointer("/errors/0/message")
        .and_then(|v| v.as_str())
        .or_else(|| parsed.get("message").and_then(|v| v.as_str()))
        .unwrap_or("")
        .to_lowercase();
    if err_msg.contains("rate limit")
        || err_msg.contains("api key")
        || err_msg.contains("encryption")
        || err_msg.contains("permission")
    {
        if let Ok(r) = client
            .get(format!("{chapter_url}?reloadKey=1"))
            .header("User-Agent", USER_AGENT)
            .header("Referer", format!("https://mangahub.io/manga/{slug}"))
            .send()
            .await
        {
            for hv in r.headers().get_all("set-cookie") {
                if let Ok(s) = hv.to_str() {
                    if let Some(rest) = s.split("mhub_access=").nth(1) {
                        if let Some(tok) = rest.split(';').next() {
                            if !tok.is_empty() {
                                key = tok.to_string();
                                break;
                            }
                        }
                    }
                }
            }
        }
        parsed = post_mangahub_graphql(client, &query, &key).await?;
    }

    let pages_raw = parsed
        .pointer("/data/chapter/pages")
        .and_then(|v| v.as_str())
        .ok_or_else(|| AppError::Other(format!("MangaHub missing chapter pages: {parsed}")))?;

    let pages_json = if pages_raw.starts_with("enc:v1") {
        let crypto_val: serde_json::Value = client
            .get("https://mangahub.io/api/chapter-crypto")
            .header("User-Agent", USER_AGENT)
            .header("Accept", "application/json")
            .header("Referer", "https://mangahub.io/")
            .send()
            .await
            .map_err(|e| AppError::Other(format!("MangaHub chapter-crypto failed: {e}")))?
            .json()
            .await
            .map_err(|e| AppError::Other(format!("MangaHub chapter-crypto JSON failed: {e}")))?;
        decrypt_mangahub_pages_json(pages_raw, &crypto_val)?
    } else {
        pages_raw.to_string()
    };

    parse_mangahub_pages_json(&pages_json)
}

fn extract_mangahub_slug(url: &str) -> Option<String> {
    let u = Url::parse(url.trim()).ok()?;
    let mut segs = u.path_segments()?;
    match (segs.next(), segs.next()) {
        (Some("manga") | Some("chapter"), Some(slug)) if !slug.is_empty() => Some(slug.to_string()),
        _ => None,
    }
}

async fn resolve_mangahub_series(
    client: &Client,
    manga_url: &str,
) -> Result<serde_json::Value, AppError> {
    let slug = extract_mangahub_slug(manga_url)
        .ok_or_else(|| AppError::Other(format!("Invalid MangaHub URL: {manga_url}")))?;
    let safe_slug = slug.replace('\\', "\\\\").replace('"', "\\\"");
    let query = format!(
        "{{ manga(x: m01, slug: \"{safe_slug}\") {{ title slug image chapters {{ number title date }} }} }}"
    );

    let mut key = mangahub_random_key();
    let mut parsed = post_mangahub_graphql(client, &query, &key).await?;
    let err_msg = parsed
        .pointer("/errors/0/message")
        .and_then(|v| v.as_str())
        .or_else(|| parsed.get("message").and_then(|v| v.as_str()))
        .unwrap_or("")
        .to_lowercase();
    if err_msg.contains("rate limit")
        || err_msg.contains("api key")
        || err_msg.contains("encryption")
        || err_msg.contains("permission")
    {
        if let Ok(r) = client
            .get(format!("https://mangahub.io/chapter/{slug}/chapter-1?reloadKey=1"))
            .header("User-Agent", USER_AGENT)
            .header("Referer", format!("https://mangahub.io/manga/{slug}"))
            .send()
            .await
        {
            for hv in r.headers().get_all("set-cookie") {
                if let Ok(s) = hv.to_str() {
                    if let Some(rest) = s.split("mhub_access=").nth(1) {
                        if let Some(tok) = rest.split(';').next() {
                            if !tok.is_empty() {
                                key = tok.to_string();
                                break;
                            }
                        }
                    }
                }
            }
        }
        parsed = post_mangahub_graphql(client, &query, &key).await?;
    }

    let manga = parsed
        .pointer("/data/manga")
        .filter(|v| v.is_object())
        .ok_or_else(|| AppError::Other(format!("MangaHub series not found: {parsed}")))?;

    let actual_slug = manga
        .get("slug")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(&slug);
    let title = manga
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or(actual_slug)
        .trim()
        .to_string();
    let cover_url = manga
        .get("image")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|img| {
            if img.starts_with("http://") || img.starts_with("https://") {
                img.to_string()
            } else {
                format!("https://thumb.mghcdn.com/{}", img.trim_start_matches('/'))
            }
        });

    let mut chapters: Vec<(f64, String, String)> = manga
        .get("chapters")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let num = c.get("number")?.as_f64()?;
            let num_str = if (num - num.trunc()).abs() < f64::EPSILON {
                format!("{}", num as i64)
            } else {
                num.to_string()
            };
            let raw_title = c
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let label = if raw_title.contains(&num_str) {
                raw_title
            } else if !raw_title.is_empty() {
                format!("Chapter {num_str} - {raw_title}")
            } else {
                format!("Chapter {num_str}")
            };
            let url = format!("https://mangahub.io/chapter/{actual_slug}/chapter-{num_str}");
            Some((num, label, url))
        })
        .collect();
    chapters.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));

    let latest = chapters
        .last()
        .ok_or_else(|| AppError::Other("MangaHub series has 0 chapters".into()))?;
    let free_chapters: Vec<serde_json::Value> = chapters
        .iter()
        .map(|(num, label, url)| serde_json::json!({ "num": num, "label": label, "url": url }))
        .collect();

    Ok(serde_json::json!({
        "sourceId": "mangahub.io",
        "mangaId": actual_slug,
        "title": title,
        "url": format!("https://mangahub.io/manga/{actual_slug}"),
        "latestNum": latest.0,
        "latestLabel": latest.1,
        "latestUrl": latest.2,
        "isLocked": false,
        "coverUrl": cover_url,
        "freeChapters": free_chapters,
    }))
}

async fn resolve_pages_via_worker(
    client: &Client,
    callback_url: &str,
    bot_token: &str,
    chapter_url: &str,
) -> Option<Vec<PageItem>> {
    let parsed_cb = Url::parse(callback_url).ok()?;
    let origin = parsed_cb.origin().ascii_serialization();
    let endpoint = format!("{origin}/api/runner/resolve-pages");
    let res = client
        .post(&endpoint)
        .header("Authorization", format!("Bearer {bot_token}"))
        .json(&serde_json::json!({
            "url": chapter_url,
            "supports_fragments": true
        }))
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let body: Value = res.json().await.ok()?;
    let pages: Vec<PageItem> = body
        .get("pages")?
        .as_array()?
        .iter()
        .filter_map(|v| {
            let s = v.as_str()?;
            if let Some(layout) = decode_fragment_url(s) {
                Some(PageItem::Fragments(layout))
            } else {
                Some(PageItem::Single(s.to_string()))
            }
        })
        .collect();
    if pages.is_empty() {
        None
    } else {
        Some(pages)
    }
}

async fn extract_magus_pages(client: &Client, chapter_url: &str) -> Result<Vec<PageItem>, AppError> {
    let mut target = chapter_url.to_string();
    let html = fetch_html_resilient(client, &mut target, "https://magustoon.org/").await?;
    parse_magus_pages(&html, &target)
}

fn parse_stonescape_chapter_ref(chapter_url: &str) -> Option<(String, f64)> {
    let parsed = Url::parse(chapter_url.trim()).ok()?;
    let segs: Vec<&str> = parsed.path().split('/').filter(|s| !s.is_empty()).collect();
    let idx = segs.iter().position(|s| s.eq_ignore_ascii_case("series"))?;
    let slug = segs.get(idx + 1)?.trim();
    let ch_seg = segs.get(idx + 2)?.trim();
    if slug.is_empty() {
        return None;
    }
    let ch_lower = ch_seg.to_lowercase();
    let num_str = ch_lower
        .strip_prefix("chapter-")
        .or_else(|| ch_lower.strip_prefix("ch-"))
        .or_else(|| ch_lower.strip_prefix("chapter"))
        .or_else(|| ch_lower.strip_prefix("ch"))
        .unwrap_or(&ch_lower);
    let num: f64 = num_str.parse().ok()?;
    (num.is_finite() && num >= 0.0).then_some((slug.to_string(), num))
}

fn extract_stonescape_chapter_from_json(val: &Value, target_num: f64) -> Option<(String, bool)> {
    let list = val
        .as_array()
        .or_else(|| val.get("chapters").and_then(|v| v.as_array()))?;
    for ch in list {
        if ch
            .get("status")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("draft"))
        {
            continue;
        }
        let num = ch
            .get("chapterNumber")
            .and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok())));
        let Some(n) = num else { continue };
        if (n - target_num).abs() > 1e-6 {
            continue;
        }
        let cid = ch
            .get("chapterId")
            .and_then(|v| v.as_str().map(str::to_string).or_else(|| v.as_i64().map(|x| x.to_string())))?;
        let is_free_now = ch.get("isFreeNow").and_then(|v| v.as_bool());
        let is_purchased = ch.get("isPurchased").and_then(|v| v.as_bool()) == Some(true);
        let is_paid_mode = ch
            .get("accessMode")
            .and_then(|v| v.as_str())
            .is_some_and(|m| !m.eq_ignore_ascii_case("free") && is_free_now != Some(true));
        let locked = (ch.get("locked").and_then(|v| v.as_bool()) == Some(true)
            || is_free_now == Some(false)
            || is_paid_mode)
            && !is_purchased;
        return Some((cid, locked));
    }
    None
}

async fn extract_stonescape_pages(client: &Client, chapter_url: &str) -> Result<Vec<PageItem>, AppError> {
    let Some((slug, ch_num)) = parse_stonescape_chapter_ref(chapter_url) else {
        return Ok(vec![]);
    };
    let list_url = format!("https://stonescape.xyz/api/series/by-slug/{slug}/chapters");
    let Ok(list_res) = client
        .get(&list_url)
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(12))
        .send()
        .await
    else {
        return Ok(vec![]);
    };
    if !list_res.status().is_success() {
        return Ok(vec![]);
    }
    let Ok(list_json) = list_res.json::<Value>().await else {
        return Ok(vec![]);
    };
    let Some((chapter_id, is_locked)) = extract_stonescape_chapter_from_json(&list_json, ch_num) else {
        return Ok(vec![]);
    };
    if is_locked {
        return Err(AppError::ChapterLocked(
            "این چپتر در StoneScape قفل/پولی است و هنوز رایگان نشده است.".to_string(),
        ));
    }
    let pages_url = format!("https://stonescape.xyz/api/chapters/{chapter_id}/pages");
    let Ok(pages_res) = client
        .get(&pages_url)
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(12))
        .send()
        .await
    else {
        return Ok(vec![]);
    };
    if !pages_res.status().is_success() {
        return Ok(vec![]);
    }
    let Ok(pages_json) = pages_res.json::<Value>().await else {
        return Ok(vec![]);
    };
    let raw_pages = pages_json
        .as_array()
        .or_else(|| pages_json.get("pages").and_then(|v| v.as_array()))
        .cloned()
        .unwrap_or_default();
    let mut indexed: Vec<(i64, String)> = Vec::new();
    for (idx, p) in raw_pages.iter().enumerate() {
        if let Some(raw_u) = p.get("url").and_then(|v| v.as_str()) {
            let resolved = resolve_url("https://stonescape.xyz/", raw_u.trim());
            if resolved.starts_with("http") {
                let order = p.get("pageNumber").and_then(|v| v.as_i64()).unwrap_or(idx as i64);
                indexed.push((order, resolved));
            }
        }
    }
    indexed.sort_by_key(|(order, _)| *order);
    let urls = dedup_strings(indexed.into_iter().map(|(_, u)| u).collect());
    Ok(urls.into_iter().map(PageItem::Single).collect())
}

fn extract_roliascan_chapter_id(chapter_url: &str, html: Option<&str>) -> Option<String> {
    static URL_ID_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)-(\d{3,})/?$").unwrap());
    static ATTR_ID_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)data-chapter-id\s*=\s*["'](\d+)["']"#).unwrap());
    if let Some(h) = html {
        if let Some(caps) = ATTR_ID_RE.captures(h) {
            return Some(caps[1].to_string());
        }
    }
    URL_ID_RE.captures(chapter_url.trim()).map(|c| c[1].to_string())
}

fn parse_roliascan_pages_json(val: &Value) -> Vec<PageItem> {
    if val.get("success").and_then(|v| v.as_bool()) == Some(false) {
        return vec![];
    }
    let Some(arr) = val.get("images").and_then(|v| v.as_array()) else {
        return vec![];
    };
    let urls: Vec<String> = arr
        .iter()
        .filter_map(|v| v.as_str())
        .map(|s| resolve_url("https://roliascan.com/", s.trim()))
        .filter(|u| u.starts_with("http"))
        .collect();
    dedup_strings(urls).into_iter().map(PageItem::Single).collect()
}

async fn extract_roliascan_pages(client: &Client, chapter_url: &str) -> Result<Vec<PageItem>, AppError> {
    let mut ch_id = extract_roliascan_chapter_id(chapter_url, None);
    if ch_id.is_none() {
        let mut target = chapter_url.to_string();
        if let Ok(html) = fetch_html_resilient(client, &mut target, "https://roliascan.com/").await {
            ch_id = extract_roliascan_chapter_id(&target, Some(&html));
        }
    }
    let Some(id) = ch_id else {
        return Ok(vec![]);
    };
    let api_url = format!("https://roliascan.com/auth/chapter-content?chapter_id={id}");
    let Ok(res) = client
        .get(&api_url)
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/json")
        .header("Referer", chapter_url)
        .timeout(Duration::from_secs(12))
        .send()
        .await
    else {
        return Ok(vec![]);
    };
    if !res.status().is_success() {
        return Ok(vec![]);
    }
    let Ok(json) = res.json::<Value>().await else {
        return Ok(vec![]);
    };
    Ok(parse_roliascan_pages_json(&json))
}

fn packer_base_n(mut num: usize, radix: usize) -> String {
    const ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if radix < 2 {
        return ALPHABET.get(num).map(|&b| (b as char).to_string()).unwrap_or_else(|| "0".into());
    }
    let mut digits = Vec::new();
    loop {
        let r = num % radix;
        let ch = if r > 35 {
            char::from_u32((r + 29) as u32).unwrap_or('0')
        } else {
            ALPHABET.get(r).map(|&b| b as char).unwrap_or('0')
        };
        digits.push(ch);
        num /= radix;
        if num == 0 {
            break;
        }
    }
    digits.into_iter().rev().collect()
}

fn parse_rumanhua_pages(html: &str) -> Vec<PageItem> {
    const KEY_TABLE: [&str; 10] = [
        "smkhy258", "smkd95fv", "md496952", "cdcsdwq", "vbfsa256",
        "cawf151c", "cd56cvda", "8kihnt9", "dso15tlo", "5ko6plhy",
    ];
    static CONTAINER_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?is)<[^>]*\bclass=["'][^"']*\breaderContainer\b[^"']*["'][^>]*>"#).unwrap()
    });
    static DATA_ID_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)\bdata-id=["'](\d+)["']"#).unwrap());
    static PACKER_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?s)\}\s*\(\s*'((?:\\.|[^'\\])*)'\s*,\s*(\d+)\s*,\s*(\d+)\s*,\s*'((?:\\.|[^'\\])*)'\s*\.split\('\|'\)").unwrap()
    });
    static WORD_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b\w+\b").unwrap());
    static TOKEN_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"__c0rst96\s*=\s*["']([^"']+)["']"#).unwrap());
    static IMG_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)https?://[^"'\s<>]+\.(?:jpg|jpeg|png|webp|avif)(?:\?[^"'\s<>]+)?"#).unwrap()
    });

    let Some(container) = CONTAINER_RE.find(html).map(|m| m.as_str()) else {
        return vec![];
    };
    let Some(key_idx) = DATA_ID_RE.captures(container).and_then(|c| c[1].parse::<usize>().ok()) else {
        return vec![];
    };
    let Some(key) = KEY_TABLE.get(key_idx).copied() else {
        return vec![];
    };

    let unpacked = PACKER_RE
        .captures(html)
        .map(|caps| {
            let payload = caps[1].replace("\\'", "'").replace("\\\\", "\\");
            let radix = caps[2].parse::<usize>().unwrap_or(10);
            let count = caps[3].parse::<usize>().unwrap_or(0);
            let keywords: Vec<&str> = caps[4].split('|').collect();
            let mut dict = HashMap::new();
            for (i, kw) in keywords.iter().enumerate().take(count.min(keywords.len())) {
                if !kw.is_empty() {
                    dict.insert(packer_base_n(i, radix), *kw);
                }
            }
            if dict.is_empty() {
                payload
            } else {
                WORD_RE
                    .replace_all(&payload, |c: &regex::Captures| {
                        let w = &c[0];
                        dict.get(w).copied().unwrap_or(w).to_string()
                    })
                    .into_owned()
            }
        })
        .unwrap_or_default();

    let token = TOKEN_RE
        .captures(&unpacked)
        .or_else(|| TOKEN_RE.captures(html))
        .map(|c| c[1].to_string());
    let Some(enc_token) = token else {
        return vec![];
    };

    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let decode_b64_padded = |s: &str| -> Option<Vec<u8>> {
        let mut clean = s.trim().to_string();
        while !clean.len().is_multiple_of(4) {
            clean.push('=');
        }
        STANDARD.decode(clean.as_bytes()).ok()
    };

    let mut urls = Vec::new();
    if let Some(stage1) = decode_b64_padded(&enc_token) {
        let key_bytes = key.as_bytes();
        let xored: String = stage1
            .iter()
            .enumerate()
            .map(|(i, b)| (b ^ key_bytes[i % key_bytes.len()]) as char)
            .collect();
        if let Some(stage2) = decode_b64_padded(&xored) {
            let decoded = String::from_utf8_lossy(&stage2).into_owned();
            if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&decoded) {
                for item in arr {
                    if let Some(u) = item.as_str() {
                        if u.starts_with("http://") || u.starts_with("https://") {
                            urls.push(u.to_string());
                        }
                    }
                }
            }
            if urls.is_empty() {
                for m in IMG_RE.find_iter(&decoded) {
                    urls.push(m.as_str().to_string());
                }
            }
        }
    }
    if urls.is_empty() {
        for m in IMG_RE.find_iter(&unpacked) {
            urls.push(m.as_str().to_string());
        }
    }
    dedup_strings(urls).into_iter().map(PageItem::Single).collect()
}

async fn extract_rumanhua_pages(client: &Client, chapter_url: &str) -> Result<Vec<PageItem>, AppError> {
    let mut target = chapter_url.to_string();
    let referer = Url::parse(chapter_url)
        .ok()
        .map(|u| format!("{}/", u.origin().ascii_serialization()))
        .unwrap_or_else(|| chapter_url.to_string());
    let html = fetch_html_resilient(client, &mut target, &referer).await?;
    Ok(parse_rumanhua_pages(&html))
}

fn extract_balanced_json_slice(s: &str, open_idx: usize, open_ch: char, close_ch: char) -> Option<&str> {
    let tail = s.get(open_idx..)?;
    if !tail.starts_with(open_ch) {
        return None;
    }
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (rel_idx, ch) in tail.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_string = !in_string;
            continue;
        }
        if in_string {
            continue;
        }
        if ch == open_ch {
            depth += 1;
        } else if ch == close_ch {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(&tail[..=rel_idx]);
            }
        }
    }
    None
}

fn is_reimanga_login_required(html: &str) -> bool {
    let unescaped = html.replace(r#"\""#, "\"");
    unescaped.contains(r#""login_required":true"#)
        || unescaped.contains(r#""login_only":1"#)
        || unescaped.contains(r#""login_only":true"#)
        || unescaped.contains(r#""readerNonce":null"#)
}

fn extract_reimanga_handoff(html: &str) -> Option<(i64, i64, String)> {
    let unescaped = html.replace(r#"\""#, "\"");
    let nonce_key_idx = unescaped.find(r#""readerNonce""#)?;
    let after_key = unescaped[nonce_key_idx + r#""readerNonce""#.len()..].trim_start();
    let after_colon = after_key.strip_prefix(':')?.trim_start();
    let quote_start = after_colon.strip_prefix('"')?;
    let nonce_end = quote_start.find('"')?;
    let reader_nonce = quote_start[..nonce_end].trim().to_string();
    if reader_nonce.is_empty() {
        return None;
    }

    let prefix_start = nonce_key_idx.saturating_sub(1600);
    let prefix = &unescaped[prefix_start..nonce_key_idx];
    let ch_key_idx = prefix.rfind(r#""chapter""#)?;
    let brace_rel = prefix[ch_key_idx..].find('{')?;
    let ch_json_str = extract_balanced_json_slice(prefix, ch_key_idx + brace_rel, '{', '}')?;
    let ch_val: Value = serde_json::from_str(ch_json_str).ok()?;
    let manga_id = ch_val.get("mangaId").and_then(|v| v.as_i64()).filter(|&n| n > 0)?;
    let chapter_id = ch_val.get("chapterId").and_then(|v| v.as_i64()).filter(|&n| n > 0)?;
    Some((manga_id, chapter_id, reader_nonce))
}

fn extract_reimanga_images_from_html(html: &str) -> (Vec<String>, bool) {
    let unescaped = html.replace(r#"\""#, "\"");
    let mut search_from = 0usize;
    let mut has_r2_pack = false;
    let mut collected: Vec<(i64, String)> = Vec::new();

    while let Some(rel_key) = unescaped[search_from..].find(r#""images""#) {
        let key_abs = search_from + rel_key;
        search_from = key_abs + r#""images""#.len();
        let after_key = unescaped[search_from..].trim_start();
        let Some(after_colon) = after_key.strip_prefix(':') else {
            continue;
        };
        let after_ws = after_colon.trim_start();
        if !after_ws.starts_with('[') {
            continue;
        }
        let arr_abs = unescaped.len() - after_ws.len();
        let Some(arr_slice) = extract_balanced_json_slice(&unescaped, arr_abs, '[', ']') else {
            continue;
        };
        let Ok(items) = serde_json::from_str::<Vec<Value>>(arr_slice) else {
            continue;
        };
        for (idx, item) in items.iter().enumerate() {
            if item.get("storage").and_then(|v| v.as_str()) == Some("r2-pack") {
                has_r2_pack = true;
            }
            if let Some(raw_url) = item.get("image_url").and_then(|v| v.as_str()) {
                let trimmed = raw_url.trim();
                if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                    let page_num = item
                        .get("page_number")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(idx as i64 + 1);
                    collected.push((page_num, trimmed.to_string()));
                }
            }
        }
        if !collected.is_empty() {
            break;
        }
    }

    collected.sort_by_key(|(page, _)| *page);
    let urls = dedup_strings(collected.into_iter().map(|(_, u)| u).collect());
    (urls, has_r2_pack)
}

fn is_safe_public_reader_url(raw: &str) -> bool {
    let Ok(parsed) = Url::parse(raw) else {
        return false;
    };
    if parsed.scheme() != "https" && parsed.scheme() != "http" {
        return false;
    }
    let Some(host) = parsed.host_str().map(|h| h.to_lowercase()) else {
        return false;
    };
    if host == "localhost" || host == "127.0.0.1" || host == "0.0.0.0" || host.contains(':') {
        return false;
    }
    if host.starts_with("192.168.") || host.starts_with("10.") || host.starts_with("169.254.") {
        return false;
    }
    if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
        if ip.is_private() || ip.is_loopback() || ip.is_link_local() {
            return false;
        }
    }
    true
}

async fn extract_reimanga_pages(client: &Client, chapter_url: &str) -> Result<Vec<PageItem>, AppError> {
    let mut target = chapter_url.to_string();
    let html = fetch_html_resilient(client, &mut target, "https://reimanga.net/").await?;

    let (direct_urls, direct_r2_pack) = extract_reimanga_images_from_html(&html);
    if !direct_urls.is_empty() {
        return Ok(direct_urls.into_iter().map(PageItem::Single).collect());
    }

    let Some((manga_id, chapter_id, nonce)) = extract_reimanga_handoff(&html) else {
        if direct_r2_pack {
            return Err(AppError::CloudflareBlocked(
                "چپترهای r2-pack در ReiManga پشت سیستم ضدربات و Turnstile هستند و دانلود خودکار آن‌ها پشتیبانی نمی‌شود."
                    .to_string(),
            ));
        }
        if is_reimanga_login_required(&html) {
            return Err(AppError::ChapterLocked(
                "این چپتر در ReiManga قفل است (نیازمند ورود به حساب کاربری).".to_string(),
            ));
        }
        return Ok(vec![]);
    };

    let Ok(ticket_res) = client
        .post("https://reimanga.net/api/reader/ticket")
        .header("User-Agent", USER_AGENT)
        .header("Content-Type", "application/json")
        .header("Origin", "https://reimanga.net")
        .header("Referer", &target)
        .json(&json!({
            "chapterId": chapter_id,
            "mangaId": manga_id,
            "nonce": nonce,
            "src": "handoff",
        }))
        .timeout(Duration::from_secs(12))
        .send()
        .await
    else {
        return Ok(vec![]);
    };

    if matches!(ticket_res.status().as_u16(), 401 | 403) {
        let body = ticket_res.text().await.unwrap_or_default();
        if body.contains("login") {
            return Err(AppError::ChapterLocked(
                "این چپتر در ReiManga قفل است (نیازمند ورود به حساب کاربری).".to_string(),
            ));
        }
        return Err(AppError::CloudflareBlocked(
            "دسترسی به ریدر ReiManga مسدود شده است.".to_string(),
        ));
    }
    if !ticket_res.status().is_success() {
        return Ok(vec![]);
    }
    let Ok(ticket_json) = ticket_res.json::<Value>().await else {
        return Ok(vec![]);
    };
    let Some(mut reader_url) = ticket_json
        .get("url")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|u| is_safe_public_reader_url(u))
    else {
        return Ok(vec![]);
    };

    let reader_html = fetch_html_resilient(client, &mut reader_url, "https://reimanga.net/").await?;
    let (urls, has_r2_pack) = extract_reimanga_images_from_html(&reader_html);
    if !urls.is_empty() {
        return Ok(urls.into_iter().map(PageItem::Single).collect());
    }
    if has_r2_pack {
        return Err(AppError::CloudflareBlocked(
            "چپترهای r2-pack در ReiManga پشت سیستم ضدربات و Turnstile هستند و دانلود خودکار آن‌ها پشتیبانی نمی‌شود."
                .to_string(),
        ));
    }
    Ok(vec![])
}

fn is_ridibooks_host(host: &str) -> bool {
    matches!(
        host.to_lowercase().as_str(),
        "ridibooks.com"
            | "www.ridibooks.com"
            | "view.ridibooks.com"
            | "ridi.com"
            | "www.ridi.com"
            | "view.ridi.com"
    )
}

fn parse_ridibooks_book_id(chapter_url: &str) -> Option<String> {
    let parsed = Url::parse(chapter_url.trim()).ok()?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }
    let host = parsed.host_str()?;
    if !is_ridibooks_host(host) {
        return None;
    }
    let segs: Vec<&str> = parsed.path().split('/').filter(|s| !s.is_empty()).collect();
    if segs.first().is_some_and(|s| s.eq_ignore_ascii_case("books")) {
        if let Some(id) = segs.get(1).copied().filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())) {
            return Some(id.to_string());
        }
    }
    if parsed.path().eq_ignore_ascii_case("/v2/Detail") || parsed.path().eq_ignore_ascii_case("/v2/Detail/") {
        if let Some((_, id)) = parsed.query_pairs().find(|(k, _)| k == "id") {
            let trimmed = id.trim();
            if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn parse_ridibooks_generate_response(val: &Value) -> Result<Vec<PageItem>, AppError> {
    if val.get("success").and_then(|v| v.as_bool()) == Some(true) {
        let mut urls = Vec::new();
        if let Some(pages) = val.pointer("/data/pages").and_then(|v| v.as_array()) {
            for p in pages {
                if let Some(src) = p.get("src").and_then(|v| v.as_str()).map(str::trim) {
                    if src.starts_with("http://") || src.starts_with("https://") {
                        urls.push(src.to_string());
                    }
                }
            }
        }
        let deduped = dedup_strings(urls);
        if !deduped.is_empty() {
            return Ok(deduped.into_iter().map(PageItem::Single).collect());
        }
        if val
            .pointer("/data/spines")
            .and_then(|v| v.as_array())
            .is_some_and(|s| !s.is_empty())
        {
            return Err(AppError::Other(
                "این اثر در Ridibooks رمان متنی (EPUB) است و فقط کمیک/وبتون پشتیبانی می‌شود.".to_string(),
            ));
        }
        return Ok(vec![]);
    }

    let err_code = val
        .pointer("/error/code")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_uppercase();
    match err_code.as_str() {
        "NOT_AUTHORIZED" => Err(AppError::ChapterLocked(
            "این چپتر در Ridibooks قفل است (نیازمند ورود به حساب کاربری / تایید سن ۱۹+ است).".to_string(),
        )),
        "INVALID_ACCESS" | "NOT_PURCHASED" => Err(AppError::ChapterLocked(
            "این چپتر در Ridibooks قفل است (نیاز به خرید یا اجاره دارد و هنوز رایگان نیست).".to_string(),
        )),
        "NOT_FOUND" => Err(AppError::Other("این کتاب یا چپتر در Ridibooks پیدا نشد.".to_string())),
        _ => {
            let msg = val
                .get("message")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("خطا در دریافت صفحات از Ridibooks.");
            Err(AppError::Other(msg.to_string()))
        }
    }
}

async fn post_ridibooks_generate_via_cffi(book_id: &str) -> Option<String> {
    let py_code = r#"
import sys, site, importlib, json
try:
    import curl_cffi
except ImportError:
    import subprocess
    subprocess.run([sys.executable, "-m", "pip", "install", "--quiet", "--no-cache-dir", "--break-system-packages", "curl_cffi"], check=True)
    u = site.getusersitepackages()
    if u not in sys.path:
        sys.path.insert(0, u)
    importlib.invalidate_caches()
from curl_cffi import requests
book_id = sys.argv[1]
try:
    r = requests.post(
        "https://ridibooks.com/api/web-viewer/generate",
        json={"book_id": book_id},
        headers={
            "Origin": "https://ridibooks.com",
            "Referer": f"https://ridibooks.com/books/{book_id}/view",
            "Accept": "application/json",
        },
        impersonate="chrome120",
        timeout=20,
    )
    if r.text:
        sys.stdout.write(r.text)
except Exception as e:
    sys.stderr.write(f"[AmoDL] ridibooks cffi error: {e}\n")
"#;
    let out = Command::new("python3")
        .args(["-c", py_code, book_id])
        .output()
        .await
        .ok()?;
    if !out.stderr.is_empty() {
        eprintln!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    if out.status.success() && !out.stdout.is_empty() {
        return Some(String::from_utf8_lossy(&out.stdout).to_string());
    }
    None
}

async fn post_ridibooks_generate_json(client: &Client, book_id: &str) -> Result<Value, AppError> {
    let endpoint = "https://ridibooks.com/api/web-viewer/generate";
    let referer = format!("https://ridibooks.com/books/{book_id}/view");
    let payload_str = json!({ "book_id": book_id }).to_string();
    let mut saw_cf_block = false;

    if let Ok(res) = client
        .post(endpoint)
        .header("User-Agent", USER_AGENT)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .header("Origin", "https://ridibooks.com")
        .header("Referer", &referer)
        .body(payload_str.clone())
        .timeout(Duration::from_secs(15))
        .send()
        .await
    {
        let body = res.text().await.unwrap_or_default();
        if let Ok(val) = serde_json::from_str::<Value>(&body) {
            return Ok(val);
        }
        if is_cloudflare_challenge(&body) {
            saw_cf_block = true;
        }
    }

    if let Ok(out) = Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "20",
            "-X",
            "POST",
            "-A",
            USER_AGENT,
            "-H",
            "Content-Type: application/json",
            "-H",
            "Accept: application/json",
            "-H",
            "Origin: https://ridibooks.com",
            "-H",
            &format!("Referer: {referer}"),
            "-d",
            &payload_str,
            endpoint,
        ])
        .output()
        .await
    {
        let body = String::from_utf8_lossy(&out.stdout).to_string();
        if let Ok(val) = serde_json::from_str::<Value>(&body) {
            return Ok(val);
        }
        if is_cloudflare_challenge(&body) {
            saw_cf_block = true;
        }
    }

    if let Some(cffi_body) = post_ridibooks_generate_via_cffi(book_id).await {
        if let Ok(val) = serde_json::from_str::<Value>(&cffi_body) {
            return Ok(val);
        }
        if is_cloudflare_challenge(&cffi_body) {
            saw_cf_block = true;
        }
    }

    if saw_cf_block {
        return Err(AppError::CloudflareBlocked(
            "دسترسی به Ridibooks توسط Cloudflare مسدود شده است.".to_string(),
        ));
    }
    Err(AppError::Other(
        "دریافت اطلاعات چپتر از Ridibooks با خطا مواجه شد.".to_string(),
    ))
}

async fn extract_ridibooks_pages(client: &Client, chapter_url: &str) -> Result<Vec<PageItem>, AppError> {
    let Some(book_id) = parse_ridibooks_book_id(chapter_url) else {
        return Err(AppError::Other(
            "شناسه کتاب در لینک Ridibooks پیدا نشد.".to_string(),
        ));
    };
    let val = post_ridibooks_generate_json(client, &book_id).await?;
    parse_ridibooks_generate_response(&val)
}

fn is_kakao_host(host: &str) -> bool {
    matches!(
        host.to_lowercase().as_str(),
        "page.kakao.com" | "www.page.kakao.com" | "m.page.kakao.com"
    )
}

fn parse_kakao_path(raw_url: &str) -> Option<(String, Option<String>)> {
    let parsed = Url::parse(raw_url.trim()).ok()?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }
    let host = parsed.host_str()?;
    if !is_kakao_host(host) {
        return None;
    }
    let segs: Vec<&str> = parsed.path().split('/').filter(|s| !s.is_empty()).collect();
    if segs.first().is_some_and(|s| s.eq_ignore_ascii_case("content")) {
        if let Some(sid) = segs
            .get(1)
            .copied()
            .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
        {
            let pid = if segs.get(2).is_some_and(|s| s.eq_ignore_ascii_case("viewer")) {
                segs.get(3)
                    .copied()
                    .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
                    .map(str::to_string)
            } else {
                None
            };
            return Some((sid.to_string(), pid));
        }
    }
    if parsed.path().eq_ignore_ascii_case("/home") || parsed.path().eq_ignore_ascii_case("/home/") {
        if let Some((_, sid)) = parsed.query_pairs().find(|(k, _)| k == "seriesId") {
            let trimmed = sid.trim();
            if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return Some((trimmed.to_string(), None));
            }
        }
    }
    None
}

fn parse_kakao_viewer_response(val: &Value) -> Result<Vec<PageItem>, AppError> {
    let result_code = val.get("result_code").and_then(|v| v.as_i64());
    let message_key = val
        .get("message_key")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if let Some(files) = val
        .pointer("/viewer_data/imageDownloadData/files")
        .and_then(|v| v.as_array())
    {
        let mut indexed: Vec<(i64, String)> = Vec::new();
        for f in files {
            let no = f.get("no").and_then(|v| v.as_i64()).unwrap_or(0);
            if let Some(u) = f.get("secureUrl").and_then(|v| v.as_str()).map(str::trim) {
                if u.starts_with("http://") || u.starts_with("https://") {
                    indexed.push((no, u.to_string()));
                }
            }
        }
        indexed.sort_by_key(|(no, _)| *no);
        let deduped = dedup_strings(indexed.into_iter().map(|(_, u)| u).collect());
        if !deduped.is_empty() {
            return Ok(deduped.into_iter().map(PageItem::Single).collect());
        }
    }

    if let Some(vtype) = val.pointer("/viewer_data/type").and_then(|v| v.as_str()) {
        if vtype != "ImageViewerData" {
            return Err(AppError::Other(
                "این اثر در KakaoPage رمان متنی است و فقط کمیک/وبتون پشتیبانی می‌شود.".to_string(),
            ));
        }
    }

    if result_code == Some(-208)
        || result_code == Some(-401)
        || message_key == "api_content_adult_auth_required"
    {
        return Err(AppError::ChapterLocked(
            "این چپتر در KakaoPage قفل است (نیازمند ورود به حساب کاربری / تایید سن ۱۹+ است).".to_string(),
        ));
    }

    if result_code == Some(-200) || message_key == "api_content_not_purchased_item" {
        return Err(AppError::ChapterLocked(
            "این چپتر در KakaoPage قفل است (نیاز به خرید یا بلیت دارد و هنوز رایگان نیست).".to_string(),
        ));
    }

    if result_code == Some(0) {
        return Ok(vec![]);
    }

    let msg = val
        .get("message")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("خطا در دریافت صفحات از KakaoPage.");
    Err(AppError::Other(msg.to_string()))
}

async fn get_json_via_cffi(url: &str, origin: &str, referer: &str) -> Option<String> {
    let py_code = r#"
import sys, site, importlib
try:
    import curl_cffi
except ImportError:
    import subprocess
    subprocess.run([sys.executable, "-m", "pip", "install", "--quiet", "--no-cache-dir", "--break-system-packages", "curl_cffi"], check=True)
    u = site.getusersitepackages()
    if u not in sys.path:
        sys.path.insert(0, u)
    importlib.invalidate_caches()
from curl_cffi import requests
target_url, origin, referer = sys.argv[1], sys.argv[2], sys.argv[3]
try:
    r = requests.get(
        target_url,
        headers={
            "Origin": origin,
            "Referer": referer,
            "Accept": "application/json",
        },
        impersonate="chrome120",
        timeout=20,
    )
    if r.text:
        sys.stdout.write(r.text)
except Exception as e:
    sys.stderr.write(f"[AmoDL] json cffi error: {e}\n")
"#;
    let out = Command::new("python3")
        .args(["-c", py_code, url, origin, referer])
        .output()
        .await
        .ok()?;
    if !out.stderr.is_empty() {
        eprintln!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    if out.status.success() && !out.stdout.is_empty() {
        return Some(String::from_utf8_lossy(&out.stdout).to_string());
    }
    None
}

async fn fetch_json_get_resilient(
    client: &Client,
    url: &str,
    origin: &str,
    referer: &str,
    site_name: &str,
) -> Result<Value, AppError> {
    let mut saw_cf_block = false;

    if let Ok(res) = client
        .get(url)
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/json")
        .header("Origin", origin)
        .header("Referer", referer)
        .timeout(Duration::from_secs(15))
        .send()
        .await
    {
        let body = res.text().await.unwrap_or_default();
        if let Ok(val) = serde_json::from_str::<Value>(&body) {
            return Ok(val);
        }
        if is_cloudflare_challenge(&body) {
            saw_cf_block = true;
        }
    }

    if let Ok(out) = Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "20",
            "-A",
            USER_AGENT,
            "-H",
            "Accept: application/json",
            "-H",
            &format!("Origin: {origin}"),
            "-H",
            &format!("Referer: {referer}"),
            url,
        ])
        .output()
        .await
    {
        let body = String::from_utf8_lossy(&out.stdout).to_string();
        if let Ok(val) = serde_json::from_str::<Value>(&body) {
            return Ok(val);
        }
        if is_cloudflare_challenge(&body) {
            saw_cf_block = true;
        }
    }

    if let Some(cffi_body) = get_json_via_cffi(url, origin, referer).await {
        if let Ok(val) = serde_json::from_str::<Value>(&cffi_body) {
            return Ok(val);
        }
        if is_cloudflare_challenge(&cffi_body) {
            saw_cf_block = true;
        }
    }

    if saw_cf_block {
        return Err(AppError::CloudflareBlocked(format!(
            "دسترسی به {site_name} توسط Cloudflare مسدود شده است."
        )));
    }
    Err(AppError::Other(format!(
        "دریافت اطلاعات چپتر از {site_name} با خطا مواجه شد."
    )))
}

async fn fetch_kakao_json_resilient(
    client: &Client,
    url: &str,
    referer: &str,
) -> Result<Value, AppError> {
    fetch_json_get_resilient(client, url, "https://page.kakao.com", referer, "KakaoPage").await
}

async fn extract_kakao_pages(client: &Client, chapter_url: &str) -> Result<Vec<PageItem>, AppError> {
    let Some((series_id, maybe_pid)) = parse_kakao_path(chapter_url) else {
        return Err(AppError::Other(
            "شناسه اثر در لینک KakaoPage پیدا نشد.".to_string(),
        ));
    };

    let product_id = if let Some(pid) = maybe_pid {
        pid
    } else {
        let list_url = format!(
            "https://bff-page.kakao.com/api/gateway/api/v2/content/product/list?series_id={series_id}&bought_only=false&sort_type=desc&window_size=200"
        );
        let list_ref = format!("https://page.kakao.com/content/{series_id}");
        let list_val = fetch_kakao_json_resilient(client, &list_url, &list_ref).await?;

        let series_item = list_val.pointer("/result/series_item");
        let cat_uid = series_item
            .and_then(|s| s.get("category_uid"))
            .and_then(|v| v.as_i64());
        let cat_name = series_item
            .and_then(|s| s.get("category"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let cat_en = series_item
            .and_then(|s| s.pointer("/translate_property/category/en"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if cat_uid != Some(10) && cat_name != "웹툰" && cat_name != "만화" && cat_en != "Comic" {
            return Err(AppError::Other(
                "این اثر در KakaoPage کمیک/وبتون نیست و پشتیبانی نمی‌شود.".to_string(),
            ));
        }

        let series_adult = series_item
            .and_then(|s| s.get("age_grade"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            >= 19;

        let items = list_val
            .pointer("/result/list")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        let extract_pid = |item: &Value| -> Option<String> {
            item.get("product_id").and_then(|v| {
                v.as_i64()
                    .map(|n| n.to_string())
                    .or_else(|| v.as_str().map(|s| s.trim().to_string()))
            })
        };

        let mut picked: Option<String> = None;
        if !series_adult {
            for row in &items {
                let Some(item) = row.get("item") else { continue };
                let hidden = item.get("hidden").and_then(|v| v.as_bool()).unwrap_or(false);
                let is_free = item.get("is_free").and_then(|v| v.as_bool()).unwrap_or(false);
                let age = item.get("age_grade").and_then(|v| v.as_i64()).unwrap_or(0);
                if !hidden && is_free && age < 19 {
                    if let Some(pid) = extract_pid(item) {
                        picked = Some(pid);
                        break;
                    }
                }
            }
        }
        if picked.is_none() {
            for row in &items {
                let Some(item) = row.get("item") else { continue };
                if let Some(pid) = extract_pid(item) {
                    picked = Some(pid);
                    break;
                }
            }
        }

        match picked {
            Some(pid) => pid,
            None if series_adult => {
                return Err(AppError::ChapterLocked(
                    "این چپتر در KakaoPage قفل است (نیازمند ورود به حساب کاربری / تایید سن ۱۹+ است).".to_string(),
                ));
            }
            None => {
                return Err(AppError::Other(
                    "چپتری برای این اثر در KakaoPage پیدا نشد.".to_string(),
                ));
            }
        }
    };

    let viewer_url = format!(
        "https://bff-page.kakao.com/api/gateway/api/v1/viewer/data?series_id={series_id}&product_id={product_id}"
    );
    let viewer_ref = format!("https://page.kakao.com/content/{series_id}/viewer/{product_id}");
    let val = fetch_kakao_json_resilient(client, &viewer_url, &viewer_ref).await?;
    parse_kakao_viewer_response(&val)
}

fn is_ninkocomics_host(host: &str) -> bool {
    matches!(host.to_lowercase().as_str(), "ninkocomics.com" | "www.ninkocomics.com")
}

fn parse_ninkocomics_pages_url_from_html(html: &str) -> Result<String, AppError> {
    if html.contains("data-unlock-box") || html.contains("Sign in to unlock this chapter with coins") {
        return Err(AppError::ChapterLocked(
            "این چپتر در Ninko Comics قفل است (نیاز به کوین / دسترسی زودهنگام دارد).".to_string(),
        ));
    }
    if html.contains(r#"data-kind="novel""#) || html.contains("data-kind='novel'") {
        return Err(AppError::Other(
            "این اثر در Ninko Comics رمان متنی است و فقط کمیک پشتیبانی می‌شود.".to_string(),
        ));
    }

    let pages_url_re = Regex::new(r#"data-pages-url=["']([^"']+)["']"#).unwrap();
    if let Some(cap) = pages_url_re.captures(html) {
        let raw = cap[1].trim();
        if raw.starts_with("http://") || raw.starts_with("https://") {
            return Ok(raw.to_string());
        }
        return Ok(format!("https://ninkocomics.com{}", if raw.starts_with('/') { "" } else { "/" }) + raw);
    }

    let ch_id_re = Regex::new(r#"data-chapter-id=["'](\d+)["']"#).unwrap();
    if let Some(cap) = ch_id_re.captures(html) {
        return Ok(format!("https://ninkocomics.com/reader/chapter/{}/pages/", &cap[1]));
    }

    Err(AppError::Other(
        "آدرس صفحات چپتر در Ninko Comics پیدا نشد.".to_string(),
    ))
}

fn parse_ninkocomics_pages_json(val: &Value) -> Result<Vec<PageItem>, AppError> {
    if val
        .get("error")
        .and_then(|v| v.as_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("locked"))
    {
        return Err(AppError::ChapterLocked(
            "این چپتر در Ninko Comics قفل است (نیاز به کوین / دسترسی زودهنگام دارد).".to_string(),
        ));
    }

    let mut urls = Vec::new();
    if let Some(pages) = val.get("pages").and_then(|v| v.as_array()) {
        for p in pages {
            let Some(raw) = p.get("url").and_then(|v| v.as_str()).map(str::trim) else {
                continue;
            };
            if raw.is_empty() {
                continue;
            }
            let full = if raw.starts_with("http://") || raw.starts_with("https://") {
                raw.to_string()
            } else {
                format!("https://ninkocomics.com{}{raw}", if raw.starts_with('/') { "" } else { "/" })
            };
            urls.push(full);
        }
    }

    let deduped = dedup_strings(urls);
    if deduped.is_empty() {
        return Err(AppError::Other(
            "هیچ صفحه‌ای در خروجی Ninko Comics پیدا نشد.".to_string(),
        ));
    }
    Ok(deduped.into_iter().map(PageItem::Single).collect())
}

async fn extract_ninkocomics_pages(client: &Client, chapter_url: &str) -> Result<Vec<PageItem>, AppError> {
    let mut target_url = chapter_url.trim().to_string();
    let html = fetch_html_resilient(client, &mut target_url, "https://ninkocomics.com/").await?;

    if target_url.contains("/comic/") && !target_url.contains("/chapter/") {
        let li_re = Regex::new(r#"(?s)<li\b[^>]*>(.*?)</li>"#).unwrap();
        let href_re = Regex::new(r#"href=["'](/chapter/[^"']+)["']"#).unwrap();
        let mut free_href: Option<String> = None;
        let mut any_href: Option<String> = None;
        for cap in li_re.captures_iter(&html) {
            let li = &cap[1];
            let Some(h) = href_re.captures(li).map(|c| c[1].to_string()) else {
                continue;
            };
            if any_href.is_none() {
                any_href = Some(h.clone());
            }
            if !li.contains("data-unlock=") && !li.contains("text-paid-ink") {
                free_href = Some(h);
                break;
            }
        }
        let chosen = free_href.or(any_href).ok_or_else(|| {
            AppError::Other("چپتری در صفحه سری Ninko Comics پیدا نشد.".to_string())
        })?;
        target_url = format!("https://ninkocomics.com{chosen}");
        let ch_html = fetch_html_resilient(client, &mut target_url, chapter_url).await?;
        let pages_url = parse_ninkocomics_pages_url_from_html(&ch_html)?;
        let val = fetch_json_get_resilient(
            client,
            &pages_url,
            "https://ninkocomics.com",
            &target_url,
            "Ninko Comics",
        )
        .await?;
        return parse_ninkocomics_pages_json(&val);
    }

    let pages_url = parse_ninkocomics_pages_url_from_html(&html)?;
    let val = fetch_json_get_resilient(
        client,
        &pages_url,
        "https://ninkocomics.com",
        &target_url,
        "Ninko Comics",
    )
    .await?;
    parse_ninkocomics_pages_json(&val)
}

fn is_godamh_host(host: &str) -> bool {
    let h = host.to_lowercase();
    h == "godamh.com" || h.ends_with(".godamh.com")
}

fn is_flamecomics_host(host: &str) -> bool {
    let h = host.to_lowercase();
    h == "flamecomics.xyz" || h.ends_with(".flamecomics.xyz")
}

fn parse_godamh_chapter_meta(html: &str) -> Option<(String, String, String)> {
    static MID_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"data-mid=["'](\d+)["']"#).unwrap());
    static MS_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"data-ms=["'](\d+)["']"#).unwrap());
    static CS_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"data-cs=["'](\d+)["']"#).unwrap());
    static API_HOST_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"data-api-host=["'](https?://[^"']+)["']"#).unwrap());

    let mid = MID_RE
        .captures(html)
        .or_else(|| MS_RE.captures(html))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())?;
    let cid = CS_RE
        .captures(html)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())?;
    let api_host = API_HOST_RE
        .captures(html)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim_end_matches('/').to_string())
        .unwrap_or_else(|| "https://v2.apikk.top".to_string());
    Some((mid, cid, api_host))
}

fn decode_godamh_images_encrypted(enc: &str) -> Option<Vec<String>> {
    const PREFIX: &str = "J7r";
    const SUFFIX: &str = "nQ";
    const MARKER_KD: &str = "kD";
    const MARKER_W4S: &str = "W4s";
    const SRC: &[u8] = b"_-9876543210abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    const DST: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    let body = enc.strip_prefix(PREFIX)?.strip_suffix(SUFFIX)?;
    if !body.is_ascii() {
        return None;
    }
    let blen = body.len();
    if blen < MARKER_KD.len() + MARKER_W4S.len() + 1 {
        return None;
    }
    let n = blen - MARKER_KD.len() - MARKER_W4S.len();
    let chunk_count = n / 3;
    let pos_kd = (n + 1) / 3;
    let seg_len = n - chunk_count - pos_kd;

    if pos_kd + 2 + seg_len + 3 > blen {
        return None;
    }
    if &body[pos_kd..pos_kd + 2] != MARKER_KD
        || &body[pos_kd + 2 + seg_len..pos_kd + 2 + seg_len + 3] != MARKER_W4S
    {
        return None;
    }

    let part_a = &body[..pos_kd];
    let part_b = &body[pos_kd + 2..pos_kd + 2 + seg_len];
    let part_c = &body[pos_kd + 2 + seg_len + 3..];
    if part_c.len() != chunk_count {
        return None;
    }

    let mut lut = [b'?'; 256];
    for (&s, &d) in SRC.iter().zip(DST.iter()) {
        lut[s as usize] = d;
    }

    let payload: Vec<u8> = [part_c.as_bytes(), part_a.as_bytes(), part_b.as_bytes()].concat();
    let mut b64 = Vec::with_capacity(payload.len() + 4);
    for (chunk_idx, chunk) in payload.chunks(7).enumerate() {
        if chunk_idx % 2 == 1 {
            for &b in chunk.iter().rev() {
                let mapped = lut[b as usize];
                if mapped == b'?' {
                    return None;
                }
                b64.push(mapped);
            }
        } else {
            for &b in chunk.iter() {
                let mapped = lut[b as usize];
                if mapped == b'?' {
                    return None;
                }
                b64.push(mapped);
            }
        }
    }

    let rem = b64.len() % 4;
    if rem != 0 {
        b64.extend(std::iter::repeat_n(b'=', 4 - rem));
    }
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let decoded = STANDARD.decode(&b64).ok()?;
    let arr: Vec<Value> = serde_json::from_slice(&decoded).ok()?;
    let mut entries: Vec<(u64, String)> = arr
        .iter()
        .enumerate()
        .filter_map(|(idx, v)| {
            let order = v.get("order").and_then(|o| o.as_u64()).unwrap_or(idx as u64);
            let url = v.get("url").and_then(|u| u.as_str())?.trim().to_string();
            if url.is_empty() {
                return None;
            }
            Some((order, url))
        })
        .collect();
    entries.sort_by_key(|(o, _)| *o);
    Some(entries.into_iter().map(|(_, u)| u).collect())
}

fn parse_godamh_getinfo_json(val: &Value) -> Result<(Vec<String>, Option<u64>), AppError> {
    let line = val
        .pointer("/data/info/images/line")
        .and_then(|v| v.as_u64());
    let images_val = val.pointer("/data/info/images/images");

    let rels: Vec<String> = if let Some(enc) = images_val.and_then(|v| v.as_str()) {
        decode_godamh_images_encrypted(enc).ok_or_else(|| {
            AppError::Other("رمزگشایی لیست تصاویر چپتر GoDaMH ناموفق بود.".to_string())
        })?
    } else if let Some(arr) = images_val.and_then(|v| v.as_array()) {
        let mut entries: Vec<(u64, String)> = arr
            .iter()
            .enumerate()
            .filter_map(|(idx, item)| {
                if let Some(s) = item.as_str() {
                    let t = s.trim().to_string();
                    return (!t.is_empty()).then_some((idx as u64, t));
                }
                let order = item.get("order").and_then(|o| o.as_u64()).unwrap_or(idx as u64);
                let url = item.get("url").and_then(|u| u.as_str())?.trim().to_string();
                (!url.is_empty()).then_some((order, url))
            })
            .collect();
        entries.sort_by_key(|(o, _)| *o);
        entries.into_iter().map(|(_, u)| u).collect()
    } else {
        Vec::new()
    };

    if rels.is_empty() {
        return Err(AppError::Other(
            "تصویری در پاسخ API چپتر GoDaMH یافت نشد.".to_string(),
        ));
    }
    Ok((dedup_strings(rels), line))
}

fn godamh_cdn_candidates(line: Option<u64>) -> &'static [&'static str] {
    if line == Some(2) {
        &[
            "https://c-nd2-1.6wm.top",
            "https://t-nd2-1.6wm.top",
            "https://c-nd3-1.6wm.top",
            "https://t-nd3-1.6wm.top",
        ]
    } else {
        &[
            "https://c-nd3-1.6wm.top",
            "https://t-nd3-1.6wm.top",
            "https://c-nd2-1.6wm.top",
            "https://t-nd2-1.6wm.top",
        ]
    }
}

fn join_godamh_cdn_url(host: &str, rel: &str) -> String {
    if rel.starts_with("http://") || rel.starts_with("https://") {
        return rel.to_string();
    }
    let clean_host = host.trim_end_matches('/');
    if rel.starts_with('/') {
        format!("{clean_host}{rel}")
    } else {
        format!("{clean_host}/{rel}")
    }
}

async fn probe_godamh_cdn_host(
    client: &Client,
    rel_path: &str,
    referer: &str,
    line: Option<u64>,
) -> String {
    let candidates = godamh_cdn_candidates(line);
    for &host in candidates {
        let probe_url = join_godamh_cdn_url(host, rel_path);
        if let Ok(res) = client
            .head(&probe_url)
            .header("User-Agent", USER_AGENT)
            .header("Referer", referer)
            .timeout(Duration::from_secs(8))
            .send()
            .await
        {
            if res.status().is_success() {
                return host.to_string();
            }
        }
        if let Ok(res) = client
            .get(&probe_url)
            .header("User-Agent", USER_AGENT)
            .header("Referer", referer)
            .header("Range", "bytes=0-63")
            .timeout(Duration::from_secs(8))
            .send()
            .await
        {
            if res.status().is_success() || res.status().as_u16() == 206 {
                return host.to_string();
            }
        }
    }
    candidates[0].to_string()
}

async fn extract_godamh_pages(client: &Client, chapter_url: &str) -> Result<Vec<PageItem>, AppError> {
    let mut target_url = chapter_url.trim().to_string();
    let html = fetch_html_resilient(client, &mut target_url, "https://godamh.com/").await?;

    let (mid, cid, api_host) = parse_godamh_chapter_meta(&html).ok_or_else(|| {
        AppError::Other("شناسه چپتر (data-mid/data-cs) در صفحه GoDaMH یافت نشد.".to_string())
    })?;

    let primary_api = format!("{api_host}/api/v2/chapter/getinfo?m={mid}&c={cid}");
    let val = match fetch_json_get_resilient(
        client,
        &primary_api,
        "https://godamh.com",
        &target_url,
        "GoDaMH",
    )
    .await
    {
        Ok(v) => v,
        Err(primary_err) => {
            if api_host != "https://api-get-v3.mgsearcher.com" {
                let fallback_api = format!(
                    "https://api-get-v3.mgsearcher.com/api/v2/chapter/getinfo?m={mid}&c={cid}"
                );
                fetch_json_get_resilient(
                    client,
                    &fallback_api,
                    "https://godamh.com",
                    &target_url,
                    "GoDaMH",
                )
                .await
                .map_err(|_| primary_err)?
            } else {
                return Err(primary_err);
            }
        }
    };

    let (rels, line) = parse_godamh_getinfo_json(&val)?;
    if rels[0].starts_with("http://") || rels[0].starts_with("https://") {
        return Ok(rels.into_iter().map(PageItem::Single).collect());
    }

    let cdn_host = probe_godamh_cdn_host(client, &rels[0], &target_url, line).await;
    let urls = rels
        .into_iter()
        .map(|rel| PageItem::Single(join_godamh_cdn_url(&cdn_host, &rel)))
        .collect();
    Ok(urls)
}

fn parse_flamecomics_pages_from_html(html: &str, chapter_url: &str) -> Vec<PageItem> {
    let doc = Html::parse_document(html);
    if let Ok(sel) = Selector::parse("img[src*='/uploads/images/series/']") {
        let mut urls = Vec::new();
        for el in doc.select(&sel) {
            if let Some(src) = el.value().attr("src") {
                let trimmed = src.trim();
                let lower = trimmed.to_ascii_lowercase();
                if !trimmed.is_empty()
                    && !trimmed.starts_with("data:")
                    && !lower.contains("thumbnail")
                    && !lower.contains("/cover")
                    && !AD_IMG_RE.is_match(trimmed)
                {
                    urls.push(resolve_url(chapter_url, trimmed));
                }
            }
        }
        let deduped = dedup_strings(urls);
        if !deduped.is_empty() {
            return deduped.into_iter().map(PageItem::Single).collect();
        }
    }

    // Fallback: parse __NEXT_DATA__ props.pageProps.chapter.{series_id, token, images}
    if let Ok(next_sel) = Selector::parse("script#__NEXT_DATA__") {
        if let Some(script_el) = doc.select(&next_sel).next() {
            let raw_json: String = script_el.text().collect();
            if let Ok(val) = serde_json::from_str::<Value>(&raw_json) {
                if let Some(ch) = val.pointer("/props/pageProps/chapter") {
                    let series_id = ch
                        .get("series_id")
                        .and_then(|v| v.as_u64().map(|n| n.to_string()).or_else(|| v.as_str().map(str::to_string)))
                        .unwrap_or_default();
                    let token = ch.get("token").and_then(|v| v.as_str()).unwrap_or("");
                    if !series_id.is_empty() && !token.is_empty() {
                        let mut indexed: Vec<(usize, String)> = Vec::new();
                        if let Some(obj) = ch.get("images").and_then(|v| v.as_object()) {
                            for (k, v) in obj {
                                let idx = k.parse::<usize>().unwrap_or(usize::MAX);
                                if let Some(name) = v.get("name").and_then(|n| n.as_str()) {
                                    if !name.trim().is_empty() {
                                        indexed.push((
                                            idx,
                                            format!("https://cdn.flamecomics.xyz/uploads/images/series/{series_id}/{token}/{}", name.trim()),
                                        ));
                                    }
                                }
                            }
                        } else if let Some(arr) = ch.get("images").and_then(|v| v.as_array()) {
                            for (idx, v) in arr.iter().enumerate() {
                                if let Some(name) = v
                                    .get("name")
                                    .and_then(|n| n.as_str())
                                    .or_else(|| v.as_str())
                                {
                                    if !name.trim().is_empty() {
                                        let u = if name.starts_with("http") {
                                            name.trim().to_string()
                                        } else {
                                            format!("https://cdn.flamecomics.xyz/uploads/images/series/{series_id}/{token}/{}", name.trim())
                                        };
                                        indexed.push((idx, u));
                                    }
                                }
                            }
                        }
                        indexed.sort_by_key(|(idx, _)| *idx);
                        let urls = dedup_strings(indexed.into_iter().map(|(_, u)| u).collect());
                        if !urls.is_empty() {
                            return urls.into_iter().map(PageItem::Single).collect();
                        }
                    }
                }
            }
        }
    }

    vec![]
}

async fn extract_flamecomics_pages(
    client: &Client,
    chapter_url: &str,
) -> Result<Vec<PageItem>, AppError> {
    let mut target_url = chapter_url.trim().to_string();
    let html = fetch_html_resilient(client, &mut target_url, "https://flamecomics.xyz/").await?;
    if is_clean_html_locked(&html) {
        return Err(AppError::ChapterLocked(
            "این چپتر قفل/پولی است و هنوز رایگان نشده است.".to_string(),
        ));
    }
    Ok(parse_flamecomics_pages_from_html(&html, &target_url))
}

async fn get_chapter_page_urls(
    client: &Client,
    chapter_url: &str,
    repo_root: &Path,
) -> Result<Vec<PageItem>, AppError> {
    let host = Url::parse(chapter_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_lowercase()))
        .unwrap_or_default();

    if is_comix_host(&host) {
        return extract_comix_pages(client, chapter_url).await;
    }

    if is_magapoke_host(&host) {
        return extract_magapoke_pages(client, chapter_url).await;
    }

    if is_godamh_host(&host) {
        return extract_godamh_pages(client, chapter_url).await;
    }

    if is_flamecomics_host(&host) {
        return extract_flamecomics_pages(client, chapter_url).await;
    }

    if is_ninkocomics_host(&host) {
        return extract_ninkocomics_pages(client, chapter_url).await;
    }

    if is_kakao_host(&host) {
        return extract_kakao_pages(client, chapter_url).await;
    }

    if is_ridibooks_host(&host) {
        return extract_ridibooks_pages(client, chapter_url).await;
    }

    if host.contains("lolobun.com") && chapter_url.to_lowercase().contains("/cmtsu") {
        return Err(AppError::Other(
            "لینک ارسال‌شده مربوط به بخش نظرات LoLoBun است نه صفحه چپتر.".to_string(),
        ));
    }

    if host == "reimanga.net" || host.ends_with(".reimanga.net") {
        return extract_reimanga_pages(client, chapter_url).await;
    }

    if host == "stonescape.xyz" || host.ends_with(".stonescape.xyz") {
        let pages = extract_stonescape_pages(client, chapter_url).await?;
        if !pages.is_empty() {
            return Ok(pages);
        }
    }

    if host == "roliascan.com" || host.ends_with(".roliascan.com") {
        let pages = extract_roliascan_pages(client, chapter_url).await?;
        if !pages.is_empty() {
            return Ok(pages);
        }
    }

    if host == "dumanwu.com"
        || host.ends_with(".dumanwu.com")
        || host == "dumanwu1.com"
        || host.ends_with(".dumanwu1.com")
        || host == "rumanhua2.com"
        || host.ends_with(".rumanhua2.com")
    {
        let pages = extract_rumanhua_pages(client, chapter_url).await?;
        if !pages.is_empty() {
            return Ok(pages);
        }
    }

    if host == "mangahub.io" || host.ends_with(".mangahub.io") {
        let pages = extract_mangahub_pages(client, chapter_url).await?;
        if !pages.is_empty() {
            return Ok(pages);
        }
    }

    if host == "magustoon.org" || host.ends_with(".magustoon.org") {
        let pages = extract_magus_pages(client, chapter_url).await?;
        if !pages.is_empty() {
            return Ok(pages);
        }
    }

    if host.contains("ac.qq.com") {
        return extract_acqq_pages(client, chapter_url).await;
    }

    if host.contains("asurascans.com") || host.contains("asuracomic.net") {
        let pages = extract_asura_pages(client, chapter_url).await?;
        if !pages.is_empty() {
            return Ok(pages);
        }
    }
    if host.contains("mangadex.org") {
        let pages = extract_mangadex_pages(client, chapter_url).await;
        if !pages.is_empty() {
            return Ok(pages);
        }
    }
    if host.contains("senkuro.com") {
        let pages = extract_senkuro_pages(client, chapter_url).await;
        if !pages.is_empty() {
            return Ok(pages);
        }
    }
    if host.contains("webtoons.com") {
        let pages = extract_webtoons_pages(client, chapter_url).await;
        if !pages.is_empty() {
            return Ok(pages);
        }
    }
    if host.contains("comic.naver.com") {
        let pages = extract_naver_pages(client, chapter_url).await?;
        if !pages.is_empty() {
            return Ok(pages);
        }
    }
    if host.contains("kuaikanmanhua.com") || host.contains("kkmh.com") {
        let pages = extract_kuaikan_pages(client, chapter_url).await?;
        if !pages.is_empty() {
            return Ok(pages);
        }
    }
    if host.contains("hipmh") {
        let scripts_dir = repo_root.join("scripts");
        let pages = extract_hipmh_pages(chapter_url, &scripts_dir).await;
        if !pages.is_empty() {
            return Ok(pages);
        }
    }
    if host.contains("vortexscans.org") || host.contains("nyxscans.com") {
        let pages = extract_iken_api_pages(client, chapter_url).await?;
        if !pages.is_empty() {
            return Ok(pages);
        }
        if host.contains("vortexscans.org") {
            let fallback = extract_vortex_pages(client, chapter_url).await?;
            if !fallback.is_empty() {
                return Ok(fallback);
            }
        }
    }

    let mut target_url = chapter_url.to_string();
    if host.contains("mgeko") && target_url.contains("/manga/") {
        if let Some(pos) = target_url.find("/chapter-") {
            let (manga_base, ch_part) = target_url.split_at(pos);
            let ch_num_str = ch_part.trim_start_matches("/chapter-").trim_matches('/');
            let all_chapters_url = format!("{manga_base}/all-chapters/");
            if let Ok(res) = client
                .get(&all_chapters_url)
                .header("User-Agent", USER_AGENT)
                .timeout(Duration::from_secs(10))
                .send()
                .await
            {
                if let Ok(html) = res.text().await {
                    let pattern = format!("chapter-{ch_num_str}");
                    let doc = Html::parse_document(&html);
                    if let Ok(sel) = Selector::parse("a[href*='reader/en']") {
                        for el in doc.select(&sel) {
                            if let Some(href) = el.value().attr("href") {
                                if href.contains(&pattern) {
                                    target_url = resolve_url(&all_chapters_url, href);
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if stale_mangak_chapter_number(&target_url).is_some() {
        if let Some(healed) = resolve_mangak_api_chapter_url(client, "https://api.mangak.io", &target_url).await {
            println!("[AmoDL] Healed stale MangaK chapter URL -> {healed}");
            target_url = healed;
        }
    }

    let manifests = load_manifests(repo_root);
    let manifest = find_matching_manifest(&manifests, &target_url);
    match extract_html_pages(client, target_url.clone(), manifest).await {
        Err(AppError::Other(msg)) if msg.contains("404") && extract_mangak_title_id(&target_url).is_some() => {
            if let Some(healed) = resolve_mangak_api_chapter_url(client, "https://api.mangak.io", &target_url).await {
                if healed != target_url {
                    let healed_manifest = find_matching_manifest(&manifests, &healed);
                    return extract_html_pages(client, healed, healed_manifest).await;
                }
            }
            Err(AppError::Other(msg))
        }
        res => res,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 2. Live Telegram Progress Tracker
// ─────────────────────────────────────────────────────────────────────────────

fn normalize_bot_api_base(api_base: &str) -> String {
    let trimmed = api_base.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        "https://api.telegram.org".to_string()
    } else {
        trimmed.to_string()
    }
}

fn bot_api_url(api_base: &str, bot_token: &str, method: &str) -> String {
    format!("{}/bot{bot_token}/{method}", normalize_bot_api_base(api_base))
}

fn is_bale_api_base(api_base: &str) -> bool {
    api_base.to_ascii_lowercase().contains("bale.ai")
}

fn html_to_bale_markdown(html: &str) -> String {
    if html.is_empty() {
        return String::new();
    }
    let tg_emoji_re = Regex::new(r"(?is)<tg-emoji\b[^>]*>(.*?)</tg-emoji>").unwrap();
    let link_re = Regex::new(r#"(?is)<a\b[^>]*href=["']([^"']+)["'][^>]*>(.*?)</a>"#).unwrap();
    let code_re = Regex::new(r"(?i)</?code\b[^>]*>").unwrap();
    let bold_re = Regex::new(r"(?is)<(?:b|strong)\b[^>]*>(.*?)</(?:b|strong)>").unwrap();
    let italic_re = Regex::new(r"(?is)<(?:i|em)\b[^>]*>(.*?)</(?:i|em)>").unwrap();
    let tag_re = Regex::new(r"</?[a-zA-Z][^>]*>").unwrap();

    let out = tg_emoji_re.replace_all(html, "$1");
    let out = link_re.replace_all(&out, |caps: &regex::Captures| {
        let href = caps.get(1).map(|m| m.as_str().trim()).unwrap_or("");
        let raw_label = caps.get(2).map(|m| m.as_str()).unwrap_or("");
        let label = tag_re.replace_all(raw_label, "").trim().to_string();
        if label.is_empty() || label == href {
            href.to_string()
        } else {
            format!("[{label}]({href})")
        }
    });
    let out = code_re.replace_all(&out, "");
    let out = bold_re.replace_all(&out, |caps: &regex::Captures| {
        let inner = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        if inner.trim().is_empty() {
            inner.to_string()
        } else {
            format!("*{}*", inner.trim())
        }
    });
    let out = italic_re.replace_all(&out, |caps: &regex::Captures| {
        let inner = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        if inner.trim().is_empty() {
            inner.to_string()
        } else {
            format!("_{}_", inner.trim())
        }
    });
    let out = tag_re.replace_all(&out, "");
    out.replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn sanitize_markup_for_bale(markup: &Value) -> Value {
    let Some(rows) = markup.get("inline_keyboard").and_then(|v| v.as_array()) else {
        return markup.clone();
    };
    let clean_rows: Vec<Value> = rows
        .iter()
        .map(|row| {
            let btns: Vec<Value> = row
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .map(|btn| {
                            let mut obj = serde_json::Map::new();
                            if let Some(t) = btn.get("text") {
                                obj.insert("text".to_string(), t.clone());
                            }
                            if let Some(cb) = btn.get("callback_data") {
                                obj.insert("callback_data".to_string(), cb.clone());
                            }
                            if let Some(u) = btn.get("url") {
                                obj.insert("url".to_string(), u.clone());
                            }
                            Value::Object(obj)
                        })
                        .collect()
                })
                .unwrap_or_default();
            Value::Array(btns)
        })
        .collect();
    json!({ "inline_keyboard": clean_rows })
}

struct TelegramProgress {
    api_base: String,
    is_bale: bool,
    bot_token: String,
    chat_id: String,
    status_msg_id: Option<i64>,
    title: String,
    label: String,
    fmt: String,
    job_id: i64,
    is_en: bool,
    last_update: Mutex<Option<Instant>>,
}

impl TelegramProgress {
    #[allow(clippy::too_many_arguments)]
    fn new(
        bot_token: String,
        chat_id: String,
        status_msg_id: &str,
        title: String,
        label: String,
        fmt: &str,
        job_id: i64,
        lang: &str,
    ) -> Self {
        let msg_id = status_msg_id.trim().parse::<i64>().ok();
        Self {
            api_base: "https://api.telegram.org".to_string(),
            is_bale: false,
            bot_token,
            chat_id,
            status_msg_id: msg_id,
            title,
            label,
            fmt: fmt.to_uppercase(),
            job_id,
            is_en: lang.eq_ignore_ascii_case("en"),
            last_update: Mutex::new(None),
        }
    }

    fn with_api_base(mut self, api_base: String) -> Self {
        let norm = normalize_bot_api_base(&api_base);
        self.is_bale = is_bale_api_base(&norm);
        self.api_base = norm;
        self
    }

    fn format_text(&self, html: &str) -> String {
        if self.is_bale {
            html_to_bale_markdown(html)
        } else {
            html.to_string()
        }
    }

    fn format_markup(&self, markup: &Value) -> Value {
        if self.is_bale {
            sanitize_markup_for_bale(markup)
        } else {
            markup.clone()
        }
    }

    fn bar(percent: i32) -> String {
        let total = 10;
        let filled = ((percent as f64 / 10.0).round() as i32).clamp(0, total) as usize;
        format!("{}{}", "▰".repeat(filled), "▱".repeat(total as usize - filled))
    }

    async fn update(&self, client: &Client, stage_text: &str, percent: i32, force: bool) {
        let Some(msg_id) = self.status_msg_id else {
            return;
        };
        {
            let mut guard = self.last_update.lock().await;
            if !force {
                if let Some(last) = *guard {
                    if last.elapsed() < Duration::from_millis(1500) {
                        return;
                    }
                }
            }
            *guard = Some(Instant::now());
        }

        let bar_str = Self::bar(percent);
        let text = if self.is_en {
            format!(
                "<tg-emoji emoji-id=\"5296482716567495148\">⌛</tg-emoji> <b>Processing download:</b>\n\n<tg-emoji emoji-id=\"5237868881267153432\">🔖</tg-emoji> <b>{}</b>\n<tg-emoji emoji-id=\"5303040337059543238\">🔥</tg-emoji> <b>{}</b>\n<tg-emoji emoji-id=\"5373342633798167891\">💾</tg-emoji> <b>Format:</b> <code>{}</code>\n\n{stage_text}\n<code>[{bar_str}]</code> <b>{percent}%</b>",
                html_escape(&self.title),
                html_escape(&self.label),
                self.fmt
            )
        } else {
            format!(
                "<tg-emoji emoji-id=\"5296482716567495148\">⌛</tg-emoji> <b>در حال پردازش دانلود:</b>\n\n<tg-emoji emoji-id=\"5237868881267153432\">🔖</tg-emoji> <b>{}</b>\n<tg-emoji emoji-id=\"5303040337059543238\">🔥</tg-emoji> <b>{}</b>\n<tg-emoji emoji-id=\"5373342633798167891\">💾</tg-emoji> <b>فرمت:</b> <code>{}</code>\n\n{stage_text}\n<code>[{bar_str}]</code> <b>{percent}%</b>",
                html_escape(&self.title),
                html_escape(&self.label),
                self.fmt
            )
        };

        let mut payload = json!({
            "chat_id": self.chat_id,
            "message_id": msg_id,
            "text": self.format_text(&text)
        });
        if !self.is_bale {
            payload["parse_mode"] = json!("HTML");
        }
        let _ = client
            .post(bot_api_url(&self.api_base, &self.bot_token, "editMessageText"))
            .json(&payload)
            .timeout(Duration::from_secs(5))
            .send()
            .await;
    }

    async fn send_error(&self, client: &Client, error_text: &str) {
        let mut keyboard = Vec::new();
        if self.job_id != 0 {
            keyboard.push(vec![json!({
                "text": "گزارش خطا به ادمین",
                "icon_custom_emoji_id": "5258382581375723416",
                "callback_data": format!("rep_err:{}", self.job_id)
            })]);
        }
        keyboard.push(vec![json!({
            "text": "منوی اصلی",
            "icon_custom_emoji_id": "5305757775752620395",
            "callback_data": "p:home"
        })]);

        let reply_markup = self.format_markup(&json!({ "inline_keyboard": keyboard }));
        let formatted_error = self.format_text(error_text);

        if let Some(msg_id) = self.status_msg_id {
            let mut edit_payload = json!({
                "chat_id": self.chat_id,
                "message_id": msg_id,
                "text": formatted_error,
                "reply_markup": reply_markup
            });
            if !self.is_bale {
                edit_payload["parse_mode"] = json!("HTML");
            }
            if let Ok(res) = client
                .post(bot_api_url(&self.api_base, &self.bot_token, "editMessageText"))
                .json(&edit_payload)
                .timeout(Duration::from_secs(5))
                .send()
                .await
            {
                if res.status().is_success() {
                    return;
                }
            }
        }

        let mut send_payload = json!({
            "chat_id": self.chat_id,
            "text": formatted_error,
            "reply_markup": reply_markup
        });
        if !self.is_bale {
            send_payload["parse_mode"] = json!("HTML");
        }
        let _ = client
            .post(bot_api_url(&self.api_base, &self.bot_token, "sendMessage"))
            .json(&send_payload)
            .timeout(Duration::from_secs(5))
            .send()
            .await;
    }

    async fn delete(&self, client: &Client) {
        let Some(msg_id) = self.status_msg_id else {
            return;
        };
        let _ = client
            .post(bot_api_url(&self.api_base, &self.bot_token, "deleteMessage"))
            .json(&json!({
                "chat_id": self.chat_id,
                "message_id": msg_id
            }))
            .timeout(Duration::from_secs(5))
            .send()
            .await;
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 3. Parallel Image Downloader
// ─────────────────────────────────────────────────────────────────────────────

fn detect_image_ext(content: &[u8]) -> Option<&'static str> {
    if content.len() < 8 {
        return None;
    }
    if content.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some(".jpg");
    }
    if content.starts_with(b"\x89PNG") {
        return Some(".png");
    }
    if content.starts_with(b"RIFF") && content[..content.len().min(16)].windows(4).any(|w| w == b"WEBP") {
        return Some(".webp");
    }
    if content.starts_with(b"GIF8") {
        return Some(".gif");
    }
    if content.len() >= 12 {
        let prefix = &content[..content.len().min(32)];
        if prefix.windows(8).any(|w| w == b"ftypavif" || w == b"ftypavis") {
            return Some(".avif");
        }
    }
    None
}

fn stitch_horizontal(image_bytes_list: &[Vec<u8>]) -> Option<Vec<u8>> {
    if image_bytes_list.is_empty() {
        return None;
    }
    let mut imgs: Vec<DynamicImage> = Vec::with_capacity(image_bytes_list.len());
    for b in image_bytes_list {
        match image::load_from_memory(b) {
            Ok(im) => imgs.push(im),
            Err(e) => {
                eprintln!("stitch_horizontal decode error: {e}");
                return image_bytes_list.first().cloned();
            }
        }
    }
    let total_w: u32 = imgs.iter().map(|im| im.width()).sum();
    let max_h: u32 = imgs.iter().map(|im| im.height()).max().unwrap_or(0);
    let mut canvas = RgbaImage::new(total_w, max_h);
    let mut cur_x = 0;
    for im in imgs {
        let rgba = im.to_rgba8();
        let _ = canvas.copy_from(&rgba, cur_x, 0);
        cur_x += rgba.width();
    }
    let mut out = Cursor::new(Vec::new());
    if DynamicImage::ImageRgba8(canvas)
        .write_to(&mut out, ImageFormat::Png)
        .is_ok()
    {
        Some(out.into_inner())
    } else {
        image_bytes_list.first().cloned()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkerProxyConfig {
    origin: String,
    bot_token: String,
}

fn build_worker_proxy_config(callback_url: &str, bot_token: &str) -> Option<WorkerProxyConfig> {
    let token = bot_token.trim();
    if token.is_empty() {
        return None;
    }
    let origin = Url::parse(callback_url.trim())
        .ok()
        .map(|u| u.origin().ascii_serialization())
        .filter(|o| o.starts_with("http://") || o.starts_with("https://"))
        .unwrap_or_else(|| "https://amodl-telegram-worker.ab0li-4zmmali.workers.dev".to_string());
    Some(WorkerProxyConfig {
        origin,
        bot_token: token.to_string(),
    })
}

fn effective_image_referer<'a>(url: &str, fallback_referer: &'a str) -> &'a str {
    if url.contains("image-comic.pstatic.net") {
        "https://comic.naver.com"
    } else if url.contains("bzcdn.net") {
        "https://www.twbzmg.com/"
    } else if url.contains("storage.hivetoon.com") || url.contains("hivetoons.org") {
        "https://hivetoons.org/"
    } else if url.contains("luacomic.org") {
        "https://luacomic.org/"
    } else if url.contains("acimg.cn") {
        "https://ac.qq.com/"
    } else if url.contains("magustoon.org") {
        "https://magustoon.org/"
    } else if url.contains("mghcdn.com") {
        "https://mangahub.io/"
    } else if url.contains("ridicdn.net") || url.contains("ridibooks.com") {
        "https://ridibooks.com/"
    } else if url.contains("6wm.top") || url.contains("g-mh.online") {
        "https://godamh.com/"
    } else if url.contains("kakao.com") || url.contains("kakaocdn.net") || url.contains("kakaoentcdn.com") {
        "https://page.kakao.com/"
    } else if url.contains("ninkocomics.com") {
        if fallback_referer.contains("ninkocomics.com/chapter/") {
            fallback_referer
        } else {
            "https://ninkocomics.com/chapter/"
        }
    } else if is_mgread_url(url) {
        "https://mgread.io/"
    } else {
        fallback_referer
    }
}

fn is_mgread_url(url: &str) -> bool {
    Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .is_some_and(|h| h == "mgread.io" || h.ends_with(".mgread.io"))
}

async fn fetch_image_bytes(client: &Client, url: &str, referer: &str) -> Option<Vec<u8>> {
    fetch_image_bytes_with_proxy(client, url, referer, None).await
}

async fn fetch_image_bytes_with_proxy(
    client: &Client,
    url: &str,
    referer: &str,
    proxy: Option<&WorkerProxyConfig>,
) -> Option<Vec<u8>> {
    let mut current_url = url.to_string();
    let effective_referer = effective_image_referer(url, referer);
    let mut got_forbidden = false;
    for attempt in 0..3 {
        let req_timeout = if attempt == 0 {
            Duration::from_secs(6)
        } else {
            Duration::from_secs(15)
        };
        let ref_to_send = if attempt == 2 && url.contains("storage.hivetoon.com") {
            ""
        } else {
            effective_referer
        };
        let is_same_origin = Url::parse(&current_url)
            .ok()
            .zip(Url::parse(ref_to_send).ok())
            .is_some_and(|(u, r)| u.host_str() == r.host_str() && u.scheme() == r.scheme());
        let is_ninko_img = current_url.contains("ninkocomics.com");
        let is_mgread_img = is_mgread_url(&current_url);
        let mut req = if is_mgread_img {
            // Mgread's Cloudflare WAF challenges spoofed Chrome UA + sec-ch-ua, but serves 200 to honest Runner UA
            client
                .get(&current_url)
                .header("User-Agent", "AmoDL-Runner/1.0")
                .header("Accept", "image/avif,image/webp,image/apng,image/*,*/*;q=0.8")
                .timeout(req_timeout)
        } else {
            client
                .get(&current_url)
                .header("User-Agent", USER_AGENT)
                .header(
                    "Accept",
                    if is_ninko_img {
                        "*/*"
                    } else {
                        "image/avif,image/webp,image/apng,image/svg+xml,image/*,*/*;q=0.8"
                    },
                )
                .header("sec-ch-ua", r#""Not(A:Brand";v="99", "Google Chrome";v="133", "Chromium";v="133""#)
                .header("sec-ch-ua-mobile", "?0")
                .header("sec-ch-ua-platform", r#""Windows""#)
                .header("sec-fetch-dest", if is_ninko_img { "empty" } else { "image" })
                .header("sec-fetch-mode", if is_ninko_img { "cors" } else { "no-cors" })
                .header("sec-fetch-site", if is_same_origin { "same-origin" } else { "cross-site" })
                .timeout(req_timeout)
        };
        if !ref_to_send.is_empty() {
            req = req.header("Referer", ref_to_send);
        }
        match req.send().await {
            Ok(res) => {
                let status = res.status();
                if status.is_success() {
                    if let Ok(bytes) = res.bytes().await {
                        if bytes.len() >= 32 {
                            return Some(bytes.to_vec());
                        }
                    }
                } else {
                    if status.as_u16() == 403 {
                        got_forbidden = true;
                    }
                    if attempt == 0 {
                        eprintln!("[AmoDL] Image HTTP {status} for {current_url}");
                    }
                }
            }
            Err(e) => {
                if attempt == 0 {
                    eprintln!("[AmoDL] Image error {e} for {current_url}");
                }
            }
        }
        if current_url.contains("hip-cf-1.s3imgs.top") {
            current_url = current_url.replace("hip-cf-1.s3imgs.top", "hip-tx-1.s3imgs.top");
        } else if current_url.contains("hip-tx-1.s3imgs.top") {
            current_url = current_url.replace("hip-tx-1.s3imgs.top", "hip-cf-1.s3imgs.top");
        }
        tokio::time::sleep(Duration::from_millis(200 * (attempt + 1))).await;
    }
    if got_forbidden || url.contains("storage.hivetoon.com") || url.contains("luacomic.org") {
        if let Some(cfg) = proxy {
            let proxy_endpoint = format!("{}/api/image-proxy", cfg.origin);
            if let Ok(res) = client
                .get(&proxy_endpoint)
                .header("Authorization", format!("Bearer {}", cfg.bot_token))
                .query(&[("url", url), ("ref", effective_referer)])
                .timeout(Duration::from_secs(20))
                .send()
                .await
            {
                if res.status().is_success() {
                    if let Ok(bytes) = res.bytes().await {
                        if bytes.len() >= 32 {
                            return Some(bytes.to_vec());
                        }
                    }
                }
            }
        }
    }
    None
}

async fn download_single_image(
    client: &Client,
    sem: &Semaphore,
    item: PageItem,
    index: usize,
    output_dir: &Path,
    referer: &str,
    proxy: Option<&WorkerProxyConfig>,
) -> Option<PathBuf> {
    let _permit = sem.acquire().await.ok()?;
    match item {
        PageItem::Strips(part_urls) => {
            let mut strip_bytes = Vec::with_capacity(part_urls.len());
            for part_url in part_urls {
                let bytes = fetch_image_bytes_with_proxy(client, &part_url, referer, proxy).await?;
                strip_bytes.push(bytes);
            }
            let stitched = tokio::task::spawn_blocking(move || stitch_horizontal(&strip_bytes))
                .await
                .ok()??;
            let filepath = output_dir.join(format!("{index:04}.png"));
            fs::write(&filepath, stitched).ok()?;
            Some(filepath)
        }
        PageItem::Fragments(layout) => {
            let mut part_bytes = Vec::with_capacity(layout.parts.len());
            for part in &layout.parts {
                let bytes = match fetch_image_bytes_with_proxy(client, &part.url, referer, proxy).await {
                    Some(b) => b,
                    None => fetch_bytes_via_cffi(&part.url, referer).await?,
                };
                part_bytes.push(bytes);
            }
            let assembled = tokio::task::spawn_blocking(move || assemble_fragments(&layout, &part_bytes))
                .await
                .ok()??;
            let filepath = output_dir.join(format!("{index:04}.png"));
            fs::write(&filepath, assembled).ok()?;
            Some(filepath)
        }
        PageItem::Single(url) => {
            let bytes = fetch_image_bytes_with_proxy(client, &url, referer, proxy).await?;
            let ext = detect_image_ext(&bytes)?;
            let filepath = output_dir.join(format!("{index:04}{ext}"));
            fs::write(&filepath, bytes).ok()?;
            Some(filepath)
        }
        PageItem::ScrambledGrid {
            url,
            grid_size,
            perm,
        } => {
            let bytes = fetch_image_bytes_with_proxy(client, &url, referer, proxy).await?;
            let descrambled = tokio::task::spawn_blocking(move || {
                descramble_grid_image(&bytes, grid_size, &perm)
            })
            .await
            .ok()??;
            let ext = detect_image_ext(&descrambled).unwrap_or(".jpg");
            let filepath = output_dir.join(format!("{index:04}{ext}"));
            fs::write(&filepath, descrambled).ok()?;
            Some(filepath)
        }
    }
}

async fn download_all_images_cffi(
    page_urls: &[PageItem],
    referer: &str,
    output_dir: &Path,
) -> Vec<PathBuf> {
    download_all_images_cffi_with_proxy(page_urls, referer, output_dir, None).await
}

async fn download_all_images_cffi_with_proxy(
    page_urls: &[PageItem],
    referer: &str,
    output_dir: &Path,
    proxy: Option<&WorkerProxyConfig>,
) -> Vec<PathBuf> {
    let mut items = Vec::new();
    for (idx, p) in page_urls.iter().enumerate() {
        if let PageItem::Single(u) = p {
            items.push((idx + 1, u.clone()));
        }
    }
    if items.is_empty() {
        return vec![];
    }

    let clean_referer = referer.split('#').next().unwrap_or(referer);
    let payload = serde_json::json!({
        "items": items,
        "referer": clean_referer,
        "output_dir": output_dir.to_str().unwrap_or(""),
        "worker_origin": proxy.map(|p| p.origin.as_str()).unwrap_or(""),
        "bot_token": proxy.map(|p| p.bot_token.as_str()).unwrap_or(""),
    });

    let py_code = r#"
import sys, json, os, asyncio, site, importlib

try:
    import curl_cffi
except ImportError:
    import subprocess
    subprocess.run([sys.executable, "-m", "pip", "install", "--quiet", "--no-cache-dir", "--break-system-packages", "curl_cffi"], check=True)
    u = site.getusersitepackages()
    if u not in sys.path:
        sys.path.insert(0, u)
    importlib.invalidate_caches()

from curl_cffi.requests import AsyncSession

data = json.load(sys.stdin)
items = data.get("items", [])
referer = data.get("referer", "")
out_dir = data.get("output_dir", "")
worker_origin = data.get("worker_origin", "").rstrip("/")
bot_token = data.get("bot_token", "")
os.makedirs(out_dir, exist_ok=True)

def detect_ext(content):
    if len(content) < 8: return None
    if content.startswith(b"\xff\xd8\xff"): return ".jpg"
    if content.startswith(b"\x89PNG"): return ".png"
    if content.startswith(b"RIFF") and b"WEBP" in content[:16]: return ".webp"
    if content.startswith(b"GIF8"): return ".gif"
    if b"ftypavif" in content[:32] or b"ftypavis" in content[:32]: return ".avif"
    return None

async def main():
    sem = asyncio.Semaphore(32)
    async with AsyncSession(impersonate="chrome120") as s:
        async def fetch(idx, url):
            async with sem:
                eff_ref = referer
                if "storage.hivetoon.com" in url or "hivetoons.org" in url:
                    eff_ref = "https://hivetoons.org/"
                elif "luacomic.org" in url:
                    eff_ref = "https://luacomic.org/"
                same_origin = bool(eff_ref and url.split("/")[2].lower() == eff_ref.split("/")[2].lower())
                is_ninko = "ninkocomics.com" in url
                headers = {
                    "Accept": "*/*" if is_ninko else "image/avif,image/webp,image/apng,image/svg+xml,image/*,*/*;q=0.8",
                    "Sec-Fetch-Dest": "empty" if is_ninko else "image",
                    "Sec-Fetch-Mode": "cors" if is_ninko else "no-cors",
                    "Sec-Fetch-Site": "same-origin" if same_origin else "cross-site",
                }
                if eff_ref:
                    headers["Referer"] = eff_ref
                for attempt in range(3):
                    try:
                        req_headers = dict(headers)
                        if attempt == 2 and "storage.hivetoon.com" in url:
                            req_headers.pop("Referer", None)
                        r = await s.get(url, headers=req_headers, timeout=15)
                        if r.status_code == 200 and len(r.content) >= 32:
                            ext = detect_ext(r.content)
                            if not ext:
                                sys.stderr.write(f"[cffi] detect_ext failed for {url}, head: {r.content[:32]!r}\n")
                                return None
                            fn = os.path.join(out_dir, f"{idx:04d}{ext}")
                            with open(fn, "wb") as f:
                                f.write(r.content)
                            return fn
                        elif r.status_code == 403 and worker_origin and bot_token:
                            proxy_url = f"{worker_origin}/api/image-proxy"
                            r2 = await s.get(
                                proxy_url,
                                params={"url": url, "ref": eff_ref},
                                headers={"Authorization": f"Bearer {bot_token}"},
                                timeout=20,
                            )
                            if r2.status_code == 200 and len(r2.content) >= 32:
                                ext = detect_ext(r2.content) or ".webp"
                                fn = os.path.join(out_dir, f"{idx:04d}{ext}")
                                with open(fn, "wb") as f:
                                    f.write(r2.content)
                                return fn
                            else:
                                sys.stderr.write(f"[cffi] proxy attempt {attempt}: HTTP {r2.status_code} for {url}\n")
                        else:
                            sys.stderr.write(f"[cffi] attempt {attempt}: HTTP {r.status_code}, len={len(r.content)}, body={r.text[:300]!r}\n")
                    except Exception as e:
                        sys.stderr.write(f"[cffi] attempt {attempt}: error {e} for {url}\n")
                        await asyncio.sleep(0.2 * (attempt + 1))
            return None

        tasks = [fetch(idx, u) for (idx, u) in items]
        results = await asyncio.gather(*tasks)
        files = [r for r in results if r]
        files.sort()
        print(json.dumps({"downloaded": len(files), "files": files}))

asyncio.run(main())
"#;

    let mut child = match Command::new("python3")
        .arg("-c")
        .arg(py_code)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[AmoDL] Failed to spawn python3 cffi helper: {e}");
            return vec![];
        }
    };

    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        let json_bytes = serde_json::to_vec(&payload).unwrap_or_default();
        let _ = stdin.write_all(&json_bytes).await;
        let _ = stdin.flush().await;
        drop(stdin);
    }

    let output = match child.wait_with_output().await {
        Ok(o) if o.status.success() => o,
        Ok(o) => {
            eprintln!("[AmoDL] python3 cffi helper exited with error code: {:?}", o.status.code());
            return vec![];
        }
        Err(e) => {
            eprintln!("[AmoDL] python3 cffi helper execution failed: {e}");
            return vec![];
        }
    };

    let Ok(res) = serde_json::from_slice::<Value>(&output.stdout) else {
        return vec![];
    };

    let mut paths = Vec::new();
    if let Some(files) = res.get("files").and_then(|v| v.as_array()) {
        for f in files {
            if let Some(p) = f.as_str() {
                let pb = PathBuf::from(p);
                if pb.exists() {
                    paths.push(pb);
                }
            }
        }
    }
    paths
}

async fn download_all_images(
    page_urls: Vec<PageItem>,
    referer: &str,
    output_dir: &Path,
    progress: Arc<TelegramProgress>,
    client: &Client,
    proxy: Option<&WorkerProxyConfig>,
) -> Vec<PathBuf> {
    // Comix page hosts refuse any Referer (403); the reader uses
    // referrerPolicy="no-referrer".
    let referer = if Url::parse(referer)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_lowercase()))
        .is_some_and(|h| is_comix_host(&h))
    {
        ""
    } else {
        referer
    };
    let page_urls_backup = page_urls.clone();
    let total = page_urls.len();
    let max_conc = if referer.contains("ac.qq.com") { 4 } else { 32 };
    let sem = Arc::new(Semaphore::new(max_conc));
    let completed = Arc::new(Mutex::new(0usize));
    let mut handles = Vec::with_capacity(total);

    for (idx, item) in page_urls.into_iter().enumerate() {
        let sem_c = Arc::clone(&sem);
        let comp_c = Arc::clone(&completed);
        let prog_c = Arc::clone(&progress);
        let client_c = client.clone();
        let out_dir = output_dir.to_path_buf();
        let ref_str = referer.to_string();
        let proxy_c = proxy.cloned();

        handles.push(tokio::spawn(async move {
            let res = download_single_image(
                &client_c,
                &sem_c,
                item,
                idx + 1,
                &out_dir,
                &ref_str,
                proxy_c.as_ref(),
            )
            .await;
            let done = {
                let mut c = comp_c.lock().await;
                *c += 1;
                *c
            };
            let pct = 10 + ((done as f64 / total as f64) * 70.0) as i32;
            let page_stage = if prog_c.is_en {
                format!("📥 Downloading pages ({done} of {total}):")
            } else {
                format!("📥 در حال دریافت صفحات ({done} از {total}):")
            };
            prog_c
                .update(
                    &client_c,
                    &page_stage,
                    pct,
                    done == total,
                )
                .await;
            res
        }));
    }

    let mut files = Vec::new();
    for h in handles {
        if let Ok(Some(path)) = h.await {
            files.push(path);
        }
    }

    if (files.len() < 1 || (files.len() as f64) < (total as f64) * 0.5) && !page_urls_backup.is_empty() {
        println!(
            "[AmoDL] Standard download retrieved only {}/{} images. Falling back to browser impersonation (curl_cffi)...",
            files.len(),
            total
        );
        progress
            .update(
                client,
                if progress.is_en {
                    "🛡 Retrying with browser impersonation (Bypass CDN)..."
                } else {
                    "🛡 در حال دریافت با لایه ضد تحریم (Bypass CDN)..."
                },
                35,
                false,
            )
            .await;
        let cffi_files = download_all_images_cffi_with_proxy(
            &page_urls_backup,
            referer,
            output_dir,
            proxy,
        )
        .await;
        if cffi_files.len() > files.len() {
            println!(
                "[AmoDL] Browser impersonation fallback retrieved {}/{} images",
                cffi_files.len(),
                total
            );
            files = cffi_files;
        }
    }

    files
}

// ─────────────────────────────────────────────────────────────────────────────
// 4. Image Optimization & Archive Packaging (CBZ / ZIP)
// ─────────────────────────────────────────────────────────────────────────────

fn optimize_images_if_needed(image_files: &mut [PathBuf], quality: u8) {
    let total_size: u64 = image_files
        .iter()
        .filter_map(|p| fs::metadata(p).ok().map(|m| m.len()))
        .sum();

    const MAX_UNCOMPRESSED_BYTES: u64 = 49 * 1024 * 1024;
    if total_size <= MAX_UNCOMPRESSED_BYTES {
        println!(
            "[AmoDL] Total image size ({:.2} MB) <= 49 MB. Keeping original files untouched.",
            total_size as f64 / (1024.0 * 1024.0)
        );
        return;
    }

    println!(
        "[AmoDL] Total image size ({:.2} MB) exceeds Telegram limit. Optimizing to JPEG ({quality}% quality)...",
        total_size as f64 / (1024.0 * 1024.0)
    );

    for path in image_files.iter_mut() {
        let Ok(data) = fs::read(&*path) else { continue };
        let Ok(img) = image::load_from_memory(&data) else { continue };

        let rgb_img = match img {
            DynamicImage::ImageRgba8(ref rgba) => {
                let (w, h) = rgba.dimensions();
                let mut rgb = image::RgbImage::new(w, h);
                for (x, y, pixel) in rgba.enumerate_pixels() {
                    let [r, g, b, a] = pixel.0;
                    if a == 255 {
                        rgb.put_pixel(x, y, image::Rgb([r, g, b]));
                    } else if a == 0 {
                        rgb.put_pixel(x, y, image::Rgb([255, 255, 255]));
                    } else {
                        let alpha = a as f32 / 255.0;
                        let r_out = (r as f32 * alpha + 255.0 * (1.0 - alpha)).round() as u8;
                        let g_out = (g as f32 * alpha + 255.0 * (1.0 - alpha)).round() as u8;
                        let b_out = (b as f32 * alpha + 255.0 * (1.0 - alpha)).round() as u8;
                        rgb.put_pixel(x, y, image::Rgb([r_out, g_out, b_out]));
                    }
                }
                rgb
            }
            _ => img.to_rgb8(),
        };

        let mut jpeg_buf = Vec::with_capacity(data.len() / 2);
        let mut encoder = JpegEncoder::new_with_quality(&mut jpeg_buf, quality);
        if encoder
            .encode(
                rgb_img.as_raw(),
                rgb_img.width(),
                rgb_img.height(),
                ExtendedColorType::Rgb8,
            )
            .is_ok()
        {
            if jpeg_buf.len() < data.len() {
                let target_path = path.with_extension("jpg");
                if fs::write(&target_path, &jpeg_buf).is_ok() {
                    if target_path != *path {
                        let _ = fs::remove_file(&*path);
                        *path = target_path;
                    }
                }
            }
        }
    }

    let new_total_size: u64 = image_files
        .iter()
        .filter_map(|p| fs::metadata(p).ok().map(|m| m.len()))
        .sum();
    println!(
        "[AmoDL] Optimization complete: {:.2} MB -> {:.2} MB",
        total_size as f64 / (1024.0 * 1024.0),
        new_total_size as f64 / (1024.0 * 1024.0)
    );
}

fn create_archive(image_files: &[PathBuf], output_path: &Path) -> std::io::Result<u64> {
    let mut sorted = image_files.to_vec();
    sorted.sort_by_key(|p| p.file_name().map(|n| n.to_os_string()));

    let file = File::create(output_path)?;
    let writer = std::io::BufWriter::with_capacity(256 * 1024, file);
    let mut zip = ZipWriter::new(writer);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);

    for f in sorted {
        if let Some(name) = f.file_name().and_then(|n| n.to_str()) {
            zip.start_file(name, options)?;
            let data = fs::read(&f)?;
            zip.write_all(&data)?;
        }
    }
    zip.finish()?;
    Ok(fs::metadata(output_path)?.len())
}

// ─────────────────────────────────────────────────────────────────────────────
// 5. Temporary Upload & Single-Message Telegram Delivery
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
enum TempProvider {
    Gofile,
    Litterbox(&'static str),
    Tmpfiles,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TempUploadResult {
    url: String,
    provider: TempProvider,
}

/// Ensures temporary uploads always carry a `.zip` filename even when Telegram uses `.cbz`.
fn temp_upload_filename(archive_path: &Path) -> String {
    let base = archive_path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.trim().is_empty())
        .unwrap_or("archive.zip");
    let stem = Path::new(base)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("archive");
    format!("{stem}.zip")
}

fn parse_valid_http_url(raw: &str, allowed_hosts: &[&str]) -> Option<String> {
    let parsed = Url::parse(raw.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if !allowed_hosts.iter().any(|allowed| host_matches(&host, allowed)) {
        return None;
    }
    if parsed.path().is_empty() || parsed.path() == "/" {
        return None;
    }
    Some(parsed.to_string())
}

fn normalize_tmpfiles_dl_url(raw: &str) -> Option<String> {
    let mut parsed = Url::parse(raw.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if !host_matches(&host, "tmpfiles.org") {
        return None;
    }
    let path = parsed.path().to_string();
    if path.is_empty() || path == "/" {
        return None;
    }
    let _ = parsed.set_scheme("https");
    if !path.starts_with("/dl/") {
        let suffix = path.trim_start_matches('/');
        parsed.set_path(&format!("/dl/{suffix}"));
    }
    Some(parsed.to_string())
}

fn parse_gofile_upload_response(v: &Value) -> Option<String> {
    if v.get("status").and_then(|s| s.as_str()) != Some("ok") {
        return None;
    }
    let candidate = v
        .pointer("/data/downloadPage")
        .and_then(|u| u.as_str())
        .map(str::to_string)
        .or_else(|| {
            v.pointer("/data/parentFolderCode")
                .and_then(|c| c.as_str())
                .filter(|c| !c.trim().is_empty())
                .map(|c| format!("https://gofile.io/d/{}", c.trim()))
        })?;
    parse_valid_http_url(&candidate, &["gofile.io"])
}

async fn build_file_part(
    file_path: &Path,
    upload_name: &str,
    mime: &str,
) -> Option<multipart::Part> {
    let file = tokio::fs::File::open(file_path).await.ok()?;
    let len = file.metadata().await.ok().map(|m| m.len()).unwrap_or(0);
    let stream = tokio_util::codec::FramedRead::with_capacity(
        file,
        tokio_util::codec::BytesCodec::new(),
        256 * 1024,
    );
    let body = reqwest::Body::wrap_stream(stream);
    multipart::Part::stream_with_length(body, len)
        .file_name(upload_name.to_string())
        .mime_str(mime)
        .ok()
}

async fn upload_to_gofile(
    client: &Client,
    file_path: &Path,
    upload_name: &str,
    token: &str,
    timeout_secs: u64,
) -> Option<TempUploadResult> {
    let clean_token = token.trim();
    for attempt in 0..2 {
        let part = build_file_part(file_path, upload_name, "application/zip").await?;
        let form = multipart::Form::new().part("file", part);
        let mut req = client
            .post("https://upload.gofile.io/uploadfile")
            .multipart(form)
            .timeout(Duration::from_secs(timeout_secs));
        if !clean_token.is_empty() {
            req = req.bearer_auth(clean_token);
        }

        match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                if status.is_success() {
                    if let Ok(v) = serde_json::from_str::<Value>(&text) {
                        if let Some(url) = parse_gofile_upload_response(&v) {
                            return Some(TempUploadResult {
                                url,
                                provider: TempProvider::Gofile,
                            });
                        }
                    }
                    eprintln!(
                        "Gofile invalid payload: {}",
                        &text[..text.len().min(160)]
                    );
                    return None;
                }
                eprintln!(
                    "Gofile non-200 (attempt {}): {status} {}",
                    attempt + 1,
                    &text[..text.len().min(120)]
                );
                if status.as_u16() != 429 && !status.is_server_error() {
                    return None;
                }
            }
            Err(e) => eprintln!("Gofile upload error (attempt {}): {e}", attempt + 1),
        }
        if attempt == 0 {
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
    }
    None
}

async fn upload_to_litterbox(
    client: &Client,
    file_path: &Path,
    upload_name: &str,
    expiry: &str,
    timeout_secs: u64,
) -> Option<TempUploadResult> {
    let mut options: Vec<&'static str> = match expiry {
        "1h" => vec!["1h"],
        "12h" => vec!["12h"],
        "24h" => vec!["24h"],
        "72h" => vec!["72h"],
        _ => vec!["12h"],
    };
    for e in ["12h", "24h", "1h", "72h"] {
        if !options.contains(&e) {
            options.push(e);
        }
    }

    for exp in options {
        let part = build_file_part(file_path, upload_name, "application/zip").await?;

        let form = multipart::Form::new()
            .text("reqtype", "fileupload")
            .text("time", exp.to_string())
            .part("fileToUpload", part);

        match client
            .post("https://litterbox.catbox.moe/resources/internals/api.php")
            .multipart(form)
            .timeout(Duration::from_secs(timeout_secs))
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                if status.is_success() {
                    if let Some(url) =
                        parse_valid_http_url(&text, &["litterbox.catbox.moe", "catbox.moe"])
                    {
                        return Some(TempUploadResult {
                            url,
                            provider: TempProvider::Litterbox(exp),
                        });
                    }
                }
                eprintln!(
                    "Litterbox non-200 ({exp}): {status} {}",
                    &text[..text.len().min(100)]
                );
            }
            Err(e) => eprintln!("Litterbox upload error ({exp}): {e}"),
        }
    }
    None
}

async fn upload_to_tmpfiles(
    client: &Client,
    file_path: &Path,
    upload_name: &str,
    timeout_secs: u64,
) -> Option<TempUploadResult> {
    let part = build_file_part(file_path, upload_name, "application/zip").await?;
    let form = multipart::Form::new().part("file", part);
    let Ok(resp) = client
        .post("https://tmpfiles.org/api/v1/upload")
        .multipart(form)
        .timeout(Duration::from_secs(timeout_secs))
        .send()
        .await
    else {
        return None;
    };
    if resp.status().is_success() {
        if let Ok(v) = resp.json::<Value>().await {
            if let Some(raw_url) = v.pointer("/data/url").and_then(|u| u.as_str()) {
                if let Some(url) = normalize_tmpfiles_dl_url(raw_url) {
                    return Some(TempUploadResult {
                        url,
                        provider: TempProvider::Tmpfiles,
                    });
                }
            }
        }
    }
    None
}

async fn upload_to_temp_storage(
    client: &Client,
    file_path: &Path,
    gofile_token: &str,
    total_budget_secs: u64,
) -> Option<TempUploadResult> {
    let upload_name = temp_upload_filename(file_path);
    let per_attempt_secs = (total_budget_secs / 2).clamp(15, 60);
    let fut = async {
        if let Some(res) =
            upload_to_gofile(client, file_path, &upload_name, gofile_token, per_attempt_secs).await
        {
            return Some(res);
        }
        if let Some(res) =
            upload_to_litterbox(client, file_path, &upload_name, "12h", per_attempt_secs).await
        {
            return Some(res);
        }
        upload_to_tmpfiles(client, file_path, &upload_name, per_attempt_secs).await
    };
    tokio::time::timeout(Duration::from_secs(total_budget_secs), fut)
        .await
        .ok()
        .flatten()
}

fn build_send_document_keyboard(
    job_id: i64,
    is_en: bool,
    include_temp_button: bool,
    direct_temp_url: Option<&str>,
) -> Value {
    let mut keyboard = Vec::new();
    if include_temp_button && job_id != 0 {
        keyboard.push(vec![json!({
            "text": if is_en { "Temporary Gofile Link (ZIP)" } else { "لینک موقت Gofile (ZIP)" },
            "icon_custom_emoji_id": "5373342633798167891",
            "callback_data": format!("dl_link:{job_id}")
        })]);
    } else if let Some(url) = direct_temp_url {
        keyboard.push(vec![json!({
            "text": if is_en { "Temporary Gofile Link (ZIP)" } else { "لینک موقت Gofile (ZIP)" },
            "icon_custom_emoji_id": "5373342633798167891",
            "url": url
        })]);
    }
    if job_id != 0 {
        keyboard.push(vec![json!({
            "text": if is_en { "Report File Issue" } else { "گزارش مشکل در فایل" },
            "icon_custom_emoji_id": "5258382581375723416",
            "callback_data": format!("rep_err:{job_id}")
        })]);
    }
    keyboard.push(vec![json!({
        "text": if is_en { "Main Menu" } else { "منوی اصلی" },
        "icon_custom_emoji_id": "5305757775752620395",
        "callback_data": "p:home"
    })]);
    json!({ "inline_keyboard": keyboard })
}

fn format_temp_expiry_line(provider: &TempProvider, is_en: bool) -> String {
    match provider {
        TempProvider::Gofile => {
            if is_en {
                "Unknown (automatically deleted by Gofile after inactivity)".to_string()
            } else {
                "نامشخص (توسط Gofile در صورت عدم فعالیت به‌صورت خودکار حذف می‌شود)".to_string()
            }
        }
        TempProvider::Litterbox(exp) => {
            if is_en {
                format!("{exp} (automatically deleted afterward)")
            } else {
                let fa_exp = match *exp {
                    "1h" => "۱ ساعت",
                    "12h" => "۱۲ ساعت",
                    "24h" => "۲۴ ساعت",
                    "72h" => "۷۲ ساعت",
                    other => other,
                };
                format!("{fa_exp} (پس از پایان مهلت به‌صورت خودکار حذف می‌شود)")
            }
        }
        TempProvider::Tmpfiles => {
            if is_en {
                "Temporary (automatically deleted by host)".to_string()
            } else {
                "موقت (حذف خودکار توسط میزبان)".to_string()
            }
        }
    }
}

fn send_document_timeout_secs(file_size: u64, is_bale: bool) -> u64 {
    if is_bale {
        if file_size >= 25 * 1024 * 1024 { 45 } else { 35 }
    } else if file_size >= 25 * 1024 * 1024 {
        120
    } else {
        60
    }
}

fn is_retryable_bot_upload_error(
    status_code: u16,
    api_error_code: Option<u64>,
    is_bale: bool,
) -> bool {
    // On Bale, HTTP 504 means nginx already waited 60s on Bale's storage backend; fall back fast.
    if is_bale && (status_code == 504 || api_error_code == Some(504)) {
        return false;
    }
    status_code == 429
        || status_code >= 500
        || api_error_code.is_some_and(|c| c == 429 || c >= 500)
}

fn format_upload_transport_error(e: &reqwest::Error) -> String {
    let kind = if e.is_timeout() {
        "timeout"
    } else if e.is_connect() {
        "connect"
    } else if e.is_body() {
        "body"
    } else {
        "request"
    };
    let mut causes = Vec::new();
    let mut cur = std::error::Error::source(e);
    while let Some(src) = cur {
        causes.push(src.to_string());
        cur = src.source();
    }
    if causes.is_empty() {
        format!("Direct file delivery exception ({kind})")
    } else {
        format!("Direct file delivery exception ({kind}): {}", causes.join(" -> "))
    }
}

fn fallback_delivery_reason(is_en: bool, file_too_large: bool, tg_upload_failed: bool) -> &'static str {
    if is_en {
        if file_too_large {
            "Due to large file size (over 50 MB)"
        } else if tg_upload_failed {
            "Due to a Telegram direct upload error or timeout"
        } else {
            "Per direct delivery settings"
        }
    } else if file_too_large {
        "به دلیل حجم بالای فایل (بیش از ۵۰ مگابایت)"
    } else if tg_upload_failed {
        "به دلیل خطا یا تایم‌اوت در ارسال مستقیم تلگرام"
    } else {
        "طبق تنظیمات تحویل مستقیم"
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_telegram_document(
    client: &Client,
    progress: &TelegramProgress,
    bot_token: &str,
    chat_id: &str,
    archive_path: &Path,
    file_size: u64,
    caption: &str,
    reply_markup: &Value,
) -> Result<(Option<i64>, Option<String>), String> {
    let is_bale = progress.is_bale;
    let file_name = archive_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("chapter.zip")
        .to_string();
    let final_caption = if is_bale {
        html_to_bale_markdown(caption)
    } else {
        caption.to_string()
    };
    let final_markup = if is_bale {
        sanitize_markup_for_bale(reply_markup)
    } else {
        reply_markup.clone()
    };
    let markup_str = final_markup.to_string();

    // Bale's tapi.bale.ai advertises h2 with a 64 KB stream window that throttles/stalls
    // multi-MB uploads over high-RTT US->Iran links and reused progress sockets.
    let bale_client = if is_bale {
        Client::builder()
            .http1_only()
            .pool_max_idle_per_host(0)
            .connect_timeout(Duration::from_secs(15))
            .tcp_nodelay(true)
            .build()
            .ok()
    } else {
        None
    };
    let upload_client = bale_client.as_ref().unwrap_or(client);
    let max_attempts: usize = 2;
    let timeout_secs = send_document_timeout_secs(file_size, is_bale);
    let url = bot_api_url(&progress.api_base, bot_token, "sendDocument");
    let upload_started = Instant::now();
    let mut last_err = String::new();

    for attempt in 0..max_attempts {
        if attempt > 0 {
            let retry_stage = if progress.is_en {
                format!(
                    "🔄 {} server busy — retrying upload ({}/{max_attempts})...",
                    if is_bale { "Bale" } else { "Telegram" },
                    attempt + 1
                )
            } else {
                format!(
                    "🔄 سرور {} شلوغ است؛ تلاش {} از {max_attempts} برای ارسال مستقیم فایل...",
                    if is_bale { "بله" } else { "تلگرام" },
                    attempt + 1
                )
            };
            progress.update(client, &retry_stage, 96, true).await;
        }
        let Some(part) = build_file_part(archive_path, &file_name, "application/octet-stream").await
        else {
            return Err("Failed to open archive for bot upload".to_string());
        };
        let mut form = multipart::Form::new()
            .text("chat_id", chat_id.to_string())
            .text("caption", final_caption.clone())
            .text("reply_markup", markup_str.clone())
            .part("document", part);
        if !is_bale {
            form = form.text("parse_mode", "HTML");
        }

        let attempt_timeout = if is_bale && attempt > 0 {
            timeout_secs.min(45u64.saturating_sub(upload_started.elapsed().as_secs()).max(20))
        } else {
            timeout_secs
        };
        let resp = match upload_client
            .post(&url)
            .multipart(form)
            .timeout(Duration::from_secs(attempt_timeout))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                last_err = format_upload_transport_error(&e);
                let can_retry = attempt + 1 < max_attempts && !(is_bale && e.is_timeout());
                if can_retry {
                    eprintln!(
                        "Bot upload attempt {}/{max_attempts} failed ({file_size} bytes): {last_err}; retrying...",
                        attempt + 1
                    );
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                    continue;
                }
                return Err(last_err);
            }
        };

        let status = resp.status();
        let body_text = resp.text().await.unwrap_or_default();
        let parsed = serde_json::from_str::<Value>(&body_text).ok();
        if status.is_success() {
            if let Some(ref v) = parsed {
                if v.get("ok").and_then(|b| b.as_bool()) != Some(false) {
                    let msg_id = v.pointer("/result/message_id").and_then(|m| m.as_i64());
                    let file_id = v
                        .pointer("/result/document/file_id")
                        .and_then(|f| f.as_str())
                        .map(|s| s.to_string());
                    return Ok((msg_id, file_id));
                }
            } else {
                return Ok((None, None));
            }
        }

        let api_err_code = parsed
            .as_ref()
            .and_then(|v| v.get("error_code"))
            .and_then(|c| c.as_u64());
        let retry_after = parsed
            .as_ref()
            .and_then(|v| v.pointer("/parameters/retry_after"))
            .and_then(|r| r.as_u64());
        last_err = format!(
            "Bot upload failed ({file_size} bytes, HTTP {}): {body_text}",
            status.as_u16()
        );
        if is_retryable_bot_upload_error(status.as_u16(), api_err_code, is_bale)
            && attempt + 1 < max_attempts
        {
            eprintln!(
                "Bot upload attempt {}/{max_attempts} failed: {last_err}; retrying...",
                attempt + 1
            );
            let wait_secs = retry_after.unwrap_or(2).min(if is_bale { 5 } else { 15 });
            tokio::time::sleep(Duration::from_secs(wait_secs)).await;
            continue;
        }
        return Err(last_err);
    }
    Err(last_err)
}

#[allow(clippy::too_many_arguments)]
async fn deliver_to_telegram(
    client: &Client,
    progress: &TelegramProgress,
    bot_token: &str,
    chat_id: &str,
    archive_path: &Path,
    title: &str,
    label: &str,
    archive_format: &str,
    delivery_mode: &str,
    gofile_token: &str,
) -> (bool, Option<String>, Option<String>, Option<String>) {
    let file_size = fs::metadata(archive_path).map(|m| m.len()).unwrap_or(0);
    let size_mb = file_size as f64 / (1024.0 * 1024.0);
    let file_too_large = file_size as f64 > 49.5 * 1024.0 * 1024.0;
    let should_send_link = delivery_mode == "link_only" || file_too_large;
    let fmt_upper = archive_format.to_uppercase();
    let title_esc = html_escape(title);
    let label_esc = html_escape(label);

    let is_en = progress.is_en;
    let mut preuploaded_temp: Option<TempUploadResult> = None;
    let mut tg_upload_failed = false;

    if !should_send_link {
        progress
            .update(
                client,
                if is_en {
                    "🚀 Sending file & preparing temporary link..."
                } else {
                    "🚀 در حال ارسال فایل و آماده‌سازی لینک موقت..."
                },
                95,
                true,
            )
            .await;
        let caption = if is_en {
            format!(
                "<tg-emoji emoji-id=\"5235695112419303615\">🎁</tg-emoji> <b>File Ready!</b>\n\n<tg-emoji emoji-id=\"5237868881267153432\">🔖</tg-emoji> <b>{title_esc}</b>\n<tg-emoji emoji-id=\"5303040337059543238\">🔥</tg-emoji> <b>{label_esc}</b>\n<tg-emoji emoji-id=\"5373342633798167891\">💾</tg-emoji> <b>Format:</b> <code>{fmt_upper}</code> ({size_mb:.1} MB)\n\n<tg-emoji emoji-id=\"5460980668378931880\">⭐</tg-emoji> <i>Ready to read in comic readers &amp; gallery.</i>"
            )
        } else {
            format!(
                "<tg-emoji emoji-id=\"5235695112419303615\">🎁</tg-emoji> <b>فایل آماده شد!</b>\n\n<tg-emoji emoji-id=\"5237868881267153432\">🔖</tg-emoji> <b>{title_esc}</b>\n<tg-emoji emoji-id=\"5303040337059543238\">🔥</tg-emoji> <b>{label_esc}</b>\n<tg-emoji emoji-id=\"5373342633798167891\">💾</tg-emoji> <b>فرمت:</b> <code>{fmt_upper}</code> ({size_mb:.1} MB)\n\n<tg-emoji emoji-id=\"5460980668378931880\">⭐</tg-emoji> <i>آماده مطالعه در نرم‌افزارهای کمیک‌خوان و گالری.</i>"
            )
        };
        let initial_markup =
            build_send_document_keyboard(progress.job_id, is_en, progress.job_id != 0, None);

        let (tg_res, temp_res) = tokio::join!(
            send_telegram_document(
                client,
                progress,
                bot_token,
                chat_id,
                archive_path,
                file_size,
                &caption,
                &initial_markup,
            ),
            upload_to_temp_storage(client, archive_path, gofile_token, 45)
        );
        preuploaded_temp = temp_res;

        match tg_res {
            Ok((sent_msg_id, doc_file_id)) => {
                progress.delete(client).await;
                if let Some(msg_id) = sent_msg_id {
                    let updated_markup = if let Some(ref temp) = preuploaded_temp {
                        Some(build_send_document_keyboard(
                            progress.job_id,
                            is_en,
                            false,
                            Some(&temp.url),
                        ))
                    } else if progress.job_id != 0 {
                        // Remove dead button when all temporary upload hosts failed/timed out
                        Some(build_send_document_keyboard(
                            progress.job_id,
                            is_en,
                            false,
                            None,
                        ))
                    } else {
                        None
                    };
                    if let Some(reply_markup) = updated_markup {
                        let _ = client
                            .post(bot_api_url(&progress.api_base, bot_token, "editMessageReplyMarkup"))
                            .json(&json!({
                                "chat_id": chat_id,
                                "message_id": msg_id,
                                "reply_markup": progress.format_markup(&reply_markup)
                            }))
                            .timeout(Duration::from_secs(5))
                            .send()
                            .await;
                    }
                }
                return (true, None, preuploaded_temp.map(|t| t.url), doc_file_id);
            }
            Err(err_msg) => {
                tg_upload_failed = true;
                eprintln!("{err_msg}");
            }
        }
    }

    let upload_result = if let Some(existing) = preuploaded_temp {
        Some(existing)
    } else {
        progress
            .update(
                client,
                if is_en {
                    "🌐 Preparing direct download link..."
                } else {
                    "🌐 در حال آماده‌سازی لینک مستقیم دانلود..."
                },
                92,
                true,
            )
            .await;
        upload_to_temp_storage(client, archive_path, gofile_token, 150).await
    };

    let Some(upload) = upload_result else {
        progress
            .send_error(
                client,
                if is_en {
                    "❌ Failed to upload file for temporary direct link"
                } else {
                    "❌ خطا در آپلود فایل برای لینک مستقیم موقت"
                },
            )
            .await;
        return (
            false,
            Some("Failed to upload to temporary storage".to_string()),
            None,
            None,
        );
    };

    let link_url = upload.url.clone();
    let expiry_text = format_temp_expiry_line(&upload.provider, is_en);
    let raw_reason = fallback_delivery_reason(is_en, file_too_large, tg_upload_failed);
    let reason_text = if progress.is_bale {
        raw_reason.replace("تلگرام", "بله").replace("Telegram", "Bale")
    } else {
        raw_reason.to_string()
    };

    let msg_text = if is_en {
        format!(
            "<tg-emoji emoji-id=\"5235695112419303615\">🎁</tg-emoji> <b>File Ready!</b>\n\n<tg-emoji emoji-id=\"5237868881267153432\">🔖</tg-emoji> <b>{title_esc}</b>\n<tg-emoji emoji-id=\"5303040337059543238\">🔥</tg-emoji> <b>{label_esc}</b>\n<tg-emoji emoji-id=\"5373342633798167891\">💾</tg-emoji> <b>Format:</b> <code>{fmt_upper}</code> ({size_mb:.1} MB)\n\n<tg-emoji emoji-id=\"5258382581375723416\">❗️</tg-emoji> {reason_text}, your temporary direct download link is ready:\n\n🔗 <a href=\"{link_url}\"><b>Direct Download {fmt_upper} (Click here)</b></a>\n\n<tg-emoji emoji-id=\"5296482716567495148\">⌛</tg-emoji> <b>Link expiry:</b> {expiry_text}."
        )
    } else {
        format!(
            "<tg-emoji emoji-id=\"5235695112419303615\">🎁</tg-emoji> <b>فایل آماده شد!</b>\n\n<tg-emoji emoji-id=\"5237868881267153432\">🔖</tg-emoji> <b>{title_esc}</b>\n<tg-emoji emoji-id=\"5303040337059543238\">🔥</tg-emoji> <b>{label_esc}</b>\n<tg-emoji emoji-id=\"5373342633798167891\">💾</tg-emoji> <b>فرمت:</b> <code>{fmt_upper}</code> ({size_mb:.1} MB)\n\n<tg-emoji emoji-id=\"5258382581375723416\">❗️</tg-emoji> {reason_text}، لینک دانلود مستقیم موقت برای شما ایجاد شد:\n\n🔗 <a href=\"{link_url}\"><b>دانلود مستقیم فایل {fmt_upper} (کلیک کنید)</b></a>\n\n<tg-emoji emoji-id=\"5296482716567495148\">⌛</tg-emoji> <b>اعتبار لینک:</b> {expiry_text}."
        )
    };

    let mut rows = vec![vec![json!({
        "text": if is_en { format!("Direct Download ({fmt_upper} - {size_mb:.1}MB)") } else { format!("دانلود مستقیم ({fmt_upper} - {size_mb:.1}MB)") },
        "icon_custom_emoji_id": "5373342633798167891",
        "url": link_url
    })]];
    if progress.job_id != 0 {
        rows.push(vec![json!({
            "text": if is_en { "Report File Issue" } else { "گزارش مشکل در فایل" },
            "icon_custom_emoji_id": "5258382581375723416",
            "callback_data": format!("rep_err:{}", progress.job_id)
        })]);
    }
    rows.push(vec![json!({
        "text": if is_en { "Main Menu" } else { "منوی اصلی" },
        "icon_custom_emoji_id": "5305757775752620395",
        "callback_data": "p:home"
    })]);
    let keyboard = progress.format_markup(&json!({ "inline_keyboard": rows }));
    let final_msg_text = progress.format_text(&msg_text);

    if let Some(msg_id) = progress.status_msg_id {
        let mut edit_payload = json!({
            "chat_id": chat_id,
            "message_id": msg_id,
            "text": final_msg_text,
            "reply_markup": keyboard
        });
        if !progress.is_bale {
            edit_payload["parse_mode"] = json!("HTML");
        }
        if let Ok(res) = client
            .post(bot_api_url(&progress.api_base, bot_token, "editMessageText"))
            .json(&edit_payload)
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            if res.status().is_success() {
                return (true, None, Some(upload.url), None);
            }
        }
    }

    let mut send_payload = json!({
        "chat_id": chat_id,
        "text": final_msg_text,
        "reply_markup": keyboard
    });
    if !progress.is_bale {
        send_payload["parse_mode"] = json!("HTML");
    }
    match client
        .post(bot_api_url(&progress.api_base, bot_token, "sendMessage"))
        .json(&send_payload)
        .timeout(Duration::from_secs(10))
        .send()
        .await
    {
        Ok(res) => (res.status().is_success(), None, Some(upload.url), None),
        Err(e) => (false, Some(e.to_string()), Some(upload.url), None),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 6. Main Execution Entrypoint
// ─────────────────────────────────────────────────────────────────────────────

struct RunOutcome {
    status: &'static str,
    err_msg: Option<String>,
    file_size: Option<u64>,
    pages_count: usize,
    images_count: usize,
    exit_code: i32,
    temp_link: Option<String>,
    file_id: Option<String>,
}

impl RunOutcome {
    fn failed(
        err_msg: impl Into<String>,
        file_size: Option<u64>,
        pages_count: usize,
        images_count: usize,
    ) -> Self {
        Self {
            status: "failed",
            err_msg: Some(err_msg.into()),
            file_size,
            pages_count,
            images_count,
            exit_code: 1,
            temp_link: None,
            file_id: None,
        }
    }
}

fn build_archive_filename(
    title: &str,
    label: &str,
    chapter_url: &str,
    format: &str,
    filename_format: &str,
) -> String {
    let clean_title: String = SANITIZE_RE
        .replace_all(title, " ")
        .trim()
        .chars()
        .take(80)
        .collect();
    let clean_title = if clean_title.is_empty() {
        "Manga".to_string()
    } else {
        clean_title
    };

    let stripped_label = DATE_TIME_RE.replace(label, "").to_string();
    let mut clean_label: String = SANITIZE_RE
        .replace_all(&stripped_label, " ")
        .trim()
        .chars()
        .take(40)
        .collect();

    // Fallback: If label doesn't contain any digit, extract chapter number from chapter_url
    if !clean_label.chars().any(|c| c.is_ascii_digit()) {
        if let Some(caps) = CH_EXTRACT_RE1.captures(chapter_url) {
            if let Some(m) = caps.get(1) {
                clean_label = format!("Ch. {}", m.as_str());
            }
        } else if let Some(caps) = CH_EXTRACT_RE2.captures(chapter_url) {
            if let Some(m) = caps.get(1) {
                clean_label = format!("Ch. {}", m.as_str());
            }
        }
    }
    if clean_label.is_empty() {
        clean_label = "Chapter".to_string();
    }

    if filename_format == "ch_only" {
        let extracted_num = CH_KEYWORD_NUM_RE
            .captures(&clean_label)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
            .or_else(|| {
                FIRST_NUM_RE
                    .captures(&clean_label)
                    .and_then(|c| c.get(1))
                    .map(|m| m.as_str().to_string())
            })
            .or_else(|| {
                CH_EXTRACT_RE1
                    .captures(chapter_url)
                    .or_else(|| CH_EXTRACT_RE2.captures(chapter_url))
                    .and_then(|c| c.get(1))
                    .map(|m| m.as_str().to_string())
            });

        if let Some(num_str) = extracted_num {
            let mut parts = num_str.splitn(2, '.');
            let raw_int = parts.next().unwrap_or("0");
            let trimmed_int = raw_int.trim_start_matches('0');
            let int_part = if trimmed_int.is_empty() {
                "0"
            } else {
                trimmed_int
            };
            let padded_int = format!("{int_part:0>3}");
            let frac_part = parts
                .next()
                .map(|f| f.trim_end_matches('0'))
                .filter(|f| !f.is_empty());
            return match frac_part {
                Some(frac) => format!("ch{padded_int}-{frac}.{format}"),
                None => format!("ch{padded_int}.{format}"),
            };
        }
        return format!("{clean_label}.{format}");
    }

    // Format: Chapter number first, then manga title (e.g. "Ch. 10 - Solo Leveling.zip")
    format!("{clean_label} - {clean_title}.{format}")
}

async fn run_pipeline(
    args: &Args,
    client: &Client,
    progress: Arc<TelegramProgress>,
    repo_root: &Path,
) -> RunOutcome {
    let title_esc = html_escape(&args.title);
    let label_esc = html_escape(&args.label);

    let Ok(tmp_dir) = tempfile::tempdir() else {
        return RunOutcome::failed("Failed to create temp directory", None, 0, 0);
    };

    let img_dir = tmp_dir.path().join("images");
    let _ = fs::create_dir_all(&img_dir);

    let chapter_url = normalize_chapter_url(&args.chapter_url);
    println!("[AmoDL] Target: {} ({}) - {}", args.title, args.label, chapter_url);

    progress
        .update(
            client,
            if progress.is_en {
                "🔍 Extracting chapter images..."
            } else {
                "🔍 در حال استخراج تصاویر چپتر..."
            },
            10,
            true,
        )
        .await;

    let prefer_worker_pages = should_prefer_worker_pages(&chapter_url);

    let can_use_worker = !args.callback_url.is_empty() && !args.bot_token.is_empty();
    let worker_pages = if prefer_worker_pages && can_use_worker {
        resolve_pages_via_worker(client, &args.callback_url, &args.bot_token, &chapter_url).await
    } else {
        None
    };

    let pages_result = match worker_pages {
        Some(p) => Ok(p),
        None => match get_chapter_page_urls(client, &chapter_url, repo_root).await {
            Err(AppError::CloudflareBlocked(cbe)) if can_use_worker => {
                match resolve_pages_via_worker(client, &args.callback_url, &args.bot_token, &chapter_url).await {
                    Some(p) => Ok(p),
                    None => Err(AppError::CloudflareBlocked(cbe)),
                }
            }
            other => other,
        },
    };

    let pages = match pages_result {
        Ok(p) => p,
        Err(AppError::ChapterLocked(cle)) => {
            let msg = if cle.is_empty() {
                if progress.is_en {
                    "This chapter is locked (requires coins or purchase) and is not free yet.".to_string()
                } else {
                    "این چپتر قفل است (نیاز به سکه یا خرید دارد) و هنوز رایگان نشده است.".to_string()
                }
            } else {
                cle
            };
            eprintln!("[AmoDL] Chapter locked error: {msg}");
            let lock_body = if progress.is_en {
                format!(
                    "<tg-emoji emoji-id=\"5258382581375723416\">❗️</tg-emoji> <b>This chapter is locked:</b>\n\n<tg-emoji emoji-id=\"5237868881267153432\">🔖</tg-emoji> {title_esc}\n<tg-emoji emoji-id=\"5303040337059543238\">🔥</tg-emoji> {label_esc}\n\n{}\n<i>It will be downloadable as soon as it unlocks for free on the source.</i>",
                    html_escape(&msg)
                )
            } else {
                format!(
                    "<tg-emoji emoji-id=\"5258382581375723416\">❗️</tg-emoji> <b>این چپتر قفل است:</b>\n\n<tg-emoji emoji-id=\"5237868881267153432\">🔖</tg-emoji> {title_esc}\n<tg-emoji emoji-id=\"5303040337059543238\">🔥</tg-emoji> {label_esc}\n\n{}\n<i>به محض آزادسازی رایگان در سورس، قابل دریافت خواهد بود.</i>",
                    html_escape(&msg)
                )
            };
            progress.send_error(client, &lock_body).await;
            return RunOutcome::failed(msg, None, 0, 0);
        }
        Err(AppError::CloudflareBlocked(cbe)) => {
            eprintln!("[AmoDL] Cloudflare blocked error: {cbe}");
            let cf_body = if progress.is_en {
                format!(
                    "<tg-emoji emoji-id=\"5339428493992162714\">🚫</tg-emoji> <b>Source is protected by anti-bot:</b>\n\n<tg-emoji emoji-id=\"5237868881267153432\">🔖</tg-emoji> {title_esc}\n<tg-emoji emoji-id=\"5303040337059543238\">🔥</tg-emoji> {label_esc}\n\n{}\n<i>Automatic download for this source is currently blocked. Please try another source.</i>",
                    html_escape(&cbe)
                )
            } else {
                format!(
                    "<tg-emoji emoji-id=\"5339428493992162714\">🚫</tg-emoji> <b>سورس تحت محافظت ضدربات است:</b>\n\n<tg-emoji emoji-id=\"5237868881267153432\">🔖</tg-emoji> {title_esc}\n<tg-emoji emoji-id=\"5303040337059543238\">🔥</tg-emoji> {label_esc}\n\n{}\n<i>دانلود خودکار این سورس مسدود است. لطفاً از سورس‌های دیگر استفاده فرمایید.</i>",
                    html_escape(&cbe)
                )
            };
            progress.send_error(client, &cf_body).await;
            return RunOutcome::failed(cbe, None, 0, 0);
        }
        Err(AppError::Other(e)) => {
            eprintln!("[AmoDL] Extraction error: {e}");
            let err_header = if progress.is_en {
                "Unexpected download processing error:"
            } else {
                "خطای غیرمنتظره در پردازش دانلود:"
            };
            progress
                .send_error(
                    client,
                    &format!(
                        "<tg-emoji emoji-id=\"5258382581375723416\">❗️</tg-emoji> <b>{err_header}</b>\n<code>{}</code>\n\n<tg-emoji emoji-id=\"5237868881267153432\">🔖</tg-emoji> {title_esc}\n<tg-emoji emoji-id=\"5303040337059543238\">🔥</tg-emoji> {label_esc}",
                        html_escape(&e.chars().take(200).collect::<String>())
                    ),
                )
                .await;
            return RunOutcome::failed(e, None, 0, 0);
        }
    };

    let pages_count = pages.len();
    println!("[AmoDL] Discovered {pages_count} pages");
    if pages_count < 1 {
        let msg = if progress.is_en {
            "No images were found on this chapter page (the chapter may be empty or unsupported)."
                .to_string()
        } else {
            "هیچ تصویری در صفحه این چپتر یافت نشد (ممکن است چپتر خالی باشد یا ساختار صفحه تغییر کرده باشد)."
                .to_string()
        };
        eprintln!("[AmoDL] Error: {msg}");
        progress
            .send_error(
                client,
                &format!("<tg-emoji emoji-id=\"5258382581375723416\">❗️</tg-emoji> <b>خطا در دریافت صفحات:</b> {msg}\n\n<tg-emoji emoji-id=\"5237868881267153432\">🔖</tg-emoji> {title_esc}\n<tg-emoji emoji-id=\"5303040337059543238\">🔥</tg-emoji> {label_esc}"),
            )
            .await;
        return RunOutcome::failed(msg, None, pages_count, 0);
    }

    let proxy_cfg = build_worker_proxy_config(&args.callback_url, &args.bot_token);
    let mut images = download_all_images(
        pages,
        &chapter_url,
        &img_dir,
        Arc::clone(&progress),
        client,
        proxy_cfg.as_ref(),
    )
    .await;
    let images_count = images.len();
    println!("[AmoDL] Downloaded {images_count}/{pages_count} images");

    if images_count < 1 || (images_count as f64) < (pages_count as f64) * 0.5 {
        let msg = if progress.is_en {
            format!("Retrieved too few or invalid pages ({images_count} of {pages_count}).")
        } else {
            format!("تعداد صفحات دریافت شده ({images_count} از {pages_count}) بسیار کم یا نامعتبر است.")
        };
        eprintln!("[AmoDL] Error: {msg}");
        let err_header = if progress.is_en { "Image download error:" } else { "خطا در دانلود تصاویر:" };
        progress
            .send_error(
                client,
                &format!(
                    "<tg-emoji emoji-id=\"5258382581375723416\">❗️</tg-emoji> <b>{err_header}</b> {}\n\n<tg-emoji emoji-id=\"5237868881267153432\">🔖</tg-emoji> {title_esc}\n<tg-emoji emoji-id=\"5303040337059543238\">🔥</tg-emoji> {label_esc}",
                    html_escape(&msg)
                ),
            )
            .await;
        return RunOutcome::failed(msg, None, pages_count, images_count);
    }

    let raw_total_size: u64 = images
        .iter()
        .filter_map(|p| fs::metadata(p).ok().map(|m| m.len()))
        .sum();

    if raw_total_size > 49 * 1024 * 1024 {
        progress
            .update(
                client,
                if progress.is_en {
                    "⚡ Optimizing image quality & size (JPEG 90%)..."
                } else {
                    "⚡ بهینه‌سازی کیفیت و حجم تصاویر (JPEG 90%)..."
                },
                82,
                true,
            )
            .await;
        optimize_images_if_needed(&mut images, 90);

        let current_size: u64 = images
            .iter()
            .filter_map(|p| fs::metadata(p).ok().map(|m| m.len()))
            .sum();
        if current_size > 49 * 1024 * 1024 {
            optimize_images_if_needed(&mut images, 82);
        }
    }

    let pkg_stage = if progress.is_en {
        format!("📦 Packaging {} file...", args.format.to_uppercase())
    } else {
        format!("📦 در حال بسته‌بندی فایل {}...", args.format.to_uppercase())
    };
    progress
        .update(client, &pkg_stage, 85, true)
        .await;

    let archive_name = build_archive_filename(
        &args.title,
        &args.label,
        &args.chapter_url,
        &args.format,
        &args.filename_format,
    );
    let archive_path = tmp_dir.path().join(archive_name);

    let final_file_size = match create_archive(&images, &archive_path) {
        Ok(sz) => sz,
        Err(e) => {
            eprintln!("[AmoDL] Archive creation failed: {e}");
            return RunOutcome::failed(
                format!("Archive creation error: {e}"),
                None,
                pages_count,
                images_count,
            );
        }
    };
    println!("[AmoDL] Archive created: {final_file_size} bytes");

    if final_file_size < 5 * 1024 || images_count < 1 {
        let msg = if progress.is_en {
            format!("Generated archive is incomplete or too small ({final_file_size} bytes) and cannot be sent.")
        } else {
            format!("فایل فشرده حاصله ناقص یا بسیار کوچک ({final_file_size} بایت) است و قابل ارسال نمی‌باشد.")
        };
        let val_header = if progress.is_en { "File validation error:" } else { "خطا در اعتبارسنجی فایل:" };
        progress
            .send_error(
                client,
                &format!(
                    "<tg-emoji emoji-id=\"5258382581375723416\">❗️</tg-emoji> <b>{val_header}</b> {}\n\n<tg-emoji emoji-id=\"5237868881267153432\">🔖</tg-emoji> {title_esc}\n<tg-emoji emoji-id=\"5303040337059543238\">🔥</tg-emoji> {label_esc}",
                    html_escape(&msg)
                ),
            )
            .await;
        return RunOutcome::failed(msg, Some(final_file_size), pages_count, images_count);
    }

    let (success, err, temp_link, file_id) = deliver_to_telegram(
        client,
        &progress,
        &args.bot_token,
        &args.chat_id,
        &archive_path,
        &args.title,
        &args.label,
        &args.format,
        &args.delivery_mode,
        &args.gofile_token,
    )
    .await;

    if success {
        println!("Delivery complete.");
        RunOutcome {
            status: "completed",
            err_msg: None,
            file_size: Some(final_file_size),
            pages_count,
            images_count,
            exit_code: 0,
            temp_link,
            file_id,
        }
    } else {
        let e_msg = err.unwrap_or_else(|| "Delivery to Telegram failed".to_string());
        eprintln!("Delivery failed: {e_msg}");
        let delivery_err = if progress.is_en {
            format!("❌ File delivery error: {e_msg}")
        } else {
            format!("❌ خطا در تحویل فایل: {e_msg}")
        };
        progress.send_error(client, &delivery_err).await;
        RunOutcome::failed(e_msg, Some(final_file_size), pages_count, images_count)
    }
}

fn callback_marker_path_in(dir: &Path, job_id: i64) -> Option<PathBuf> {
    if job_id <= 0 {
        return None;
    }
    Some(dir.join(format!("amodl_cb_sent_{job_id}.marker")))
}

fn write_callback_marker_in(dir: &Path, job_id: i64) -> Option<PathBuf> {
    let path = callback_marker_path_in(dir, job_id)?;
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(&path, b"sent\n").ok()?;
    Some(path)
}

fn write_callback_marker(job_id: i64) {
    let dir = std::env::var_os("AMODL_CALLBACK_MARKER_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let _ = write_callback_marker_in(&dir, job_id);
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    if args.bot_token.is_empty() {
        eprintln!("Error: Missing TELEGRAM_BOT_TOKEN");
        std::process::exit(1);
    }

    let numeric_job_id = args.job_id.parse::<i64>().unwrap_or(0);
    let repo_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    let start_time = Instant::now();
    let progress = Arc::new(
        TelegramProgress::new(
            args.bot_token.clone(),
            args.chat_id.clone(),
            &args.status_msg_id,
            args.title.clone(),
            args.label.clone(),
            &args.format,
            numeric_job_id,
            &args.lang,
        )
        .with_api_base(args.api_base.clone()),
    );

    let client = Client::builder()
        .pool_max_idle_per_host(40)
        .pool_idle_timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(10))
        .tcp_nodelay(true)
        .timeout(Duration::from_secs(30))
        .build()
        .expect("Failed to build HTTP client");

    if args.resolve_manga {
        let payload = match resolve_mangahub_series(&client, &args.chapter_url).await {
            Ok(result) => serde_json::json!({
                "chat_id": args.chat_id,
                "status_msg_id": args.status_msg_id,
                "manga_url": args.chapter_url,
                "result": result,
            }),
            Err(e) => serde_json::json!({
                "chat_id": args.chat_id,
                "status_msg_id": args.status_msg_id,
                "manga_url": args.chapter_url,
                "error": format!("{e}"),
            }),
        };
        if !args.callback_url.is_empty() {
            let _ = client
                .post(&args.callback_url)
                .header("Authorization", format!("Bearer {}", args.bot_token))
                .json(&payload)
                .send()
                .await;
        } else {
            println!("{payload}");
        }
        return;
    }

    let outcome = run_pipeline(&args, &client, Arc::clone(&progress), &repo_root).await;

    if !args.callback_url.is_empty() {
        let duration = start_time.elapsed().as_secs_f64();
        let payload = if outcome.status == "failed" {
            let final_log = build_final_log(
                numeric_job_id,
                &args.chat_id,
                &args.title,
                &args.label,
                &args.chapter_url,
                &args.format,
                &args.delivery_mode,
                outcome.status,
                duration,
                outcome.pages_count,
                outcome.images_count,
                outcome.file_size,
                outcome.err_msg.as_deref(),
                None,
            );
            json!({
                "job_id": numeric_job_id,
                "status": "failed",
                "error_msg": outcome.err_msg,
                "error_log": final_log,
                "file_size": outcome.file_size,
            })
        } else {
            json!({
                "job_id": numeric_job_id,
                "status": "completed",
                "file_size": outcome.file_size,
                "temp_link": outcome.temp_link,
                "file_id": outcome.file_id,
                "archive_format": args.format,
                "filename_format": args.filename_format,
            })
        };

        match client
            .post(&args.callback_url)
            .header("X-Callback-Secret", &args.bot_token)
            .header("Authorization", format!("Bearer {}", args.bot_token))
            .json(&payload)
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(res) if res.status().is_success() => {
                write_callback_marker(numeric_job_id);
            }
            Ok(res) => {
                eprintln!("Callback HTTP error: {}", res.status());
            }
            Err(cb_err) => {
                eprintln!("Callback send error: {cb_err}");
            }
        }
    }

    std::process::exit(outcome.exit_code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cloudflare_waf_block_detection() {
        let block_html = r#"
            <!DOCTYPE html><html><head>
            <title>Attention Required! | Cloudflare</title>
            </head><body>
            <div id="cf-error-details">
            <h1>Sorry, you have been blocked</h1>
            <p>Why have I been blocked?</p>
            </div></body></html>
        "#;
        assert!(is_cloudflare_challenge(block_html));
    }

    #[test]
    fn test_ts_reader_extraction_and_lock() {
        let html = r#"<script>ts_reader.run({"protected":false,"sources":[{"images":["https://cdn.example.com/1.jpg","/2.png","https://cdn.example.com/banner.jpg"]}]});</script>"#;
        let pages = extract_ts_reader_pages(html, "https://example.com/manga/ch-1").unwrap();
        assert_eq!(
            pages,
            vec![
                "https://cdn.example.com/1.jpg",
                "https://example.com/2.png"
            ]
        );

        let locked_html = r#"<script>ts_reader.run({"protected":true});</script>"#;
        assert!(matches!(
            extract_ts_reader_pages(locked_html, ""),
            Err(AppError::ChapterLocked(_))
        ));
    }

    #[test]
    fn test_lagoonscans_manifest_and_ts_reader() {
        let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let manifests = load_manifests(repo_root);
        let m = find_matching_manifest(&manifests, "https://lagoonscans.com/rise-of-the-limitless-necromancer-chapter-51/");
        assert!(m.is_some(), "lagoonscans manifest should be found");
        assert_eq!(m.unwrap()["id"], "lagoonscans.com");

        let sample_html = r#"<div id="readerarea"></div><script>ts_reader.run({"post_id":77194,"sources":[{"source":"Server 1","images":["https:\/\/lagoonscans.com\/wp-content\/uploads\/2026\/11\/01-266.webp","https:\/\/lagoonscans.com\/wp-content\/uploads\/2026\/11\/02-266.webp"]}]});</script>"#;
        let pages = extract_ts_reader_pages(sample_html, "https://lagoonscans.com/rise-of-the-limitless-necromancer-chapter-51/").unwrap();
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0], "https://lagoonscans.com/wp-content/uploads/2026/11/01-266.webp");
        assert_eq!(pages[1], "https://lagoonscans.com/wp-content/uploads/2026/11/02-266.webp");
    }

    #[test]
    fn test_ezmanga_and_toonz_manifests() {
        let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let manifests = load_manifests(repo_root);
        let ez = find_matching_manifest(&manifests, "https://ezmanga.org/series/roxana-the-way-to-protect-the-female-leads-older-brother/chapter-1");
        assert!(ez.is_some(), "ezmanga manifest should match");
        assert_eq!(ez.unwrap()["id"], "ezmanga.org");

        let toonz = find_matching_manifest(&manifests, "https://toonz.to/manhwa/peerless-madam-healer/chapter/28");
        assert!(toonz.is_some(), "toonz manifest should match");
        assert_eq!(toonz.unwrap()["id"], "toonz.to");
    }

    #[test]
    fn test_kuaikan_comic_extraction_and_lock() {
        let free_html = r#"<script>window.__NUXT__=(function(a,b,c,d){return {data:[{status:200,comicInfo:{locked:a},res:{data:{comic_info:{comic_images:[{url:b,url1280:c},{url:d}]}}}}]}}(false,"https:\u002F\u002Ftn1.kkmh.com\u002Fp1-w640.jpg","https:\u002F\u002Ftn1.kkmh.com\u002Fp1-w1280.jpg","https:\u002F\u002Ftn1.kkmh.com\u002Fp2-w640.jpg"));</script>"#;
        let pages = parse_kuaikan_comic_html(free_html).unwrap();
        assert_eq!(
            pages,
            vec![
                "https://tn1.kkmh.com/p1-w1280.jpg",
                "https://tn1.kkmh.com/p2-w640.jpg"
            ]
        );

        let locked_html = r#"<script>window.__NUXT__=(function(a,b){return {data:[{status:b,comicInfo:{locked:a}}]}}(true,10103));</script>"#;
        assert!(matches!(
            parse_kuaikan_comic_html(locked_html),
            Err(AppError::ChapterLocked(_))
        ));

        if let Ok(real_free) = std::fs::read_to_string("/tmp/kuaikan_comic.html") {
            let real_pages = parse_kuaikan_comic_html(&real_free).unwrap();
            assert_eq!(real_pages.len(), 22);
            assert!(real_pages[0].contains("w1280"));
        }
        if let Ok(real_locked) = std::fs::read_to_string("/tmp/kuaikan_locked.html") {
            assert!(matches!(
                parse_kuaikan_comic_html(&real_locked),
                Err(AppError::ChapterLocked(_))
            ));
        }
    }

    #[test]
    fn test_detect_image_ext() {
        assert_eq!(detect_image_ext(b"\xff\xd8\xff\xe0\x00\x10JFIF"), Some(".jpg"));
        assert_eq!(detect_image_ext(b"\x89PNG\r\n\x1a\n"), Some(".png"));
        assert_eq!(detect_image_ext(b"RIFF\x00\x00\x00\x00WEBPVP8 "), Some(".webp"));
        assert_eq!(detect_image_ext(b"\x00\x00\x00\x1cftypavif\x00\x00"), Some(".avif"));
    }

    #[tokio::test]
    async fn test_extract_hipmh_pages_live() {
        let tmp = tempfile::tempdir().unwrap();
        let url = "https://reader.hipmh.top/chapter/bToxMDkzOC1jOjE4MDA4Nw-MTA5Mzg6MTI2LjAw";
        let pages = extract_hipmh_pages(url, tmp.path()).await;
        assert_eq!(pages.len(), 164);
        match &pages[0] {
            PageItem::Single(u) => assert!(u.starts_with("https://hip-cf-1.s3imgs.top/")),
            _ => panic!("Expected PageItem::Single"),
        }
    }

    #[tokio::test]
    async fn test_mgeko_chapter_resolution_live() {
        let client = Client::new();
        let tmp = tempfile::tempdir().unwrap();
        let fake_url = "https://www.mgeko.cc/manga/yooc-who-let-him-cultivate-immortality/chapter-35";
        let pages = get_chapter_page_urls(&client, fake_url, tmp.path()).await.unwrap();
        assert!(pages.len() >= 20, "Expected at least 20 pages from mgeko chapter 35, got {}", pages.len());
    }

    #[test]
    fn test_extract_valir_or_rsc_pages_nextjs() {
        let sample_html = r#"
            <script>:HL["/uploads/series/sample/001/cover-thumb.webp","image"]</script>
            <script>:HL["/uploads/series/sample/001/p-page1.webp","image"]</script>
            <script>:HL["/uploads/series/sample/001/p-page2.webp","image"]</script>
            <script>:HL["/uploads/series/sample/001/s-slice1.webp","image"]</script>
        "#;
        let pages = extract_valir_or_rsc_pages(sample_html, "https://example.com/chapter/1");
        assert_eq!(
            pages,
            vec![
                "https://example.com/uploads/series/sample/001/p-page1.webp",
                "https://example.com/uploads/series/sample/001/p-page2.webp",
            ]
        );

        if let Ok(kayn_html) = std::fs::read_to_string("/tmp/audit_dump/source-audit-results/kayn.html") {
            let kayn_pages = extract_valir_or_rsc_pages(&kayn_html, "https://kaynscans.com/series/comic/the-chaebol-familys-genius-monster/chapter/30");
            assert_eq!(kayn_pages.len(), 15);
            assert!(kayn_pages[0].contains("p-1fdac3fe-94ad-4c6a-a524-db9d5d7690a2.webp"));
        }

        if let Ok(elftoon_html) = std::fs::read_to_string("/tmp/audit_dump/source-audit-results/elftoon.html") {
            let elftoon_pages = extract_valir_or_rsc_pages(&elftoon_html, "https://elftoon.net/series/who-let-him-cultivate-immortality/chapter/31");
            assert_eq!(elftoon_pages.len(), 14);
            assert!(elftoon_pages[0].contains("p-067ebcef-f168-4757-9953-cda7cf71196e.webp"));
        }

        if let Ok(diva_html) = std::fs::read_to_string("/tmp/diva_test/impersonate-results/diva_ch13.html") {
            let diva_pages = extract_valir_or_rsc_pages(&diva_html, "https://divascans.org/series/comic/supercritical-hell/chapter/13");
            assert_eq!(diva_pages.len(), 10);
            assert!(diva_pages[0].contains("p-f3dbd655-8c7d-4528-bb3d-3e0703128056.webp"));
        }
    }

    #[test]
    fn test_kayn_locked_chapter_detection() {
        if let Ok(html) = std::fs::read_to_string("/tmp/kayn_test/impersonate-results/kayn_ch67.html") {
            assert!(LOCK_RE.is_match(&html));
            assert!(html.contains(r#""isRedacted":true"#) || html.contains(r#"\"isRedacted\":true"#));
            let valir_pages = extract_valir_or_rsc_pages(&html, "https://kaynscans.com/series/comic/the-strongest-level-0-completely-unrivaled-with-analysis-skills/chapter/67");
            assert_eq!(valir_pages.len(), 0);
        }
    }

    #[test]
    fn test_resolve_url_empty() {
        assert_eq!(resolve_url("https://kaynscans.com", ""), "");
        assert_eq!(resolve_url("https://kaynscans.com", "   "), "");
        assert_eq!(resolve_url("https://kaynscans.com", "/image.jpg"), "https://kaynscans.com/image.jpg");
    }

    #[tokio::test]
    async fn test_divascans_download_live() {
        let tmp = tempfile::tempdir().unwrap();
        let html = std::fs::read_to_string("/tmp/diva_test/impersonate-results/diva_ch13.html").unwrap();
        let pages: Vec<String> = extract_valir_or_rsc_pages(&html, "https://divascans.org/series/comic/supercritical-hell/chapter/13");
        assert_eq!(pages.len(), 10);
        let items: Vec<PageItem> = pages.into_iter().map(PageItem::Single).collect();
        let files = download_all_images_cffi(&items[..2], "https://divascans.org/", tmp.path()).await;
        assert_eq!(files.len(), 2);
        assert!(files[0].exists());
        assert!(std::fs::metadata(&files[0]).unwrap().len() > 10000);
    }

    #[tokio::test]
    async fn test_extract_naver_pages_live() {
        let client = Client::new();
        let tmp = tempfile::tempdir().unwrap();

        // 1. Desktop detail URL
        let desktop_url = "https://comic.naver.com/webtoon/detail?titleId=758037&no=1";
        let pages1 = get_chapter_page_urls(&client, desktop_url, tmp.path()).await.unwrap();
        assert!(pages1.len() >= 20, "Expected at least 20 pages from Naver desktop ch 1, got {}", pages1.len());

        // 2. Mobile detail URL
        let mobile_url = "https://m.comic.naver.com/webtoon/detail?titleId=758037&no=2";
        let pages2 = get_chapter_page_urls(&client, mobile_url, tmp.path()).await.unwrap();
        assert!(pages2.len() >= 20, "Expected at least 20 pages from Naver mobile ch 2, got {}", pages2.len());

        // 3. Detail URL with extra query params
        let param_url = "https://comic.naver.com/webtoon/detail?titleId=758037&no=1&week=mon&page=1";
        let pages3 = get_chapter_page_urls(&client, param_url, tmp.path()).await.unwrap();
        assert_eq!(pages1.len(), pages3.len(), "Expected same page count with extra query params");

        // 4. Series list URL fallback (no "no=" specified -> resolves to latest chapter)
        let list_url = "https://comic.naver.com/webtoon/list?titleId=758037";
        let pages_list = get_chapter_page_urls(&client, list_url, tmp.path()).await.unwrap();
        assert!(pages_list.len() >= 10, "Expected pages from latest episode via list URL fallback");

        // 5. Locked preview episode -> returns AppError::ChapterLocked
        let preview_url = "https://comic.naver.com/webtoon/detail?titleId=758037&no=270";
        let res_locked = get_chapter_page_urls(&client, preview_url, tmp.path()).await;
        match res_locked {
            Err(AppError::ChapterLocked(msg)) => assert!(msg.contains("قفل")),
            other => panic!("Expected AppError::ChapterLocked, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_extract_baoziv2_pages_live() {
        let client = Client::new();
        let tmp = tempfile::tempdir().unwrap();
        let baozi_url = "https://www.twbzmg.com/comic/chapter/dingjiqiyunqiaoqiaoxiulianqiannian-yuewenmanhua/0_271.html";
        let pages = get_chapter_page_urls(&client, baozi_url, tmp.path()).await.unwrap();
        assert!(pages.len() >= 10, "Expected at least 10 pages from Baozi/TwManga chapter, got {}", pages.len());
    }

    #[test]
    fn test_normalize_chapter_url() {
        assert_eq!(
            normalize_chapter_url("https://example.com/manga/chapter-1/chapter-1"),
            "https://example.com/manga/chapter-1"
        );
        assert_eq!(
            normalize_chapter_url("https://example.com/manga/chapter-1"),
            "https://example.com/manga/chapter-1"
        );
    }

    #[test]
    fn test_lock_re_detection() {
        let elftoon_locked = r#"
            <h3>Premium Chapter</h3>
            <p>Chapter 48 - 48</p>
            <p>Unlock to continue reading</p>
            <a>Sign in to Unlock</a>
            <p>Unlocking grants permanent access to this chapter</p>
        "#;
        assert!(LOCK_RE.is_match(elftoon_locked));

        let hivetoons_sale_template = r#"
            <script>window.__CONFIG__ = "{{#if isSaleActive}}<span class=\"sale\">{{salePercentage}}% off locked chapters</span>{{/if}}";</script>
        "#;
        let clean = SCRIPT_STYLE_RX.replace_all(hivetoons_sale_template, "");
        assert!(!LOCK_RE.is_match(&clean));
    }

    #[test]
    fn test_hivetoons_reader_image_extraction() {
        let sample_html = r#"
            <div class="reader">
                <img src="https://storage.hivetoon.com/public/upload/series/eleceed/page-0001.webp" data-reader-page-image="true" data-reader-index="0">
                <img src="https://storage.hivetoon.com/public/upload/series/eleceed/page-0002.webp" data-reader-page-image="true" data-reader-index="1">
            </div>
        "#;
        let doc = Html::parse_document(sample_html);
        let sel = Selector::parse("img[data-reader-page-image], [data-reader-page-image] img, img[data-reader-index], [data-reader-index] img").unwrap();
        let urls: Vec<_> = doc.select(&sel).filter_map(|el| el.value().attr("src")).collect();
        assert_eq!(urls.len(), 2);
    }

    #[test]
    fn test_genztoons_uid_extraction() {
        let sample_html = r#"
            <div id="pages">
                <img src="/assets/images/placeholder.svg" uid="65c77e18cf0.avif" class="lazy w-full myImage">
                <img src="/assets/images/placeholder.svg" uid="65c77e1c5d4.avif" class="lazy w-full myImage">
                <img src="/assets/images/placeholder.svg" uid="65c77e1daeb.avif" class="lazy w-full myImage">
            </div>
        "#;
        let doc = Html::parse_document(sample_html);
        let uid_sel = Selector::parse("#pages img[uid], img.myImage[uid], div#pages img[uid]").unwrap();
        let mut urls = Vec::new();
        for el in doc.select(&uid_sel) {
            if let Some(uid) = el.value().attr("uid") {
                urls.push(format!("https://cdn.meowing.org/uploads/{uid}"));
            }
        }
        assert_eq!(urls.len(), 3);
        assert_eq!(urls[0], "https://cdn.meowing.org/uploads/65c77e18cf0.avif");
    }

    #[test]
    fn test_lusterscans_manifest_and_uid_extraction() {
        let manifests = load_manifests(Path::new(env!("CARGO_MANIFEST_DIR")));
        let manifest = find_matching_manifest(
            &manifests,
            "https://lusterscans.com/chapter/65bf381c912-6615f8879d7/",
        )
        .expect("lusterscans-com.pcext.json manifest should load");
        assert_eq!(
            manifest.get("id").and_then(|v| v.as_str()),
            Some("lusterscans.com")
        );

        let sample_html = r#"
            <img src="/assets/images/placeholder.svg?clear=3" count="0" uid="6615f8879d7.avif" class="lazy w-full myImage">
            <img src="/assets/images/placeholder.svg?clear=3" count="1" uid="/6615f8879d8.avif" class="lazy w-full myImage">
        "#;
        let doc = Html::parse_document(sample_html);
        let uid_sel = Selector::parse("#pages img[uid], img.myImage[uid], div#pages img[uid]").unwrap();
        let mut urls = Vec::new();
        for el in doc.select(&uid_sel) {
            if let Some(uid) = el.value().attr("uid") {
                let clean_uid = uid.trim().trim_start_matches('/');
                urls.push(format!("https://cdn.meowing.org/uploads/{clean_uid}"));
            }
        }
        assert_eq!(urls, vec![
            "https://cdn.meowing.org/uploads/6615f8879d7.avif",
            "https://cdn.meowing.org/uploads/6615f8879d8.avif",
        ]);
    }

    #[test]
    fn test_lazy_data_original_src_extraction() {
        let sample_html = r#"
            <div class="chapter-body">
                <img src="https://mg.mgread.io/11140/146/1.jpg" alt="Image 1">
                <img data-original-src="https://mg.mgread.io/11140/146/2.jpg" src="data:image/svg+xml,%3Csvg%3E%3C/svg%3E" alt="Image 2">
                <img data-original-src="https://mg.mgread.io/11140/146/3.jpg" src="data:image/svg+xml,%3Csvg%3E%3C/svg%3E" alt="Image 3">
            </div>
        "#;
        let doc = Html::parse_document(sample_html);
        let sel = Selector::parse("div.chapter-body img").unwrap();
        let mut urls = Vec::new();
        for el in doc.select(&sel) {
            let v = el.value();
            let pick = |a: &str| {
                v.attr(a).filter(|s| !s.trim().starts_with("data:") && !s.trim().is_empty())
            };
            let u = pick("data-original-src")
                .or_else(|| pick("data-original"))
                .or_else(|| pick("data-src"))
                .or_else(|| pick("src"));
            if let Some(u) = u {
                urls.push(u.to_string());
            }
        }
        assert_eq!(urls.len(), 3);
        assert_eq!(urls[0], "https://mg.mgread.io/11140/146/1.jpg");
        assert_eq!(urls[1], "https://mg.mgread.io/11140/146/2.jpg");
        assert_eq!(urls[2], "https://mg.mgread.io/11140/146/3.jpg");
    }

    #[test]
    fn test_extract_cw_pages() {
        // Construct an encrypted cwPages payload: 16 byte key + XOR payload
        let key = b"1234567890123456";
        let json_payload = br#"["https://cdn.example.com/p1.webp","https://cdn.example.com/p2.webp"]"#;
        let mut raw = Vec::new();
        raw.extend_from_slice(key);
        for (i, b) in json_payload.iter().enumerate() {
            raw.push(b ^ key[i % 16]);
        }
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        let b64 = STANDARD.encode(&raw);
        let html = format!(r#"<html><body><script type="text/plain" id="cwPages">{b64}</script><div class="modal" id="lockedChapterModal"><div class="chapter-lock-overlay"></div></div></body></html>"#);

        let pages = extract_cw_pages(&html);
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0], "https://cdn.example.com/p1.webp");
        assert_eq!(pages[1], "https://cdn.example.com/p2.webp");
    }

    #[tokio::test]
    async fn test_download_all_images_cffi_live() {
        let tmp = tempfile::tempdir().unwrap();
        let pages = vec![
            PageItem::Single("https://s3.manhuatop.org/manga_b64a468079ff608f1e478971284e259d/v2/chapter-146/ch-146-img-1.jpg".to_string()),
        ];
        let files = download_all_images_cffi(&pages, "https://manhuatop.org/", tmp.path()).await;
        assert_eq!(files.len(), 1);
        assert!(files[0].exists());
        let meta = std::fs::metadata(&files[0]).unwrap();
        assert!(meta.len() > 1000);
    }

    #[tokio::test]
    async fn test_manhuatop_chapter_extraction_and_download_live() {
        let client = Client::new();
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap();
        let url = "https://manhuatop.org/manhua/please-give-me-the-pacifier/chapter-146/#image-12";
        let pages = get_chapter_page_urls(&client, url, repo_root).await.unwrap();
        assert!(pages.len() >= 50, "Expected at least 50 pages from manhuatop, got {}", pages.len());
        let subset = pages[..2].to_vec();
        let files = download_all_images_cffi(&subset, url, tmp.path()).await;
        assert_eq!(files.len(), 2);
    }

    #[tokio::test]
    async fn test_hivetoons_eleceed_live() {
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap();
        let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap();

        // Test single & batch range chapters: 424, 425, 426
        let test_urls = [
            ("https://hivetoons.org/series/eleceed/chapter-424", 46),
            ("https://hivetoons.org/series/eleceed/chapter-425", 33),
            ("https://hivetoons.org/series/eleceed/chapter-426", 40),
        ];

        for (url, expected_count) in test_urls {
            let pages = get_chapter_page_urls(&client, url, repo_root).await.expect("Failed to get hivetoons pages");
            println!("Hivetoons ({}) pages found: {}", url, pages.len());
            assert_eq!(pages.len(), expected_count);

            let tmp = tempfile::tempdir().unwrap();
            let subset = pages[..2].to_vec();
            let files = download_all_images_cffi(&subset, url, tmp.path()).await;
            println!("Downloaded {} images via cffi for {}", files.len(), url);
            assert_eq!(files.len(), 2);
            for f in &files {
                assert!(f.exists());
                let size = std::fs::metadata(f).unwrap().len();
                assert!(size > 1000);
            }
        }
    }

    #[tokio::test]
    async fn test_check_three_sources_live() {
        let client = Client::new();
        let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap();

        let res1 = get_chapter_page_urls(&client, "https://manhuatop.org/manhua/please-give-me-the-pacifier/chapter-146/#image-12", repo_root).await;
        println!("ManhuaTop: {:?}", res1.as_ref().map(|p| p.len()));

        let res2 = get_chapter_page_urls(&client, "https://rinkocomics.com/chapter/please-give-me-the-pacifier-chapter-146/", repo_root).await;
        println!("RinkoComics: {:?}", res2.as_ref().map(|p| p.len()));

        let res3 = get_chapter_page_urls(&client, "https://mgread.io/manga/please-give-me-the-pacifier/chapter-146/", repo_root).await;
        println!("Mgread: {:?}", res3.as_ref().map(|p| p.len()));
    }

    #[test]
    fn test_archive_naming_format() {
        fn format_name(title: &str, label: &str, url: &str, format: &str) -> String {
            let clean_title: String = SANITIZE_RE
                .replace_all(title, " ")
                .trim()
                .chars()
                .take(80)
                .collect();
            let clean_title = if clean_title.is_empty() { "Manga".to_string() } else { clean_title };

            let stripped_label = DATE_TIME_RE.replace(label, "").to_string();
            let mut clean_label: String = SANITIZE_RE
                .replace_all(&stripped_label, " ")
                .trim()
                .chars()
                .take(40)
                .collect();

            if !clean_label.chars().any(|c| c.is_ascii_digit()) {
                if let Some(caps) = CH_EXTRACT_RE1.captures(url) {
                    if let Some(m) = caps.get(1) {
                        clean_label = format!("Ch. {}", m.as_str());
                    }
                } else if let Some(caps) = CH_EXTRACT_RE2.captures(url) {
                    if let Some(m) = caps.get(1) {
                        clean_label = format!("Ch. {}", m.as_str());
                    }
                }
            }
            if clean_label.is_empty() {
                clean_label = "Chapter".to_string();
            }

            format!("{clean_label} - {clean_title}.{format}")
        }

        // Standard case
        assert_eq!(
            format_name("Solo Leveling", "Chapter 10", "https://example.com/ch-10", "zip"),
            "Chapter 10 - Solo Leveling.zip"
        );

        // Stripping relative date/time
        assert_eq!(
            format_name("Solo Leveling", "Chapter 10 - 2 hours ago", "https://example.com/ch-10", "zip"),
            "Chapter 10 - Solo Leveling.zip"
        );

        // Fallback when label is just "Chapter"
        assert_eq!(
            format_name("Solo Leveling", "Chapter", "https://example.com/series/comic/solo-leveling/chapter/45", "cbz"),
            "Ch. 45 - Solo Leveling.cbz"
        );
    }

    #[test]
    fn test_optimize_images_if_needed() {
        use tempfile::tempdir;
        let dir = tempdir().unwrap();
        let path = dir.path().join("test_page.png");

        // Create an uncompressed RGBA image
        let img = image::RgbaImage::new(100, 100);
        img.save(&path).unwrap();

        let mut files = vec![path.clone()];
        // When <= 49MB, it shouldn't modify
        optimize_images_if_needed(&mut files, 95);
        assert_eq!(files[0], path);
        assert!(files[0].exists());
    }

    #[test]
    fn test_optimize_images_large_and_transparent() {
        use tempfile::tempdir;
        let dir = tempdir().unwrap();
        let path1 = dir.path().join("page_001.png");
        let path2 = dir.path().join("dummy_large.bin");

        // 1. Create a complex RGBA image with gradient + transparent bottom
        let mut img = image::RgbaImage::new(400, 400);
        for y in 0..200 {
            for x in 0..400 {
                img.put_pixel(x, y, image::Rgba([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8, 255]));
            }
        }
        for y in 200..400 {
            for x in 0..400 {
                img.put_pixel(x, y, image::Rgba([0, 0, 0, 0])); // transparent
            }
        }
        img.save(&path1).unwrap();

        // 2. Create sparse file to push total size over 49MB
        let f = std::fs::File::create(&path2).unwrap();
        f.set_len(50 * 1024 * 1024).unwrap();

        let mut files = vec![path1.clone(), path2.clone()];
        optimize_images_if_needed(&mut files, 90);

        // path1 should be converted to .jpg
        assert_eq!(files[0].extension().unwrap(), "jpg");
        assert!(files[0].exists());
        assert!(!path1.exists()); // old png deleted

        // Verify valid JPEG output and transparent area became white
        let converted = image::open(&files[0]).unwrap().to_rgb8();
        let bottom_pixel = converted.get_pixel(200, 300);
        assert_eq!(bottom_pixel.0, [255, 255, 255]); // transparent became white
    }

    #[tokio::test]
    async fn test_acqq_parse_html_and_locked() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};

        // Construct realistic DATA payload spliced at index 1 with 1 junk char ("1a" -> 1 char at loc 1)
        let orig = STANDARD.encode(
            r#"{"chapter":{"canRead":true},"picture":[{"url":"https://manhua.acimg.cn/1.jpg"},{"url":"https://manhua.acimg.cn/2.jpg"}]}"#,
        );
        let mut chars: Vec<char> = orig.chars().collect();
        chars.insert(1, 'Z');
        let spliced: String = chars.into_iter().collect();

        // Mirrors Tencent AC HTML: decoy nonce first, real eval-based nonce second (tried in reverse)
        let html = format!(
            r#"<script>window["no" + "nce"] = '' + '8df758aee2de9d897c73f09e7d109b1a';</script>
               <script>window["n"+"once"] = "" + (+eval("parseInt(3/2)")).toString() + "a00000000000000";</script>
               <script>var DATA = '{spliced}';</script>"#
        );
        let pages = parse_acqq_html(&html).await.unwrap();
        assert_eq!(
            pages,
            vec![
                PageItem::Single("https://manhua.acimg.cn/1.jpg".to_string()),
                PageItem::Single("https://manhua.acimg.cn/2.jpg".to_string()),
            ]
        );

        let locked_orig = STANDARD.encode(
            r#"{"chapter":{"canRead":false,"vipStatus":2},"picture":[{"url":"https://manhua.acimg.cn/a1827afc3b8d37cfd3f7242cc713f5751.jpg"}]}"#,
        );
        let mut lchars: Vec<char> = locked_orig.chars().collect();
        lchars.insert(1, 'Z');
        let lspliced: String = lchars.into_iter().collect();
        let locked_html = format!(
            r#"<script>window["n"+"once"] = "1a00000000000000";</script><script>var DATA = '{lspliced}';</script>"#
        );
        assert!(matches!(
            parse_acqq_html(&locked_html).await,
            Err(AppError::ChapterLocked(_))
        ));
    }

    #[tokio::test]
    #[ignore]
    async fn test_acqq_extract_live() {
        let client = Client::new();
        let tmp = tempfile::tempdir().unwrap();
        let url11 = "https://ac.qq.com/ComicView/index/id/657981/cid/158993";
        let pages11 = get_chapter_page_urls(&client, url11, tmp.path()).await.unwrap();
        assert!(pages11.len() >= 30, "Expected >=30 pages for ch 11, got {}", pages11.len());

        let url12 = "https://ac.qq.com/ComicView/index/id/657981/cid/158994";
        let pages12 = get_chapter_page_urls(&client, url12, tmp.path()).await.unwrap();
        assert!(pages12.len() >= 30, "Expected >=30 pages for ch 12, got {}", pages12.len());

        let PageItem::Single(first_img) = &pages11[0] else {
            panic!("Expected single page URL");
        };
        let bytes = fetch_image_bytes(&client, first_img, url11).await.expect("image fetch");
        assert!(bytes.len() > 1000 && detect_image_ext(&bytes).is_some());
    }

    #[test]
    fn test_magus_parse_free_and_locked() {
        let free_html = r#"<html><body>
            <img src="https://media.magustoon.org/upload/chapter/featured/thumb.jpg" alt="Chapter Cover"/>
            <img src="https://media.magustoon.org/upload/series/gimme-that-pacifier/page-0001.png" data-reader-page-image="true" data-reader-index="0"/>
            <img src="/upload/series/gimme-that-pacifier/page-0002.jpg" data-reader-page-image="true" data-reader-index="1"/>
        </body></html>"#;
        let pages = parse_magus_pages(
            free_html,
            "https://magustoon.org/series/gimme-that-pacifier!/chapter-148",
        )
        .unwrap();
        assert_eq!(
            pages,
            vec![
                PageItem::Single("https://media.magustoon.org/upload/series/gimme-that-pacifier/page-0001.png".to_string()),
                PageItem::Single("https://magustoon.org/upload/series/gimme-that-pacifier/page-0002.jpg".to_string()),
            ]
        );

        let locked_html = r#"<html><body>
            <img src="https://media.magustoon.org/upload/chapter/featured/thumb.jpg" alt="Chapter Cover"/>
            <span>Locked Chapter</span>
            <script>$R[49]={id:21059,isLocked:!0,isAccessible:!1,isLockedByCoins:!0};</script>
        </body></html>"#;
        assert!(matches!(
            parse_magus_pages(locked_html, "https://magustoon.org/series/s/chapter-222"),
            Err(AppError::ChapterLocked(_))
        ));
    }

    #[tokio::test]
    #[ignore]
    async fn test_magus_extract_live() {
        let client = Client::new();
        let tmp = tempfile::tempdir().unwrap();
        let url = "https://magustoon.org/series/gimme-that-pacifier!/chapter-148";
        let pages = get_chapter_page_urls(&client, url, tmp.path()).await.unwrap();
        assert!(pages.len() >= 8, "Expected >=8 pages for ch 148, got {}", pages.len());
        let PageItem::Single(first_img) = &pages[0] else {
            panic!("Expected single page URL");
        };
        let bytes = fetch_image_bytes(&client, first_img, url).await.expect("image fetch");
        assert!(bytes.len() > 1000 && detect_image_ext(&bytes).is_some());
    }

    #[test]
    fn test_mangahub_parse_and_decrypt() {
        let parsed = extract_mangahub_chapter_ref(
            "https://mangahub.io/chapter/hachigatsu-kokonoka-boku-wa-kimi-ni-kuwareru/chapter-49",
        );
        assert_eq!(
            parsed,
            Some(("hachigatsu-kokonoka-boku-wa-kimi-ni-kuwareru".into(), "49".into()))
        );
        let pages = parse_mangahub_pages_json(r#"{"p":"imghub/","i":["1.jpg","2.jpg"]}"#).unwrap();
        assert_eq!(
            pages,
            vec![
                PageItem::Single("https://imgx.mghcdn.com/imghub/1.jpg".into()),
                PageItem::Single("https://imgx.mghcdn.com/imghub/2.jpg".into()),
            ]
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_mangahub_extract_live() {
        let client = Client::new();
        let tmp = tempfile::tempdir().unwrap();
        let url = "https://mangahub.io/chapter/hachigatsu-kokonoka-boku-wa-kimi-ni-kuwareru/chapter-49";
        let pages = get_chapter_page_urls(&client, url, tmp.path()).await.unwrap();
        assert!(pages.len() >= 20, "Expected >=20 pages for ch 49, got {}", pages.len());
        let PageItem::Single(first_img) = &pages[0] else {
            panic!("Expected single page URL");
        };
        let bytes = fetch_image_bytes(&client, first_img, url).await.expect("image fetch");
        assert!(bytes.len() > 1000 && detect_image_ext(&bytes).is_some());
    }

    #[test]
    fn test_new_sources_runner_helpers() {
        for url in [
            "https://lunatoons.org/d-day-romance-chapter-9",
            "https://lunatoons.net/d-day-romance-chapter-9",
            "https://roliascan.com/read/cultivation-chat-group/ch1-415901/",
            "https://stonescape.xyz/series/plaything/ch-1",
            "http://www.rumanhua2.com/OjQucQi/twswhwH.html",
            "https://dumanwu.com/vzyvCyF/vyzvasRF.html",
            "http://dumanwu1.com/vzyvCyF/vyzvasRF.html",
            "https://nyxscans.com/series/the-forgotten-field/chapter-27",
            "https://luacomic.org/series/i-need-to-raise-my-sister-properly/chapter-171",
            "https://mangabuff.ru/manga/bezgranichnyi-volshebnik/1/108",
            "https://aquamanga.io/manga/magic-emperor/chapter-942/",
        ] {
            assert!(should_prefer_worker_pages(url), "expected worker prefer for {url}");
        }
        assert!(!should_prefer_worker_pages("https://example.com/ch-1"));

        assert_eq!(
            normalize_chapter_url("https://www.rumanhua2.com/OjQucQi/twswhwH.html"),
            "http://www.rumanhua2.com/OjQucQi/twswhwH.html"
        );
        assert_eq!(
            normalize_chapter_url("https://dumanwu1.com/vzyvCyF/vyzvasRF.html"),
            "http://dumanwu1.com/vzyvCyF/vyzvasRF.html"
        );
        assert_eq!(
            normalize_chapter_url("https://lunatoons.org/d-day-romance-chapter-9"),
            "https://lunatoons.net/d-day-romance-chapter-9"
        );

        let madarascans_report_modal = r#"<form><option>Locked chapter issue</option></form>"#;
        assert!(!is_clean_html_locked(madarascans_report_modal));
        assert!(LUNATOONS_LOCK_RE.is_match("window.__READER_LOCKED__ = true;"));
        assert!(LUACOMIC_PAID_RE.is_match(r#"{"price":20,"slug":"ch-1"}"#));
        assert!(!LUACOMIC_PAID_RE.is_match(r#"{"price":0,"slug":"ch-1"}"#));

        assert_eq!(
            effective_image_referer("https://media.luacomic.org/file/V4IKlhs/01.jpg", "https://example.com/"),
            "https://luacomic.org/"
        );
        assert_eq!(
            build_worker_proxy_config("https://amodl-telegram-worker.ab0li-4zmmali.workers.dev/api/download-callback", "tok123"),
            Some(WorkerProxyConfig {
                origin: "https://amodl-telegram-worker.ab0li-4zmmali.workers.dev".to_string(),
                bot_token: "tok123".to_string(),
            })
        );
        assert_eq!(build_worker_proxy_config("https://example.com/cb", "   "), None);
    }

    #[test]
    fn test_stonescape_and_roliascan_parsers() {
        let ss_json = serde_json::json!({
            "chapters": [
                {"chapterId": "c1", "chapterNumber": 1, "accessMode": "free", "isFreeNow": true, "locked": false},
                {"chapterId": "c2", "chapterNumber": 2.5, "accessMode": "coins", "isFreeNow": false, "locked": true}
            ]
        });
        assert_eq!(
            extract_stonescape_chapter_from_json(&ss_json, 1.0),
            Some(("c1".to_string(), false))
        );
        assert_eq!(
            extract_stonescape_chapter_from_json(&ss_json, 2.5),
            Some(("c2".to_string(), true))
        );

        assert_eq!(
            extract_roliascan_chapter_id("https://roliascan.com/read/cultivation-chat-group/ch1-415901/", None),
            Some("415901".to_string())
        );
        assert_eq!(
            extract_roliascan_chapter_id("https://roliascan.com/read/x/ch1/", Some(r#"<div data-chapter-id="998877"></div>"#)),
            Some("998877".to_string())
        );
        let rolia_json = serde_json::json!({
            "success": true,
            "images": ["https://roliascan.org/storage/1.webp", "/storage/2.webp"]
        });
        assert_eq!(
            parse_roliascan_pages_json(&rolia_json),
            vec![
                PageItem::Single("https://roliascan.org/storage/1.webp".to_string()),
                PageItem::Single("https://roliascan.com/storage/2.webp".to_string()),
            ]
        );
    }

    #[test]
    fn test_rumanhua_packed_xor_decoder() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        let key = b"smkd95fv"; // KEY_TABLE[1]
        let inner_b64 = STANDARD.encode(r#"["https://img.example/1.jpg","https://img.example/2.jpg"]"#);
        let xored: Vec<u8> = inner_b64
            .as_bytes()
            .iter()
            .enumerate()
            .map(|(i, b)| b ^ key[i % key.len()])
            .collect();
        let token = STANDARD.encode(xored);
        let html = format!(
            r#"<div class="readerContainer" data-id="1"></div>
               <script>eval(function(p,a,c,k,e,d){{return p}}('0 1="{token}";',10,2,'var|__c0rst96'.split('|'),0,{{}}))</script>"#
        );
        assert_eq!(
            parse_rumanhua_pages(&html),
            vec![
                PageItem::Single("https://img.example/1.jpg".to_string()),
                PageItem::Single("https://img.example/2.jpg".to_string()),
            ]
        );
    }

    #[test]
    fn test_qimanga_locked_and_manifest_selector() {
        let manifests = load_manifests(Path::new(env!("CARGO_MANIFEST_DIR")));
        let manifest = find_matching_manifest(
            &manifests,
            "https://qimanga.com/series/me-im-the-strongest-forbidden-spellcaster-in-history/chapter-94",
        )
        .expect("qimanga-com.pcext.json should load");
        assert_eq!(
            manifest.pointer("/pages/image_selector").and_then(|v| v.as_str()),
            Some("img.r-page-img")
        );

        let locked_api = serde_json::json!({
            "price": 50,
            "isFree": false,
            "requiresPurchase": true,
            "images": []
        });
        assert!(matches!(
            parse_pages_api_response(&locked_api, "https://qimanga.com", "images", Some("url")),
            Err(AppError::ChapterLocked(_))
        ));

        let free_api = serde_json::json!({
            "isFree": true,
            "requiresPurchase": false,
            "images": [{"url": "https://media.qimanga.com/p1.webp"}]
        });
        assert_eq!(
            parse_pages_api_response(&free_api, "https://qimanga.com", "images", Some("url")).unwrap(),
            vec![PageItem::Single("https://media.qimanga.com/p1.webp".to_string())]
        );

        assert!(is_clean_html_locked(
            r#"<meta name="description" content="Read Chapter 94. Premium chapter: unlock it with coins.">"#
        ));
    }

    #[test]
    fn test_reimanga_handoff_and_storage_modes() {
        let handoff_html = r#"<script>self.__next_f.push([1,"5:[\"$\",\"$L15\",null,{\"chapter\":{\"mangaId\":104718,\"chapterId\":100176206,\"chapterNumber\":\"44\"},\"readerNonce\":\"AQWgTEST_NONCE\",\"handoffLevel\":\"members\"}]\n"])</script>"#;
        assert_eq!(
            extract_reimanga_handoff(handoff_html),
            Some((104718, 100176206, "AQWgTEST_NONCE".to_string()))
        );

        let sbox_html = r#"<script>self.__next_f.push([1,"5:[{\"images\":[{\"page_number\":2,\"image_url\":\"https://img.reimanga.net/sbox/100176206/sp/2.webp\",\"storage\":\"sbox\"},{\"page_number\":1,\"image_url\":\"https://img.reimanga.net/sbox/100176206/sp/1.webp\",\"storage\":\"sbox\"}]}]"])</script>"#;
        assert_eq!(
            extract_reimanga_images_from_html(sbox_html),
            (
                vec![
                    "https://img.reimanga.net/sbox/100176206/sp/1.webp".to_string(),
                    "https://img.reimanga.net/sbox/100176206/sp/2.webp".to_string(),
                ],
                false,
            )
        );

        let r2_html = r#"<script>self.__next_f.push([1,"5:[{\"images\":[{\"page_number\":1,\"image_url\":\"\",\"storage\":\"r2-pack\"},{\"page_number\":2,\"image_url\":null,\"storage\":\"r2-pack\"}]}]"])</script>"#;
        assert_eq!(extract_reimanga_images_from_html(r2_html), (vec![], true));

        let login_html = r#"<script>self.__next_f.push([1,"5:[\"$\",\"$L15\",null,{\"chapter\":{\"mangaId\":104718,\"chapterId\":100176206},\"readerNonce\":null,\"handoffLevel\":\"members\"}]"])</script>"#;
        assert!(is_reimanga_login_required(login_html));
        assert_eq!(extract_reimanga_handoff(login_html), None);
    }

    #[tokio::test]
    #[ignore]
    async fn test_reimanga_extract_live() {
        let client = Client::new();
        let tmp = tempfile::tempdir().unwrap();
        let sbox_pages = get_chapter_page_urls(
            &client,
            "https://reimanga.net/manga/my-possession-became-a-ghost-story-104718/100176206",
            tmp.path(),
        )
        .await
        .expect("sbox chapter 44 should resolve");
        assert_eq!(sbox_pages.len(), 28);
        println!("[live] reimanga ch44 (sbox): {} pages, first={:?}", sbox_pages.len(), sbox_pages[0]);

        let r2_res = get_chapter_page_urls(
            &client,
            "https://reimanga.net/manga/my-possession-became-a-ghost-story-104718/100229166",
            tmp.path(),
        )
        .await;
        assert!(
            matches!(r2_res, Err(AppError::CloudflareBlocked(_))),
            "expected r2-pack chapter 45 CloudflareBlocked guard notice, got {r2_res:?}"
        );
        println!("[live] reimanga ch45 (r2-pack): {r2_res:?}");
    }

    #[tokio::test]
    #[ignore]
    async fn test_new_sources_extract_live() {
        let client = Client::new();
        let tmp = tempfile::tempdir().unwrap();

        let cases = [
            ("stonescape", "https://stonescape.xyz/series/plaything/ch-1", 10usize),
            ("roliascan", "https://roliascan.com/read/cultivation-chat-group/ch1-415901/", 3),
            ("lunatoons", "https://lunatoons.net/d-day-romance-chapter-9", 3),
            ("rumanhua2", "http://www.rumanhua2.com/OjQucQi/twswhwH.html", 10),
            ("nyxscans", "https://nyxscans.com/series/the-forgotten-field/chapter-27", 10),
            ("luacomic", "https://luacomic.org/series/i-need-to-raise-my-sister-properly/chapter-171", 5),
            ("mangabuff", "https://mangabuff.ru/manga/bezgranichnyi-volshebnik/1/108", 5),
            ("aquamanga", "https://aquamanga.io/manga/magic-emperor/chapter-942/", 3),
            ("madarascans", "https://madarascans.net/the-beginning-after-the-end-chapter-259/", 5),
        ];

        for (name, url, min_pages) in cases {
            let pages = get_chapter_page_urls(&client, url, tmp.path())
                .await
                .unwrap_or_else(|e| panic!("{name} failed: {e:?}"));
            assert!(
                pages.len() >= min_pages,
                "{name} expected >= {min_pages} pages, got {}",
                pages.len()
            );
            let PageItem::Single(first_img) = &pages[0] else {
                panic!("{name} expected Single page");
            };
            println!("[live] {name}: {} pages, first={first_img}", pages.len());
        }

        let locked_res = get_chapter_page_urls(
            &client,
            "https://lunatoons.net/d-day-romance-chapter-12",
            tmp.path(),
        )
        .await;
        assert!(
            matches!(locked_res, Err(AppError::ChapterLocked(_))),
            "expected lunatoons ch 12 locked, got {locked_res:?}"
        );
    }

    #[test]
    fn test_ridibooks_parsing_and_responses() {
        assert_eq!(
            parse_ridibooks_book_id("https://ridibooks.com/books/5078005244"),
            Some("5078005244".to_string())
        );
        assert_eq!(
            parse_ridibooks_book_id("https://ridibooks.com/books/6253000001/view"),
            Some("6253000001".to_string())
        );
        assert_eq!(
            parse_ridibooks_book_id("https://view.ridibooks.com/books/6253000002"),
            Some("6253000002".to_string())
        );
        assert_eq!(
            parse_ridibooks_book_id("https://ridibooks.com/v2/Detail?id=6253000003"),
            Some("6253000003".to_string())
        );
        assert_eq!(parse_ridibooks_book_id("https://account.ridibooks.com/books/123"), None);

        let ok_json = json!({
            "success": true,
            "data": {
                "type": "comic",
                "pages": [
                    { "filename": "__ridi__0.webp", "src": "https://webview-cache.ridibooks.com/6253000001/webtoon/__ridi__0.webp?sig=1" },
                    { "filename": "__ridi__1.webp", "src": "https://webview-cache.ridibooks.com/6253000001/webtoon/__ridi__1.webp?sig=2" },
                    { "filename": "__ridi__1.webp", "src": "https://webview-cache.ridibooks.com/6253000001/webtoon/__ridi__1.webp?sig=2" }
                ]
            }
        });
        let ok_pages = parse_ridibooks_generate_response(&ok_json).unwrap();
        assert_eq!(ok_pages.len(), 2);

        let adult_json = json!({
            "success": false,
            "message": "로그인이 필요합니다.",
            "error": { "code": "NOT_AUTHORIZED" }
        });
        assert!(matches!(
            parse_ridibooks_generate_response(&adult_json),
            Err(AppError::ChapterLocked(_))
        ));

        let paid_json = json!({
            "success": false,
            "message": "잘못된 접근입니다.",
            "error": { "code": "INVALID_ACCESS" }
        });
        assert!(matches!(
            parse_ridibooks_generate_response(&paid_json),
            Err(AppError::ChapterLocked(_))
        ));

        let epub_json = json!({
            "success": true,
            "data": { "spines": ["https://webview-cache-epub.ridibooks.com/5034000158/epub/chapter1.json"] }
        });
        assert!(matches!(
            parse_ridibooks_generate_response(&epub_json),
            Err(AppError::Other(_))
        ));

        let missing_json = json!({
            "success": false,
            "message": "존재하지 않는 책입니다.",
            "error": { "code": "NOT_FOUND" }
        });
        assert!(matches!(
            parse_ridibooks_generate_response(&missing_json),
            Err(AppError::Other(_))
        ));

        assert_eq!(
            effective_image_referer("https://webview-cache.ridibooks.com/6253000001/webtoon/__ridi__0.webp", "https://example.com/"),
            "https://ridibooks.com/"
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_ridibooks_extract_live() {
        let client = Client::new();
        let tmp = tempfile::tempdir().unwrap();

        let free_pages = get_chapter_page_urls(
            &client,
            "https://ridibooks.com/books/6253000001/view",
            tmp.path(),
        )
        .await
        .expect("free ridibooks chapter 6253000001 should resolve");
        assert!(free_pages.len() >= 50, "expected >= 50 pages, got {}", free_pages.len());
        let PageItem::Single(first_img) = &free_pages[0] else {
            panic!("expected Single image URL");
        };
        let img_bytes = fetch_image_bytes(&client, first_img, "https://ridibooks.com/")
            .await
            .expect("ridibooks webp page image should download");
        assert!(img_bytes.len() > 1000 && detect_image_ext(&img_bytes) == Some(".webp"));

        let progress = Arc::new(TelegramProgress::new(
            String::new(),
            String::new(),
            "",
            "오월의 정원에서".to_string(),
            "Chapter 1".to_string(),
            "cbz",
            0,
            "fa",
        ));
        let img_dir = tmp.path().join("imgs");
        fs::create_dir_all(&img_dir).unwrap();
        let downloaded = download_all_images(
            free_pages.clone(),
            "https://ridibooks.com/books/6253000001/view",
            &img_dir,
            progress,
            &client,
            None,
        )
        .await;
        assert_eq!(downloaded.len(), free_pages.len(), "expected all ridibooks pages to download");
        let cbz_path = tmp.path().join("ridibooks_ch1.cbz");
        let cbz_size = create_archive(&downloaded, &cbz_path).expect("cbz archive should build");
        assert!(cbz_size > 1_000_000, "expected valid cbz > 1MB, got {cbz_size}");
        println!(
            "[live] ridibooks free 6253000001: {}/{} pages downloaded, cbz={} bytes",
            downloaded.len(),
            free_pages.len(),
            cbz_size
        );

        let adult_res = get_chapter_page_urls(
            &client,
            "https://ridibooks.com/books/5078005244",
            tmp.path(),
        )
        .await;
        assert!(
            matches!(adult_res, Err(AppError::ChapterLocked(_))),
            "expected 19+ 5078005244 ChapterLocked, got {adult_res:?}"
        );

        let paid_res = get_chapter_page_urls(
            &client,
            "https://ridibooks.com/books/6253000007/view",
            tmp.path(),
        )
        .await;
        assert!(
            matches!(paid_res, Err(AppError::ChapterLocked(_))),
            "expected paid 6253000007 ChapterLocked, got {paid_res:?}"
        );
    }

    #[test]
    fn test_kakao_parsing_and_responses() {
        assert_eq!(
            parse_kakao_path("https://page.kakao.com/content/70655847"),
            Some(("70655847".to_string(), None))
        );
        assert_eq!(
            parse_kakao_path("https://page.kakao.com/content/70655436/viewer/70720985"),
            Some(("70655436".to_string(), Some("70720985".to_string())))
        );
        assert_eq!(
            parse_kakao_path("https://m.page.kakao.com/content/70655436"),
            Some(("70655436".to_string(), None))
        );
        assert_eq!(
            parse_kakao_path("https://page.kakao.com/home?seriesId=70655436"),
            Some(("70655436".to_string(), None))
        );
        assert_eq!(parse_kakao_path("https://accounts.kakao.com/content/123"), None);

        let ok_json = json!({
            "result_code": 0,
            "viewer_data": {
                "type": "ImageViewerData",
                "imageDownloadData": {
                    "files": [
                        { "no": 2, "secureUrl": "https://page-edge.kakao.com/sdownload/resource?k=2" },
                        { "no": 1, "secureUrl": "https://page-edge.kakao.com/sdownload/resource?k=1" },
                        { "no": 3, "secureUrl": "https://page-edge.kakao.com/sdownload/resource?k=2" }
                    ]
                }
            }
        });
        let ok_pages = parse_kakao_viewer_response(&ok_json).unwrap();
        assert_eq!(ok_pages.len(), 2);
        assert!(matches!(&ok_pages[0], PageItem::Single(u) if u.ends_with("k=1")));
        assert!(matches!(&ok_pages[1], PageItem::Single(u) if u.ends_with("k=2")));

        let adult_json = json!({
            "result_code": -208,
            "message": "성인 인증 후 이용할 수 있습니다.",
            "message_key": "api_content_adult_auth_required"
        });
        assert!(matches!(
            parse_kakao_viewer_response(&adult_json),
            Err(AppError::ChapterLocked(_))
        ));

        let paid_json = json!({
            "result_code": -200,
            "message": "구매하지 않은 상품입니다.",
            "message_key": "api_content_not_purchased_item"
        });
        assert!(matches!(
            parse_kakao_viewer_response(&paid_json),
            Err(AppError::ChapterLocked(_))
        ));

        let novel_json = json!({
            "result_code": 0,
            "viewer_data": { "type": "TextViewerData" }
        });
        assert!(matches!(
            parse_kakao_viewer_response(&novel_json),
            Err(AppError::Other(_))
        ));

        let missing_json = json!({
            "result_code": -999,
            "message": "존재하지 않는 콘텐츠입니다."
        });
        assert!(matches!(
            parse_kakao_viewer_response(&missing_json),
            Err(AppError::Other(_))
        ));

        assert_eq!(
            effective_image_referer(
                "https://page-edge.kakao.com/sdownload/resource?kid=1",
                "https://example.com/"
            ),
            "https://page.kakao.com/"
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_kakao_extract_live() {
        let client = Client::new();
        let tmp = tempfile::tempdir().unwrap();

        let free_pages = get_chapter_page_urls(
            &client,
            "https://page.kakao.com/content/70655436/viewer/70720985",
            tmp.path(),
        )
        .await
        .expect("free kakaopage episode 70655436/70720985 should resolve");
        assert!(free_pages.len() >= 100, "expected >= 100 pages, got {}", free_pages.len());
        let PageItem::Single(first_img) = &free_pages[0] else {
            panic!("expected Single image URL");
        };
        let img_bytes = fetch_image_bytes(&client, first_img, "https://page.kakao.com/")
            .await
            .expect("kakaopage page image should download");
        assert!(img_bytes.len() > 1000 && detect_image_ext(&img_bytes).is_some());

        let progress = Arc::new(TelegramProgress::new(
            String::new(),
            String::new(),
            "",
            "러브 커미션.txt".to_string(),
            "Chapter 1".to_string(),
            "cbz",
            0,
            "fa",
        ));
        let img_dir = tmp.path().join("imgs");
        fs::create_dir_all(&img_dir).unwrap();
        let downloaded = download_all_images(
            free_pages.clone(),
            "https://page.kakao.com/content/70655436/viewer/70720985",
            &img_dir,
            progress,
            &client,
            None,
        )
        .await;
        assert_eq!(downloaded.len(), free_pages.len(), "expected all kakaopage pages to download");
        let cbz_path = tmp.path().join("kakaopage_ch1.cbz");
        let cbz_size = create_archive(&downloaded, &cbz_path).expect("cbz archive should build");
        assert!(cbz_size > 1_000_000, "expected valid cbz > 1MB, got {cbz_size}");
        println!(
            "[live] kakaopage free 70655436/70720985: {}/{} pages downloaded, cbz={} bytes",
            downloaded.len(),
            free_pages.len(),
            cbz_size
        );

        let adult_series_res = get_chapter_page_urls(
            &client,
            "https://page.kakao.com/content/70655847",
            tmp.path(),
        )
        .await;
        assert!(
            matches!(adult_series_res, Err(AppError::ChapterLocked(_))),
            "expected 19+ series 70655847 ChapterLocked, got {adult_series_res:?}"
        );

        let adult_ep_res = get_chapter_page_urls(
            &client,
            "https://page.kakao.com/content/70655847/viewer/70706995",
            tmp.path(),
        )
        .await;
        assert!(
            matches!(adult_ep_res, Err(AppError::ChapterLocked(_))),
            "expected 19+ episode 70655847/70706995 ChapterLocked, got {adult_ep_res:?}"
        );

        let paid_res = get_chapter_page_urls(
            &client,
            "https://page.kakao.com/content/70655436/viewer/70720991",
            tmp.path(),
        )
        .await;
        assert!(
            matches!(paid_res, Err(AppError::ChapterLocked(_))),
            "expected paid 70655436/70720991 ChapterLocked, got {paid_res:?}"
        );
    }

    #[test]
    fn test_ninkocomics_parsing_and_responses() {
        assert!(is_ninkocomics_host("ninkocomics.com"));
        assert!(is_ninkocomics_host("www.ninkocomics.com"));
        assert!(!is_ninkocomics_host("evil-ninkocomics.com"));

        let ok_html = r#"<div data-reader data-kind="comic" data-chapter-id="4450"><div data-pages data-pages-url="/reader/chapter/4450/pages/"></div></div>"#;
        assert_eq!(
            parse_ninkocomics_pages_url_from_html(ok_html).unwrap(),
            "https://ninkocomics.com/reader/chapter/4450/pages/"
        );

        let locked_html = r#"<div data-reader data-kind="comic" data-chapter-id="4624"><div data-unlock-box><p>Sign in to unlock this chapter with coins.</p></div></div>"#;
        assert!(matches!(
            parse_ninkocomics_pages_url_from_html(locked_html),
            Err(AppError::ChapterLocked(_))
        ));

        let ok_json = json!({
            "pages": [
                { "id": 1, "url": "/reader/page/tok1/" },
                { "id": 2, "url": "/reader/page/tok2/" },
                { "id": 3, "url": "/reader/page/tok2/" }
            ],
            "ttl": 1800
        });
        let pages = parse_ninkocomics_pages_json(&ok_json).unwrap();
        assert_eq!(pages.len(), 2);
        assert!(matches!(&pages[0], PageItem::Single(u) if u == "https://ninkocomics.com/reader/page/tok1/"));

        let locked_json = json!({ "error": "locked" });
        assert!(matches!(
            parse_ninkocomics_pages_json(&locked_json),
            Err(AppError::ChapterLocked(_))
        ));

        assert_eq!(
            effective_image_referer("https://ninkocomics.com/reader/page/tok1/", "https://example.com/"),
            "https://ninkocomics.com/chapter/"
        );
        assert_eq!(
            effective_image_referer(
                "https://ninkocomics.com/reader/page/tok1/",
                "https://ninkocomics.com/chapter/slug-chapter-22/"
            ),
            "https://ninkocomics.com/chapter/slug-chapter-22/"
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_ninkocomics_extract_live() {
        let client = Client::new();
        let tmp = tempfile::tempdir().unwrap();
        let ch22_url = "https://ninkocomics.com/chapter/i-retired-to-the-countryside-and-national-level-big-shots-wont-leave-me-alone-chapter-22/";
        let ch23_url = "https://ninkocomics.com/chapter/i-retired-to-the-countryside-and-national-level-big-shots-wont-leave-me-alone-chapter-23/";

        let pages = get_chapter_page_urls(&client, ch22_url, tmp.path())
            .await
            .expect("ninkocomics chapter 22 should resolve");
        assert_eq!(pages.len(), 21, "expected 21 pages for chapter 22, got {}", pages.len());

        let progress = Arc::new(TelegramProgress::new(
            String::new(),
            String::new(),
            "",
            "I Retired to the Countryside".to_string(),
            "Chapter 22".to_string(),
            "cbz",
            0,
            "fa",
        ));
        let img_dir = tmp.path().join("imgs");
        fs::create_dir_all(&img_dir).unwrap();
        let downloaded = download_all_images(
            pages.clone(),
            ch22_url,
            &img_dir,
            progress,
            &client,
            None,
        )
        .await;
        assert_eq!(downloaded.len(), pages.len(), "expected all 21 pages to download");
        let first_bytes = fs::read(&downloaded[0]).expect("downloaded first page should be readable");
        assert!(first_bytes.len() > 1000 && detect_image_ext(&first_bytes) == Some(".webp"));

        let cbz_path = tmp.path().join("ninkocomics_ch22.cbz");
        let cbz_size = create_archive(&downloaded, &cbz_path).expect("cbz archive should build");
        assert!(cbz_size > 1_000_000, "expected valid cbz > 1MB, got {cbz_size}");
        println!(
            "[live] ninkocomics ch22: {}/{} pages downloaded, cbz={} bytes",
            downloaded.len(),
            pages.len(),
            cbz_size
        );

        let locked_res = get_chapter_page_urls(&client, ch23_url, tmp.path()).await;
        assert!(
            matches!(locked_res, Err(AppError::ChapterLocked(_))),
            "expected chapter 23 ChapterLocked, got {locked_res:?}"
        );
    }

    #[test]
    fn test_temp_upload_helpers_and_keyboard() {
        assert_eq!(send_document_timeout_secs(7 * 1024 * 1024, false), 60);
        assert_eq!(send_document_timeout_secs(30 * 1024 * 1024, false), 120);
        assert_eq!(send_document_timeout_secs(14 * 1024 * 1024, true), 35);
        assert_eq!(send_document_timeout_secs(30 * 1024 * 1024, true), 45);
        assert!(is_retryable_bot_upload_error(500, Some(500), true));
        assert!(is_retryable_bot_upload_error(200, Some(500), true));
        assert!(is_retryable_bot_upload_error(429, Some(429), true));
        assert!(is_retryable_bot_upload_error(502, None, true));
        assert!(!is_retryable_bot_upload_error(504, None, true));
        assert!(is_retryable_bot_upload_error(504, None, false));
        assert!(!is_retryable_bot_upload_error(400, Some(400), true));
        assert!(!is_retryable_bot_upload_error(413, Some(413), true));
        assert_eq!(
            fallback_delivery_reason(true, false, true),
            "Due to a Telegram direct upload error or timeout"
        );
        assert_eq!(
            fallback_delivery_reason(false, false, false),
            "طبق تنظیمات تحویل مستقیم"
        );
        assert_eq!(
            fallback_delivery_reason(true, true, true),
            "Due to large file size (over 50 MB)"
        );

        assert_eq!(
            temp_upload_filename(Path::new("/tmp/Ch. 10 - Solo Leveling.cbz")),
            "Ch. 10 - Solo Leveling.zip"
        );
        assert_eq!(
            temp_upload_filename(Path::new("/tmp/Ch. 10 - Solo Leveling.zip")),
            "Ch. 10 - Solo Leveling.zip"
        );
        assert_eq!(temp_upload_filename(Path::new("")), "archive.zip");

        assert_eq!(
            parse_valid_http_url("  https://gofile.io/d/AbC123  ", &["gofile.io"]),
            Some("https://gofile.io/d/AbC123".to_string())
        );
        assert_eq!(
            parse_valid_http_url("https://evil.example/d/AbC123", &["gofile.io"]),
            None
        );
        assert_eq!(
            parse_valid_http_url("javascript:alert(1)", &["gofile.io"]),
            None
        );

        assert_eq!(
            normalize_tmpfiles_dl_url("http://tmpfiles.org/12345/ch1.zip"),
            Some("https://tmpfiles.org/dl/12345/ch1.zip".to_string())
        );
        assert_eq!(
            normalize_tmpfiles_dl_url("https://tmpfiles.org/dl/12345/ch1.zip"),
            Some("https://tmpfiles.org/dl/12345/ch1.zip".to_string())
        );
        assert_eq!(
            normalize_tmpfiles_dl_url("https://not-tmpfiles.org/12345/ch1.zip"),
            None
        );

        let gofile_ok = json!({
            "status": "ok",
            "data": {
                "downloadPage": "https://gofile.io/d/x7k2p9Qm",
                "parentFolderCode": "x7k2p9Qm"
            }
        });
        assert_eq!(
            parse_gofile_upload_response(&gofile_ok),
            Some("https://gofile.io/d/x7k2p9Qm".to_string())
        );

        let gofile_folder_only = json!({
            "status": "ok",
            "data": { "parentFolderCode": "z9a8b7" }
        });
        assert_eq!(
            parse_gofile_upload_response(&gofile_folder_only),
            Some("https://gofile.io/d/z9a8b7".to_string())
        );

        let gofile_err = json!({ "status": "error-notFound", "data": {} });
        assert_eq!(parse_gofile_upload_response(&gofile_err), None);

        let kb_job = build_send_document_keyboard(42, false, true, None);
        let rows = kb_job["inline_keyboard"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0][0]["callback_data"], "dl_link:42");
        assert_eq!(rows[1][0]["callback_data"], "rep_err:42");
        assert_eq!(rows[2][0]["callback_data"], "p:home");

        let kb_cleaned = build_send_document_keyboard(42, false, false, None);
        assert_eq!(kb_cleaned["inline_keyboard"].as_array().unwrap().len(), 2);

        let kb_manual = build_send_document_keyboard(0, true, false, Some("https://gofile.io/d/abc"));
        let manual_rows = kb_manual["inline_keyboard"].as_array().unwrap();
        assert_eq!(manual_rows.len(), 2);
        assert_eq!(manual_rows[0][0]["url"], "https://gofile.io/d/abc");

        let kb_job_direct =
            build_send_document_keyboard(42, false, false, Some("https://gofile.io/d/abc"));
        let direct_rows = kb_job_direct["inline_keyboard"].as_array().unwrap();
        assert_eq!(direct_rows.len(), 3);
        assert_eq!(direct_rows[0][0]["url"], "https://gofile.io/d/abc");
        assert!(direct_rows[0][0].get("callback_data").is_none());
        assert_eq!(direct_rows[1][0]["callback_data"], "rep_err:42");
        assert_eq!(direct_rows[2][0]["callback_data"], "p:home");
    }

    #[test]
    fn test_godamh_meta_decryption_and_cdn() {
        assert!(is_godamh_host("godamh.com"));
        assert!(is_godamh_host("www.godamh.com"));
        assert!(!is_godamh_host("baozimh.org"));

        let html = r#"
            <div id="chapterContent"
                 data-ms="29298"
                 data-cs="1385944"
                 data-mid="29298"
                 data-api-host="https://v2.apikk.top/">
            </div>
        "#;
        assert_eq!(
            parse_godamh_chapter_meta(html),
            Some((
                "29298".to_string(),
                "1385944".to_string(),
                "https://v2.apikk.top".to_string()
            ))
        );

        let html_ms_fallback = r#"<div data-ms="77" data-cs="999"></div>"#;
        assert_eq!(
            parse_godamh_chapter_meta(html_ms_fallback),
            Some((
                "77".to_string(),
                "999".to_string(),
                "https://v2.apikk.top".to_string()
            ))
        );

        // Build a valid J7r...nQ encrypted payload matching chapter-decoder.js / baozi.rs
        let items_json = r#"[{"url":"/hp/test/1.webp","order":2},{"url":"/hp/test/0.webp","order":1}]"#;
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        let b64 = STANDARD.encode(items_json.as_bytes()).trim_end_matches('=').to_string();
        const SRC: &[u8] = b"_-9876543210abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
        const DST: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut rev_lut = [b'?'; 256];
        for (&s, &d) in SRC.iter().zip(DST.iter()) {
            rev_lut[d as usize] = s;
        }
        let mut payload = Vec::with_capacity(b64.len());
        for (idx, chunk) in b64.as_bytes().chunks(7).enumerate() {
            if idx % 2 == 1 {
                for &b in chunk.iter().rev() {
                    payload.push(rev_lut[b as usize]);
                }
            } else {
                for &b in chunk.iter() {
                    payload.push(rev_lut[b as usize]);
                }
            }
        }
        let payload_str = String::from_utf8(payload).unwrap();
        let n = payload_str.len();
        let chunk_count = n / 3;
        let pos_kd = (n + 1) / 3;
        let part_c = &payload_str[..chunk_count];
        let part_a = &payload_str[chunk_count..chunk_count + pos_kd];
        let part_b = &payload_str[chunk_count + pos_kd..];
        let enc = format!("J7r{part_a}kD{part_b}W4s{part_c}nQ");

        let api_json = json!({
            "status": true,
            "data": {
                "info": {
                    "images": {
                        "line": 2,
                        "images": enc
                    }
                }
            }
        });
        let (urls, line) = parse_godamh_getinfo_json(&api_json).unwrap();
        assert_eq!(line, Some(2));
        assert_eq!(urls, vec!["/hp/test/0.webp", "/hp/test/1.webp"]);

        // Rejects non-ASCII without panicking
        let hostile = format!("J7r{}nQ", "é".repeat(40));
        assert_eq!(decode_godamh_images_encrypted(&hostile), None);

        // Plain array fallback
        let plain_json = json!({
            "data": {
                "info": {
                    "images": {
                        "line": 1,
                        "images": [
                            {"url": "/hp/a/2.webp", "order": 2},
                            {"url": "/hp/a/1.webp", "order": 1}
                        ]
                    }
                }
            }
        });
        let (plain_urls, plain_line) = parse_godamh_getinfo_json(&plain_json).unwrap();
        assert_eq!(plain_line, Some(1));
        assert_eq!(plain_urls, vec!["/hp/a/1.webp", "/hp/a/2.webp"]);

        assert_eq!(godamh_cdn_candidates(Some(2))[0], "https://c-nd2-1.6wm.top");
        assert_eq!(godamh_cdn_candidates(Some(1))[0], "https://c-nd3-1.6wm.top");
        assert_eq!(
            effective_image_referer("https://c-nd2-1.6wm.top/hp/a/1.webp", "https://example.com/"),
            "https://godamh.com/"
        );
    }

    #[test]
    fn test_flamecomics_page_extraction() {
        assert!(is_flamecomics_host("flamecomics.xyz"));
        assert!(is_flamecomics_host("www.flamecomics.xyz"));
        assert!(!is_flamecomics_host("example.com"));

        let html_imgs = r#"
            <html><body>
                <img src="https://cdn.flamecomics.xyz/uploads/images/series/83/thumbnail.png?1770648760" />
                <img src="https://cdn.flamecomics.xyz/uploads/images/series/83/cb828c9c476cc72d/TNE-182-00.jpg?1796654848" />
                <img src="https://cdn.flamecomics.xyz/uploads/images/series/83/cb828c9c476cc72d/TNE-182-01.jpg?1796654848" />
            </body></html>
        "#;
        let pages = parse_flamecomics_pages_from_html(
            html_imgs,
            "https://flamecomics.xyz/series/83/cb828c9c476cc72d",
        );
        assert_eq!(
            pages,
            vec![
                PageItem::Single("https://cdn.flamecomics.xyz/uploads/images/series/83/cb828c9c476cc72d/TNE-182-00.jpg?1796654848".to_string()),
                PageItem::Single("https://cdn.flamecomics.xyz/uploads/images/series/83/cb828c9c476cc72d/TNE-182-01.jpg?1796654848".to_string()),
            ]
        );

        // Also ensure extract_valir_or_rsc_pages does not strip CDN hosts from absolute series URLs
        let rsc_pages = extract_valir_or_rsc_pages(
            html_imgs,
            "https://flamecomics.xyz/series/83/cb828c9c476cc72d",
        );
        assert_eq!(
            rsc_pages,
            vec![
                "https://cdn.flamecomics.xyz/uploads/images/series/83/cb828c9c476cc72d/TNE-182-00.jpg?1796654848",
                "https://cdn.flamecomics.xyz/uploads/images/series/83/cb828c9c476cc72d/TNE-182-01.jpg?1796654848",
            ]
        );

        // __NEXT_DATA__ fallback when <img> tags are absent
        let html_next = r#"
            <html><head>
            <script id="__NEXT_DATA__" type="application/json">
            {"props":{"pageProps":{"chapter":{"series_id":83,"token":"cb828c9c476cc72d","images":{"10":{"name":"TNE-182-10.jpg"},"0":{"name":"TNE-182-00.jpg"},"2":{"name":"TNE-182-02.jpg"}}}}}}
            </script>
            </head><body></body></html>
        "#;
        let next_pages = parse_flamecomics_pages_from_html(
            html_next,
            "https://flamecomics.xyz/series/83/cb828c9c476cc72d",
        );
        assert_eq!(
            next_pages,
            vec![
                PageItem::Single("https://cdn.flamecomics.xyz/uploads/images/series/83/cb828c9c476cc72d/TNE-182-00.jpg".to_string()),
                PageItem::Single("https://cdn.flamecomics.xyz/uploads/images/series/83/cb828c9c476cc72d/TNE-182-02.jpg".to_string()),
                PageItem::Single("https://cdn.flamecomics.xyz/uploads/images/series/83/cb828c9c476cc72d/TNE-182-10.jpg".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn test_http_404_not_reported_as_cloudflare_and_callback_marker() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let body = "<html><head><title>404 - Page Not Found</title></head><body>Not found</body></html>";
                    let resp = format!(
                        "HTTP/1.1 404 Not Found\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let client = Client::new();
        let mut url = format!("http://{addr}/series/83/chapter/182");
        let fetch_res = fetch_html_resilient(&client, &mut url, "http://127.0.0.1/").await;
        match &fetch_res {
            Err(AppError::Other(msg)) => {
                assert!(msg.contains("404"), "expected HTTP 404 in message, got {msg}");
                assert!(
                    !msg.contains("Cloudflare"),
                    "must NOT misreport 404 as Cloudflare: {msg}"
                );
            }
            other => panic!("expected AppError::Other with 404, got {other:?}"),
        }

        let extract_res = extract_html_pages(&client, url, None).await;
        assert!(
            matches!(&extract_res, Err(AppError::Other(msg)) if msg.contains("404") && !msg.contains("Cloudflare")),
            "expected HTTP 404 from extract_html_pages, got {extract_res:?}"
        );
        server.abort();

        assert_eq!(
            split_status_marker("hello\n__AMODL_STATUS__:404\n"),
            (Some(404), "hello".to_string())
        );

        let tmp = tempfile::tempdir().unwrap();
        assert!(callback_marker_path_in(tmp.path(), 0).is_none());
        let marker = write_callback_marker_in(tmp.path(), 665).unwrap();
        assert!(marker.exists());
        assert_eq!(
            marker.file_name().and_then(|n| n.to_str()),
            Some("amodl_cb_sent_665.marker")
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_godamh_and_flamecomics_live() {
        let client = Client::new();
        let tmp = tempfile::tempdir().unwrap();

        let godamh_pages = get_chapter_page_urls(
            &client,
            "https://godamh.com/manga/guizeguaitankaijuhuashenbidouzhanshen/2321426a3835632b2312199_132",
            tmp.path(),
        )
        .await
        .expect("godamh live chapter should resolve");
        assert!(
            godamh_pages.len() >= 10,
            "expected >= 10 pages from godamh, got {}",
            godamh_pages.len()
        );
        let PageItem::Single(first_goda) = &godamh_pages[0] else {
            panic!("expected Single page from godamh");
        };
        assert!(first_goda.contains("6wm.top"), "unexpected godamh CDN: {first_goda}");
        let goda_img_res = client
            .get(first_goda)
            .header("User-Agent", USER_AGENT)
            .header("Referer", "https://godamh.com/")
            .send()
            .await
            .unwrap();
        assert_eq!(goda_img_res.status().as_u16(), 200);

        let flame_pages = get_chapter_page_urls(
            &client,
            "https://flamecomics.xyz/series/83/cb828c9c476cc72d",
            tmp.path(),
        )
        .await
        .expect("flamecomics live chapter should resolve");
        assert_eq!(flame_pages.len(), 16);
        let PageItem::Single(first_flame) = &flame_pages[0] else {
            panic!("expected Single page from flamecomics");
        };
        assert!(first_flame.starts_with("https://cdn.flamecomics.xyz/"));
        let flame_img_res = client
            .get(first_flame)
            .header("User-Agent", USER_AGENT)
            .send()
            .await
            .unwrap();
        assert_eq!(flame_img_res.status().as_u16(), 200);

        let flame_404 = get_chapter_page_urls(
            &client,
            "https://flamecomics.xyz/series/83/chapter/182",
            tmp.path(),
        )
        .await;
        assert!(
            matches!(&flame_404, Err(AppError::Other(m)) if m.contains("404") && !m.contains("Cloudflare")),
            "expected 404 error for flamecomics /chapter/182, got {flame_404:?}"
        );

        let godamh_404 = get_chapter_page_urls(
            &client,
            "https://godamh.com/manga/guizeguaitankaijuhuashenbidouzhanshen/2321426a3835632b2312199_132/chapter-127",
            tmp.path(),
        )
        .await;
        assert!(
            matches!(&godamh_404, Err(AppError::Other(m)) if m.contains("404") && !m.contains("Cloudflare")),
            "expected 404 error for godamh /chapter-127, got {godamh_404:?}"
        );
    }

    #[test]
    fn test_asura_early_access_unlock_check() {
        let future = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
        let past = (Utc::now() - chrono::Duration::minutes(2)).to_rfc3339();

        assert!(!is_asura_chapter_locked(&serde_json::json!({ "is_premium": false })));
        assert!(is_asura_chapter_locked(&serde_json::json!({ "is_premium": true })));
        assert!(is_asura_chapter_locked(&serde_json::json!({
            "is_premium": true,
            "early_access_until": future
        })));
        assert!(!is_asura_chapter_locked(&serde_json::json!({
            "is_premium": true,
            "early_access_until": past
        })));
    }

    #[test]
    fn test_hmac_sha256_rfc4231_and_fragment_map_decrypt() {
        use aes_gcm::aead::{Aead, KeyInit};
        use aes_gcm::{Aes256Gcm, Nonce};
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine as _;

        // RFC 4231 Test Case 2: key = "Jefe", data = "what do ya want for nothing?"
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        let mac_hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            mac_hex,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );

        let master_key = [0x42u8; 32];
        let page_id = "page-42";
        let page_key = hmac_sha256(&master_key, page_id.as_bytes());
        let iv = [0x11u8; 12];
        let pt = r#"{"w":800,"h":1200,"fragments":[{"idx":0,"x":0,"y":0,"w":400,"h":1200},{"idx":1,"x":400,"y":0,"w":400,"h":1200}]}"#;
        let cipher = Aes256Gcm::new_from_slice(&page_key).unwrap();
        let ct = cipher.encrypt(Nonce::from_slice(&iv), pt.as_bytes()).unwrap();

        let dec = vinetheme_decrypt_fragment_map(
            &master_key,
            page_id,
            &STANDARD.encode(iv),
            &STANDARD.encode(ct),
        )
        .expect("decrypt fragmentMap");
        assert_eq!(dec, pt);
    }

    #[test]
    fn test_decode_fragment_url_and_assemble_fragments() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine as _;
        use image::{DynamicImage, GenericImageView, ImageFormat, Rgba, RgbaImage};

        let layout = FragmentLayout {
            w: 4,
            h: 2,
            parts: vec![
                FragmentPart {
                    url: "https://cdn.noveldex.io/f0.webp".into(),
                    x: 0,
                    y: 0,
                    w: 2,
                    h: 2,
                },
                FragmentPart {
                    url: "https://cdn.noveldex.io/f1.webp".into(),
                    x: 2,
                    y: 0,
                    w: 2,
                    h: 2,
                },
            ],
        };
        let encoded_frag = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&layout).unwrap());
        let frag_url = format!("https://cdn.noveldex.io/f0.webp#amodl-frag={encoded_frag}");
        assert_eq!(decode_fragment_url(&frag_url), Some(layout.clone()));
        assert_eq!(decode_fragment_url("https://cdn.noveldex.io/f0.webp"), None);

        let mk_png = |rgba: [u8; 4]| -> Vec<u8> {
            let mut buf = Cursor::new(Vec::new());
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(2, 2, Rgba(rgba)))
                .write_to(&mut buf, ImageFormat::Png)
                .unwrap();
            buf.into_inner()
        };
        let left = mk_png([255, 0, 0, 255]);
        let right = mk_png([0, 0, 255, 255]);
        let assembled = assemble_fragments(&layout, &[left, right]).expect("assemble png");
        let img = image::load_from_memory(&assembled).unwrap();
        assert_eq!(img.dimensions(), (4, 2));
        assert_eq!(img.get_pixel(0, 0), Rgba([255, 0, 0, 255]));
        assert_eq!(img.get_pixel(3, 1), Rgba([0, 0, 255, 255]));
    }

    #[test]
    fn test_vinetheme_fragmented_chapter_rsc_parsing() {
        use aes_gcm::aead::{Aead, KeyInit};
        use aes_gcm::{Aes256Gcm, Nonce};
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine as _;

        let master_key = [0x33u8; 32];
        let iv = [0x77u8; 12];
        let page_key = hmac_sha256(&master_key, b"fp-1");
        let pt = r#"{"w":600,"h":900,"fragments":[{"idx":1,"x":300,"y":0,"w":300,"h":900},{"idx":0,"x":0,"y":0,"w":300,"h":900}]}"#;
        let cipher = Aes256Gcm::new_from_slice(&page_key).unwrap();
        let ct = cipher.encrypt(Nonce::from_slice(&iv), pt.as_bytes()).unwrap();

        let inner = serde_json::json!({
            "chapter": {
                "id": "ch-55",
                "pages": [{
                    "id": "fp-1",
                    "imageUrl": null,
                    "fragmentMap": STANDARD.encode(ct),
                    "fragmentMapIv": STANDARD.encode(iv),
                    "fragments": [
                        { "fragmentIndex": 0, "imageUrl": "/uploads/55/0.webp" },
                        { "fragmentIndex": 1, "imageUrl": "https://cdn.noveldex.io/55/1.webp" }
                    ]
                }]
            }
        });
        let escaped = inner
            .to_string()
            .replace('\\', r#"\\"#)
            .replace('"', r#"\""#);
        let html = format!(r#"<script>self.__next_f.push([1,"{escaped}"])</script>"#);

        let (cid, items) = extract_vinetheme_chapter_rsc(&html).expect("extract RSC chapter");
        assert_eq!(cid.as_deref(), Some("ch-55"));
        let pages = build_vinetheme_page_items(
            &items,
            "https://noveldex.io/series/comic/test/chapter/55",
            Some(&master_key),
        )
        .expect("build pages");
        assert_eq!(pages.len(), 1);
        match &pages[0] {
            PageItem::Fragments(l) => {
                assert_eq!((l.w, l.h), (600, 900));
                assert_eq!(l.parts[0].url, "https://cdn.noveldex.io/55/1.webp");
                assert_eq!(l.parts[1].url, "https://noveldex.io/uploads/55/0.webp");
            }
            _ => panic!("expected Fragments"),
        }

        let plain_inner = serde_json::json!({
            "chapter": {
                "id": "ch-42",
                "pages": [
                    { "id": "p1", "imageUrl": "/uploads/42/1.webp" },
                    { "id": "p2", "imageUrl": "https://cdn.noveldex.io/42/2.webp" }
                ]
            }
        });
        let plain_escaped = plain_inner.to_string().replace('\\', r#"\\"#).replace('"', r#"\""#);
        let plain_html = format!(r#"<script>self.__next_f.push([1,"{plain_escaped}"])</script>"#);
        let (_, plain_items) = extract_vinetheme_chapter_rsc(&plain_html).expect("plain RSC");
        let plain_pages = build_vinetheme_page_items(
            &plain_items,
            "https://noveldex.io/series/comic/test/chapter/42",
            None,
        )
        .expect("build plain pages");
        assert_eq!(
            plain_pages,
            vec![
                PageItem::Single("https://noveldex.io/uploads/42/1.webp".into()),
                PageItem::Single("https://cdn.noveldex.io/42/2.webp".into()),
            ]
        );
    }

    #[tokio::test]
    async fn test_noveldex_e2e_direct_fragmented_download_and_assembly() {
        use aes_gcm::aead::{Aead, KeyInit};
        use aes_gcm::{Aes256Gcm, Nonce};
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine as _;
        use image::{DynamicImage, GenericImageView, ImageFormat, Rgba, RgbaImage};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let mk_png = |w: u32, h: u32, rgba: [u8; 4]| -> Vec<u8> {
            let mut buf = Cursor::new(Vec::new());
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(w, h, Rgba(rgba)))
                .write_to(&mut buf, ImageFormat::Png)
                .unwrap();
            buf.into_inner()
        };

        let tile0 = mk_png(20, 20, [255, 0, 0, 255]);
        let tile1 = mk_png(20, 20, [0, 0, 255, 255]);
        let plain_img = mk_png(10, 10, [0, 255, 0, 255]);

        let master_key = [0x5au8; 32];
        let iv = [0x1bu8; 12];
        let page_key = hmac_sha256(&master_key, b"fp-e2e");
        let pt = r#"{"w":40,"h":20,"fragments":[{"idx":0,"x":0,"y":0,"w":20,"h":20},{"idx":1,"x":20,"y":0,"w":20,"h":20}]}"#;
        let cipher = Aes256Gcm::new_from_slice(&page_key).unwrap();
        let ct = cipher.encrypt(Nonce::from_slice(&iv), pt.as_bytes()).unwrap();

        let rsc_inner = serde_json::json!({
            "chapter": {
                "id": "ch-e2e",
                "pages": [
                    {
                        "id": "fp-e2e",
                        "imageUrl": null,
                        "fragmentMap": STANDARD.encode(ct),
                        "fragmentMapIv": STANDARD.encode(iv),
                        "fragments": [
                            { "fragmentIndex": 0, "imageUrl": "/tiles/0.png" },
                            { "fragmentIndex": 1, "imageUrl": "/tiles/1.png" }
                        ]
                    },
                    { "id": "p-plain", "imageUrl": "/img/plain.png" }
                ]
            }
        });
        let escaped = rsc_inner
            .to_string()
            .replace('\\', r#"\\"#)
            .replace('"', r#"\""#);
        let html = format!(r#"<html><script>self.__next_f.push([1,"{escaped}"])</script></html>"#);
        let key_json = serde_json::json!({ "key": STANDARD.encode(master_key) }).to_string();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let saw_key_referer = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_key_ref_clone = Arc::clone(&saw_key_referer);

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let html = html.clone();
                let key_json = key_json.clone();
                let tile0 = tile0.clone();
                let tile1 = tile1.clone();
                let plain_img = plain_img.clone();
                let saw_key_ref_clone = Arc::clone(&saw_key_ref_clone);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                    let (ctype, body): (&str, Vec<u8>) = if path == "/series/comic/solo-test/chapter/1" {
                        ("text/html; charset=utf-8", html.into_bytes())
                    } else if path == "/api/fragments/ch-e2e/key" {
                        if req.to_ascii_lowercase().contains("referer: http://") {
                            saw_key_ref_clone.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        ("application/json", key_json.into_bytes())
                    } else if path == "/tiles/0.png" {
                        ("image/png", tile0)
                    } else if path == "/tiles/1.png" {
                        ("image/png", tile1)
                    } else if path == "/img/plain.png" {
                        ("image/png", plain_img)
                    } else {
                        let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    };
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });

        let client = Client::new();
        let tmp = tempfile::tempdir().unwrap();
        let chapter_url = format!("http://{addr}/series/comic/solo-test/chapter/1");

        let pages = get_chapter_page_urls(&client, &chapter_url, tmp.path())
            .await
            .expect("direct mocked VineTheme chapter should resolve");
        assert!(saw_key_referer.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(pages.len(), 2);
        assert!(matches!(&pages[0], PageItem::Fragments(l) if l.w == 40 && l.h == 20));
        assert!(matches!(&pages[1], PageItem::Single(u) if u.ends_with("/img/plain.png")));

        let progress = Arc::new(TelegramProgress::new(
            String::new(),
            String::new(),
            "",
            "Solo Test".into(),
            "Chapter 1".into(),
            "cbz",
            1,
            "en",
        ));
        let mut files =
            download_all_images(pages, &chapter_url, tmp.path(), progress, &client, None).await;
        files.sort();
        assert_eq!(files.len(), 2);

        let img1 = image::open(&files[0]).expect("open assembled fragment page");
        assert_eq!(img1.dimensions(), (40, 20));
        assert_eq!(img1.get_pixel(5, 5), Rgba([255, 0, 0, 255]));
        assert_eq!(img1.get_pixel(35, 15), Rgba([0, 0, 255, 255]));

        let img2 = image::open(&files[1]).expect("open plain page");
        assert_eq!(img2.dimensions(), (10, 10));
        assert_eq!(img2.get_pixel(2, 2), Rgba([0, 255, 0, 255]));

        server.abort();
    }

    #[tokio::test]
    async fn test_noveldex_e2e_worker_fallback_and_novel_rejection() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine as _;
        use image::{DynamicImage, GenericImageView, ImageFormat, Rgba, RgbaImage};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let client = Client::new();
        let tmp = tempfile::tempdir().unwrap();

        let novel_err = get_chapter_page_urls(
            &client,
            "https://noveldex.io/series/novel/some-novel/chapter/1",
            tmp.path(),
        )
        .await;
        assert!(matches!(novel_err, Err(AppError::Other(_))));

        let mk_png = |w: u32, h: u32, rgba: [u8; 4]| -> Vec<u8> {
            let mut buf = Cursor::new(Vec::new());
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(w, h, Rgba(rgba)))
                .write_to(&mut buf, ImageFormat::Png)
                .unwrap();
            buf.into_inner()
        };
        let t0 = mk_png(12, 12, [10, 200, 30, 255]);
        let t1 = mk_png(12, 12, [240, 200, 10, 255]);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let layout = FragmentLayout {
            w: 24,
            h: 12,
            parts: vec![
                FragmentPart {
                    url: format!("http://{addr}/cdn/t0.png"),
                    x: 0,
                    y: 0,
                    w: 12,
                    h: 12,
                },
                FragmentPart {
                    url: format!("http://{addr}/cdn/t1.png"),
                    x: 12,
                    y: 0,
                    w: 12,
                    h: 12,
                },
            ],
        };
        let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&layout).unwrap());
        let worker_resp = serde_json::json!({
            "ok": true,
            "pages": [format!("http://{addr}/cdn/t0.png#amodl-frag={encoded}")]
        })
        .to_string();
        let saw_supports_frag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_sf_clone = Arc::clone(&saw_supports_frag);

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let worker_resp = worker_resp.clone();
                let t0 = t0.clone();
                let t1 = t1.clone();
                let saw_sf_clone = Arc::clone(&saw_sf_clone);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                    if path == "/blocked-chapter" {
                        let cf = "<html><title>Attention Required! | Cloudflare</title>Sorry, you have been blocked</html>";
                        let resp = format!(
                            "HTTP/1.1 403 Forbidden\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{cf}",
                            cf.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if path == "/api/runner/resolve-pages" {
                        if req.contains(r#""supports_fragments":true"#) {
                            saw_sf_clone.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{worker_resp}",
                            worker_resp.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if path == "/cdn/t0.png" || path == "/cdn/t1.png" {
                        let body = if path == "/cdn/t0.png" { t0 } else { t1 };
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(&body).await;
                    }
                });
            }
        });

        let blocked_url = format!("http://{addr}/blocked-chapter");
        let direct_res = get_chapter_page_urls(&client, &blocked_url, tmp.path()).await;
        assert!(matches!(direct_res, Err(AppError::CloudflareBlocked(_))));

        let callback_url = format!("http://{addr}/api/callback");
        let fallback_pages = resolve_pages_via_worker(&client, &callback_url, "sec-tok", &blocked_url)
            .await
            .expect("worker fallback should decode #amodl-frag=");
        assert!(saw_supports_frag.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(fallback_pages.len(), 1);

        let progress = Arc::new(TelegramProgress::new(
            String::new(),
            String::new(),
            "",
            "Worker Fallback".into(),
            "Chapter 1".into(),
            "cbz",
            2,
            "en",
        ));
        let files = download_all_images(
            fallback_pages,
            &blocked_url,
            tmp.path(),
            progress,
            &client,
            None,
        )
        .await;
        assert_eq!(files.len(), 1);
        let assembled = image::open(&files[0]).expect("open worker-fallback assembled png");
        assert_eq!(assembled.dimensions(), (24, 12));
        assert_eq!(assembled.get_pixel(3, 3), Rgba([10, 200, 30, 255]));
        assert_eq!(assembled.get_pixel(20, 8), Rgba([240, 200, 10, 255]));

        server.abort();
    }

    #[test]
    fn test_build_archive_filename_formats() {
        assert_eq!(
            build_archive_filename(
                "Solo Leveling",
                "Ch. 15",
                "https://example.com/ch/15",
                "zip",
                "ch_title"
            ),
            "Ch. 15 - Solo Leveling.zip"
        );
        assert_eq!(
            build_archive_filename("Solo Leveling", "Chapter 0", "https://example.com/ch/0", "zip", "ch_only"),
            "ch000.zip"
        );
        assert_eq!(
            build_archive_filename("Solo Leveling", "Chapter 5", "https://example.com/ch/5", "zip", "ch_only"),
            "ch005.zip"
        );
        assert_eq!(
            build_archive_filename("Solo Leveling", "Ch. 15", "https://example.com/ch/15", "cbz", "ch_only"),
            "ch015.cbz"
        );
        assert_eq!(
            build_archive_filename("Solo Leveling", "Chapter 120", "https://example.com/ch/120", "zip", "ch_only"),
            "ch120.zip"
        );
        assert_eq!(
            build_archive_filename("Solo Leveling", "Chapter 1024", "https://example.com/ch/1024", "zip", "ch_only"),
            "ch1024.zip"
        );
        assert_eq!(
            build_archive_filename("Solo Leveling", "Chapter 15.5", "https://example.com/ch/15.5", "zip", "ch_only"),
            "ch015-5.zip"
        );
        assert_eq!(
            build_archive_filename("Solo Leveling", "Chapter 0.5", "https://example.com/ch/0.5", "zip", "ch_only"),
            "ch000-5.zip"
        );
        assert_eq!(
            build_archive_filename("Solo Leveling", "Chapter 15.0", "https://example.com/ch/15.0", "zip", "ch_only"),
            "ch015.zip"
        );
        assert_eq!(
            build_archive_filename("Solo Leveling", "Season 2 Chapter 15.5", "https://example.com/ch/15.5", "zip", "ch_only"),
            "ch015-5.zip"
        );
        assert_eq!(
            build_archive_filename("Solo Leveling", "Special", "https://example.com/series/solo/chapter-7.2", "zip", "ch_only"),
            "ch007-2.zip"
        );
    }

    #[test]
    fn test_iken_api_parsing_vortex_and_nyx() {
        let parsed_nyx = parse_iken_chapter_url("https://nyxscans.com/series/let%27s-raise-the-villain-properly/chapter-45").unwrap();
        assert_eq!(parsed_nyx.0, "https://api.nyxscans.com");
        assert_eq!(parsed_nyx.1, "let's-raise-the-villain-properly");
        assert_eq!(parsed_nyx.2, "chapter-45");

        let parsed_vortex = parse_iken_chapter_url("https://vortexscans.org/series/the-hero's-millionth-regression/chapter-24").unwrap();
        assert_eq!(parsed_vortex.0, "https://api.vortexscans.org");
        assert_eq!(parsed_vortex.1, "the-hero's-millionth-regression");
        assert_eq!(parsed_vortex.2, "chapter-24");

        let free_json = json!({
            "chapter": {
                "isLocked": false,
                "isPermanentlyLocked": false,
                "isLockedByCoins": false,
                "isAccessible": true,
                "price": 0,
                "images": [
                    { "url": "https://cdn.example.org/p2.webp", "order": 1 },
                    { "url": "https://cdn.example.org/p1.webp", "order": 0 },
                    { "url": "https://cdn.example.org/p2.webp", "order": 2 }
                ]
            }
        });
        let pages = parse_iken_chapter_json(&free_json).unwrap();
        assert_eq!(pages.len(), 2);
        match (&pages[0], &pages[1]) {
            (PageItem::Single(u1), PageItem::Single(u2)) => {
                assert_eq!(u1, "https://cdn.example.org/p1.webp");
                assert_eq!(u2, "https://cdn.example.org/p2.webp");
            }
            _ => panic!("expected Single PageItem"),
        }

        let locked_json = json!({
            "chapter": {
                "isLocked": true,
                "isPermanentlyLocked": true,
                "price": 100,
                "isAccessible": false,
                "images": []
            }
        });
        assert!(matches!(parse_iken_chapter_json(&locked_json), Err(AppError::ChapterLocked(_))));
    }

    #[tokio::test]
    async fn test_mangak_next_data_initial_chapter_and_stale_url_recovery() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let chapter_url = "https://mangak.io/titles/r8G0eegY-darling-why-cant-we-divorce/DoMwgLZ8-chapter-114";
        let html = r#"
            <html><body>
              <img data-reader-page="" src="https://rx.qvzrc.org/r/p/a/b/1.webp"/>
              <img src="https://rx.rzyn.net/stickers/senya/9.webp"/>
              <script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"initialChapter":{"id":"DoMwgLZ8","images":["https://rx.qvzrc.org/r/p/a/b/1.webp","https://rx.qvzrd.org/r/p/a/b/2.webp","https://rx.qvzre.org/r/p/a/b/3.webp","https://rx.qvzrf.org/r/p/a/b/4.webp"]}}}}</script>
            </body></html>
        "#;
        let pages = extract_next_data_initial_chapter_pages(html, chapter_url);
        assert_eq!(
            pages,
            vec![
                "https://rx.qvzrc.org/r/p/a/b/1.webp",
                "https://rx.qvzrd.org/r/p/a/b/2.webp",
                "https://rx.qvzre.org/r/p/a/b/3.webp",
                "https://rx.qvzrf.org/r/p/a/b/4.webp",
            ]
        );

        assert_eq!(
            extract_mangak_title_id("https://mangak.io/titles/r8G0eegY-darling-why-cant-we-divorce/chapter-114").as_deref(),
            Some("r8G0eegY")
        );
        assert_eq!(
            stale_mangak_chapter_number("https://mangak.io/titles/r8G0eegY-darling-why-cant-we-divorce/chapter-114"),
            Some(114.0)
        );
        assert_eq!(stale_mangak_chapter_number(chapter_url), None);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"success":true,"data":{"chapters":[{"id":"DoMwgLZ8","url":"/titles/r8G0eegY-darling-why-cant-we-divorce/DoMwgLZ8-chapter-114","number":114}]}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let client = Client::new();
        let healed = resolve_mangak_api_chapter_url(
            &client,
            &format!("http://{addr}"),
            "https://mangak.io/titles/r8G0eegY-darling-why-cant-we-divorce/chapter-114",
        )
        .await;
        assert_eq!(healed.as_deref(), Some(chapter_url));
        server.abort();
    }

    #[test]
    fn test_comix_url_parsing_and_host_matching() {
        let (origin, hid, id) = parse_comix_chapter_url(
            "https://comix.li/title/n93ny-the-crown-ill-claim/7276751-chapter-0",
        )
        .unwrap();
        assert_eq!(origin, "https://comix.li");
        assert_eq!(hid, "n93ny");
        assert_eq!(id, "7276751");
        // Old domain is served from comix.li; mirrors keep their origin.
        assert_eq!(
            parse_comix_chapter_url(
                "https://comix.to/title/n93ny-the-crown-ill-claim/7276751-chapter-0"
            )
            .unwrap()
            .0,
            "https://comix.li"
        );
        assert_eq!(
            parse_comix_chapter_url("https://comix.st/title/n93ny-x/7276751-chapter-0.5")
                .unwrap()
                .0,
            "https://comix.st"
        );
        assert!(is_comix_host("www.comix.ws"));
        assert!(!is_comix_host("evilcomix.li"));
        assert!(!is_comix_host("comix.li.evil.example"));
        assert!(parse_comix_chapter_url("https://comix.li/browse").is_none());
    }

    #[test]
    fn test_comix_chapter_number_url_and_picker() {
        assert_eq!(
            parse_comix_chapter_number_url("https://comix.li/title/55x6l-im-a-mom/chapter-159"),
            Some(("https://comix.li".to_string(), "55x6l".to_string(), 159.0))
        );
        assert_eq!(
            parse_comix_chapter_number_url("https://comix.st/title/55x6l/chapter-159.5/"),
            Some(("https://comix.st".to_string(), "55x6l".to_string(), 159.5))
        );
        assert_eq!(
            parse_comix_chapter_number_url("https://comix.ws/title/55x6l-im-a-mom/chapter-0"),
            Some(("https://comix.ws".to_string(), "55x6l".to_string(), 0.0))
        );
        assert_eq!(
            parse_comix_chapter_number_url("https://comix.to/title/55x6l-im-a-mom/chapter-12"),
            Some(("https://comix.li".to_string(), "55x6l".to_string(), 12.0))
        );
        assert!(parse_comix_chapter_number_url("https://comix.li/browse").is_none());
        assert!(parse_comix_chapter_number_url(
            "https://comix.li/title/n93ny-the-crown-ill-claim/7276751-chapter-0"
        )
        .is_none());

        let items = vec![
            serde_json::json!({ "id": 200, "number": 159, "isLocked": true }),
            serde_json::json!({ "id": 100, "number": 159, "isLocked": false }),
            serde_json::json!({ "id": 150, "number": 159, "isLocked": false }),
            serde_json::json!({ "id": 300, "number": "159.5" }),
        ];
        assert_eq!(
            comix_pick_chapter_id_from_items(&items, 159.0),
            Some(("150".to_string(), false))
        );
        assert_eq!(
            comix_pick_chapter_id_from_items(&items, 159.5),
            Some(("300".to_string(), false))
        );
        assert_eq!(comix_pick_chapter_id_from_items(&items, 999.0), None);
    }

    #[test]
    fn test_comix_vm_call_old_and_new_formats() {
        let new_def_props = r#"function e(){return vmy6_a17c1b(this,{"_$i3Tniv":Object.defineProperties({},{"0":{"value":b,"writable":!0,"enumerable":!0},"1":{"value":c,"writable":!0,"enumerable":!0},"2":{"get":function(){return d},"enumerable":!0,"set":function(y0){d=y0}}}),"_$MsRnm8":void 0,"_$FdZ2m5":void 0===b},4,arguments,void 0!==e?e:void 0,new.target,248,89,186)}"#;
        assert_eq!(
            comix_vm_call(new_def_props),
            Some((4, vec!["b".to_string(), "c".to_string(), "d".to_string()]))
        );

        let new_arr = r#"function n(y0,y1,y2){return vmy6_a17c1b(this,{"_$i3Tniv":[l,m],"_$MsRnm8":void 0,"_$FdZ2m5":void 0===l},12,arguments,void 0!==n?n:void 0,new.target,248,89,186)}"#;
        assert_eq!(
            comix_vm_call(new_arr),
            Some((12, vec!["l".to_string(), "m".to_string()]))
        );

        let var_snippet = r#"var g=(()=>vmy6_a17c1b(this,void 0,5,[],void 0,void 0,248,89,186))()"#;
        assert_eq!(comix_var_vm_index(var_snippet, "g"), Some(5));

        let old_arr = r#"function e(){return vmk(this,4,arguments,{"_$EPDZVS":[a,b],"_$HAXcQ9":!1})}"#;
        assert_eq!(
            comix_vm_call(old_arr),
            Some((4, vec!["a".to_string(), "b".to_string()]))
        );
    }

    #[tokio::test]
    async fn test_comix_extract_key_via_node_vm() {
        let synthetic = r#"var f={kid:"tst",material:function(){return new Uint8Array(1088).fill(42);}};export{f as a};"#;
        let key = comix_extract_key_via_node_vm(synthetic, "https://comix.li")
            .await
            .expect("node vm should extract synthetic key");
        assert_eq!(key.kid, "tst");
        assert_eq!(key.material, vec![42u8; COMIX_MATERIAL_SIZE]);
    }

    #[test]
    fn test_comix_disk_key_cache_roundtrip() {
        let path = std::env::temp_dir().join(format!(
            "amodl_comix_key_test_{}.json",
            std::process::id()
        ));
        let key = ComixKey {
            kid: "abc".to_string(),
            material: vec![7u8; COMIX_MATERIAL_SIZE],
        };
        comix_write_disk_key_to(&path, &key);
        let loaded = comix_read_disk_key_from(&path).expect("disk key cache should load");
        let _ = std::fs::remove_file(&path);
        assert_eq!(loaded.kid, "abc");
        assert_eq!(loaded.material, vec![7u8; COMIX_MATERIAL_SIZE]);
    }

    #[test]
    fn test_comix_sign_decrypt_and_parse_pages() {
        // Synthetic material: deterministic bytes, not a site key.
        let material: Vec<u8> = (0..COMIX_MATERIAL_SIZE)
            .map(|i| ((i * 37 + 11) % 251) as u8)
            .collect();
        let key = ComixKey {
            kid: "tst".to_string(),
            material,
        };
        let token = comix_sign(
            &key,
            "/chapters/7276751",
            &[
                ("w".to_string(), "0".to_string()),
                ("v".to_string(), "0".to_string()),
            ],
        );
        assert!(token.starts_with("tst~"));
        assert_eq!(token.len(), 4 + 16);
        // Signing is deterministic and parameter order does not matter.
        assert_eq!(
            token,
            comix_sign(
                &key,
                "/chapters/7276751",
                &[
                    ("v".to_string(), "0".to_string()),
                    ("w".to_string(), "0".to_string()),
                ],
            )
        );

        // Encrypt a fixed pages payload the way X-Enc: 3 does, then decode.
        let payload = json!({
            "status": "ok",
            "result": {
                "url": "/title/n93ny-the-crown-ill-claim/7276751-chapter-0",
                "pages": {
                    "baseUrl": "https://cdn.example.test/pages/",
                    "items": [{"url": "001.webp"}, {"url": "https://cdn2.example.test/002.webp"}, {"url": ""}]
                }
            }
        });
        let plain = serde_json::to_vec(&payload).unwrap();
        use std::io::Write as _;
        let mut encoder = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&plain).unwrap();
        let deflated = encoder.finish().unwrap();
        let rotation: usize = 1234;
        let mask = &key.material[64..64 + COMIX_MASK_SIZE];
        let mut body = (rotation as u16).to_be_bytes().to_vec();
        body.extend(
            deflated
                .iter()
                .enumerate()
                .map(|(i, b)| b ^ mask[(rotation % COMIX_MASK_SIZE + i) % COMIX_MASK_SIZE]),
        );
        let decoded = comix_decrypt(&key, &body, 1 << 20).unwrap();
        assert_eq!(decoded, plain);
        let parsed: Value = serde_json::from_slice(&decoded).unwrap();
        let pages = comix_parse_pages(&parsed, "n93ny").unwrap();
        assert_eq!(pages.len(), 2);
        assert!(comix_parse_pages(&parsed, "other").is_err());
    }

    #[tokio::test]
    #[ignore = "live Comix request"]
    async fn test_extract_comix_pages_live() {
        let client = Client::new();
        let mut any_ok = false;
        let mut last_err = String::new();
        for url in [
            "https://comix.li/title/55x6l-im-a-mom/chapter-159",
            "https://comix.ws/title/55x6l-im-a-mom/chapter-159",
            "https://comix.li/title/n93ny-the-crown-ill-claim/7276751-chapter-0",
        ] {
            match extract_comix_pages(&client, url).await {
                Ok(pages) => {
                    assert!(!pages.is_empty(), "{url}");
                    println!("Comix ({url}): {} pages", pages.len());
                    if let PageItem::Single(first_url) = &pages[0] {
                        let img = fetch_image_bytes(&client, first_url, "").await;
                        assert!(img.is_some(), "failed to download first Comix image: {first_url}");
                        let bytes = img.unwrap();
                        assert!(detect_image_ext(&bytes).is_some(), "invalid image bytes from {first_url}");
                        println!("Comix first image OK: {} bytes", bytes.len());
                    }
                    any_ok = true;
                }
                Err(e) => {
                    println!("Comix ({url}) ERR: {e}");
                    last_err = e.to_string();
                }
            }
        }
        assert!(any_ok, "all Comix live tests failed; last error: {last_err}");
    }

    #[test]
    fn test_sha512_vectors() {
        assert_eq!(
            hex_lower(&sha512_bytes(b"")),
            "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e"
        );
        assert_eq!(
            hex_lower(&sha512_bytes(b"abc")),
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        );
    }

    #[test]
    fn test_parse_magapoke_episode_id() {
        assert_eq!(
            parse_magapoke_episode_id("https://pocket.shonenmagazine.com/title/01349/episode/320332"),
            Some(320332)
        );
        assert_eq!(
            parse_magapoke_episode_id("https://pocket.shonenmagazine.com/episode/320332/?foo=1#bar"),
            Some(320332)
        );
        assert_eq!(
            parse_magapoke_episode_id("https://pocket.shonenmagazine.com/title/01349"),
            None
        );
        assert_eq!(
            parse_magapoke_episode_id("https://example.com/title/01349/episode/320332"),
            None
        );
    }

    #[test]
    fn test_magapoke_tile_perm() {
        assert_eq!(
            magapoke_tile_perm(1349, 320332, "tqxnjo6jo6", 4),
            Some(vec![8, 12, 4, 10, 7, 5, 13, 1, 9, 11, 2, 14, 6, 15, 0, 3])
        );
        let even_perm = magapoke_tile_perm(2, 100, "svdk0m7acl", 4).unwrap();
        assert_eq!(&even_perm[..5], &[13, 7, 1, 4, 9]);
        assert_eq!(magapoke_tile_perm(1349, 320332, "invalid", 4), None);
    }

    #[test]
    fn test_descramble_grid_image_roundtrip() {
        use image::{Rgb, RgbImage};
        let grid = 4u32;
        let tw = 8u32;
        let w = grid * tw + 2;
        let h = grid * tw + 2;
        let perm = magapoke_tile_perm(1349, 320332, "tqxnjo6jo6", grid).unwrap();

        let tile_color = |idx: usize| -> Rgb<u8> {
            let r = ((idx as u8) * 16 + 8).min(248);
            let g = (((idx as u8) % 4) * 70 + 20).min(240);
            let b = (((idx as u8) / 4) * 70 + 20).min(240);
            Rgb([r, g, b])
        };
        let border_color = Rgb([250, 250, 10]);

        let mut original = RgbImage::from_pixel(w, h, border_color);
        for idx in 0..16 {
            let gx = (idx as u32 % grid) * tw;
            let gy = (idx as u32 / grid) * tw;
            let c = tile_color(idx);
            for y in gy..gy + tw {
                for x in gx..gx + tw {
                    original.put_pixel(x, y, c);
                }
            }
        }

        // Scramble: place original tile `dst_idx` at `src_idx = perm[dst_idx]`.
        let mut scrambled = original.clone();
        for (dst_idx, &src_idx) in perm.iter().enumerate() {
            let c = tile_color(dst_idx);
            let sx = (src_idx as u32 % grid) * tw;
            let sy = (src_idx as u32 / grid) * tw;
            for y in sy..sy + tw {
                for x in sx..sx + tw {
                    scrambled.put_pixel(x, y, c);
                }
            }
        }

        let mut png_bytes = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(scrambled)
            .write_to(&mut png_bytes, image::ImageFormat::Png)
            .unwrap();
        let out_bytes = descramble_grid_image(&png_bytes.into_inner(), grid, &perm).unwrap();
        assert_eq!(detect_image_ext(&out_bytes), Some(".jpg"));

        let decoded = image::load_from_memory(&out_bytes).unwrap().into_rgb8();
        assert_eq!(decoded.dimensions(), (w, h));
        let approx = |a: Rgb<u8>, b: Rgb<u8>| -> bool {
            (0..3).all(|c| (a[c] as i32 - b[c] as i32).abs() <= 16)
        };
        for idx in 0..16 {
            let cx = (idx as u32 % grid) * tw + tw / 2;
            let cy = (idx as u32 / grid) * tw + tw / 2;
            assert!(
                approx(*decoded.get_pixel(cx, cy), tile_color(idx)),
                "tile {idx} mismatch: got {:?}, expected {:?}",
                decoded.get_pixel(cx, cy),
                tile_color(idx)
            );
        }
        assert!(approx(*decoded.get_pixel(w - 1, h - 1), border_color));
    }

    #[test]
    fn test_parse_magapoke_viewer_response() {
        let with_seed = json!({
            "status": "success",
            "response_code": 0,
            "error_message": "",
            "title_id": 1349,
            "episode_id": 320332,
            "scramble_seed": "tqxnjo6jo6",
            "page_list": ["https://mgpk-cdn.magazinepocket.com/p1.jpg"]
        });
        let pages = parse_magapoke_viewer_response(200, &with_seed, 320332).unwrap();
        assert!(matches!(&pages[0], PageItem::ScrambledGrid { grid_size: 4, perm, .. } if perm.len() == 16));

        let no_seed = json!({
            "status": "success",
            "response_code": 0,
            "error_message": "",
            "title_id": 1349,
            "episode_id": 320332,
            "page_list": ["https://mgpk-cdn.magazinepocket.com/p1.jpg"]
        });
        let pages_plain = parse_magapoke_viewer_response(200, &no_seed, 320332).unwrap();
        assert!(matches!(&pages_plain[0], PageItem::Single(u) if u.ends_with("/p1.jpg")));

        let locked = json!({
            "status": "error",
            "response_code": 3105,
            "error_message": "episode unpurchased."
        });
        assert!(matches!(
            parse_magapoke_viewer_response(400, &locked, 448599),
            Err(AppError::ChapterLocked(_))
        ));

        let not_found = json!({
            "status": "error",
            "response_code": 3100,
            "error_message": "episode not found."
        });
        assert!(matches!(
            parse_magapoke_viewer_response(400, &not_found, 999999),
            Err(AppError::Other(_))
        ));
    }

    #[tokio::test]
    #[ignore = "live Magapoke request"]
    async fn test_extract_magapoke_pages_live() {
        let client = Client::new();
        let url = "https://pocket.shonenmagazine.com/title/01349/episode/320332";
        let pages = extract_magapoke_pages(&client, url).await.unwrap();
        assert!(pages.len() >= 50, "expected >= 50 pages, got {}", pages.len());
        println!("Magapoke ({url}): {} pages", pages.len());
        let PageItem::ScrambledGrid {
            url: img_url,
            grid_size,
            perm,
        } = &pages[0]
        else {
            panic!("expected PageItem::ScrambledGrid for page 0");
        };
        let raw = fetch_image_bytes(&client, img_url, "https://pocket.shonenmagazine.com/")
            .await
            .expect("failed to download first Magapoke image");
        let descrambled = descramble_grid_image(&raw, *grid_size, perm)
            .expect("failed to descramble first Magapoke image");
        assert_eq!(detect_image_ext(&descrambled), Some(".jpg"));
        println!("Magapoke first image OK: {} bytes -> {} descrambled bytes", raw.len(), descrambled.len());
    }

    #[test]
    fn test_mgread_url_and_referer() {
        assert!(is_mgread_url("https://mgread.io/wp-content/uploads/cover.webp"));
        assert!(is_mgread_url("https://mg-v1.mgread.io/855/98/01.jpg"));
        assert!(!is_mgread_url("https://evilmgread.io/01.jpg"));
        assert_eq!(
            effective_image_referer("https://mg-v1.mgread.io/855/98/01.jpg", "https://example.com/"),
            "https://mgread.io/"
        );
    }

    #[test]
    fn test_bale_api_helpers_and_markdown() {
        assert_eq!(
            bot_api_url("https://tapi.bale.ai/", "tok", "sendDocument"),
            "https://tapi.bale.ai/bottok/sendDocument"
        );
        assert!(is_bale_api_base("https://tapi.bale.ai"));
        assert!(!is_bale_api_base("https://api.telegram.org"));
        assert_eq!(
            html_to_bale_markdown(
                "<tg-emoji emoji-id=\"1\">🎁</tg-emoji> <b>Ready &amp; Done</b>\n<i>Format: <code>CBZ</code></i>\n<a href=\"https://gofile.io/d/abc\"><b>Link</b></a>"
            ),
            "🎁 *Ready & Done*\n_Format: CBZ_\n[Link](https://gofile.io/d/abc)"
        );
        let kb = json!({
            "inline_keyboard": [[{
                "text": "Menu",
                "icon_custom_emoji_id": "123",
                "style": "primary",
                "callback_data": "p:home"
            }]]
        });
        let clean = sanitize_markup_for_bale(&kb);
        assert_eq!(clean["inline_keyboard"][0][0]["text"], "Menu");
        assert_eq!(clean["inline_keyboard"][0][0]["callback_data"], "p:home");
        assert!(clean["inline_keyboard"][0][0].get("icon_custom_emoji_id").is_none());
        assert!(clean["inline_keyboard"][0][0].get("style").is_none());
    }
}
