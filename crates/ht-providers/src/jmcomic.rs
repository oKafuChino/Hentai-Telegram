//! Pure-Rust native JMComic mobile API provider and horizontal-strip image descrambler.
//! Zero Python / OpenSSL / C-toolchain dependencies; musl static-build friendly.

use crate::stream_response_to_file;
use aes::cipher::{generic_array::GenericArray, BlockDecrypt, KeyInit};
use aes::Aes256;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use ht_core::JobError;
use ht_core::{normalize_tags, Chapter, Manga, Page};
use image::{DynamicImage, GrayImage, ImageBuffer, RgbImage};
use md5::{Digest, Md5};
use regex::Regex;
use reqwest::Client;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;
use url::Url;

const APP_TOKEN_SECRET: &str = "185Hcomic3PAPP7R";
const APP_TOKEN_SECRET_2: &str = "18comicAPPContent";
const APP_DATA_SECRET: &str = "185Hcomic3PAPP7R";
const API_DOMAIN_SERVER_SECRET: &str = "diosfjckwpqpdfjkvnqQjsik";
const APP_VERSION: &str = "2.1.15";
const DEFAULT_SCRAMBLE_ID: u64 = 220_980;
const SCRAMBLE_268850: u64 = 268_850;
const SCRAMBLE_421926: u64 = 421_926;
const JSON_LIMIT: usize = 8 * 1024 * 1024;
const CHAPTER_CACHE_TTL: Duration = Duration::from_secs(600);
const CHAPTER_CACHE_MAX: usize = 32;
const DOMAIN_REFRESH_COOLDOWN: Duration = Duration::from_secs(300);
const SETTING_REFRESH_COOLDOWN: Duration = Duration::from_secs(600);
const SETTING_RETRY_COOLDOWN: Duration = Duration::from_secs(30);
const MAX_REDIRECTS: usize = 5;

const APP_USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 13; SM-G991B Build/TP1A.220624.014; wv) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/114.0.5735.196 Mobile Safari/537.36";

const API_DOMAIN_SERVER_LIST: &[&str] = &[
    "https://rup4a04-c01.tos-ap-southeast-1.bytepluses.com/newsvr-2025.txt",
    "https://rup4a04-c02.tos-cn-hongkong.bytepluses.com/newsvr-2025.txt",
    "https://rup4a04-c03.tos-cn-beijing.bytepluses.com.cn/newsvr-2025.txt",
];

const DEFAULT_API_DOMAINS: &[&str] = &[
    "www.cdnaspa.vip",
    "www.cdnaspa.club",
    "www.cdnblackmyth.club",
    "www.cdnuc.vip",
    "www.cdnmhws.vip",
    "www.cdngwc.net",
];

const DEFAULT_IMAGE_DOMAINS: &[&str] = &[
    "cdn-msp.jmapinodeudzn.net",
    "cdn-msp.jmapiproxy1.cc",
    "cdn-msp2.jmapiproxy2.cc",
];

fn scramble_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"var\s+scramble_id\s*=\s*([0-9]+)\s*;").unwrap())
}

fn jm_url_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"/(?:album|photo)/([1-9][0-9]{0,15})(?:/|$|\?)").unwrap())
}

fn md5_hex(input: &str) -> String {
    let digest = Md5::digest(input.as_bytes());
    format!("{digest:x}")
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Normalize a domain string (strip scheme, path, trailing slash) and validate public hostname syntax.
pub fn normalize_domain(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let without_scheme = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower);
    let authority = without_scheme.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return None;
    }
    let host = match authority.split_once(':') {
        Some((h, port_str)) => {
            if port_str.is_empty()
                || port_str.contains(':')
                || !port_str.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            match port_str.parse::<u16>() {
                Ok(p) if p > 0 => h,
                _ => return None,
            }
        }
        None => authority,
    }
    .trim()
    .trim_end_matches('.');
    if host.is_empty()
        || host.len() > 253
        || !host.contains('.')
        || !ht_core::security::is_safe_public_hostname(host)
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
    {
        return None;
    }
    let mut last_label = None;
    for l in host.split('.') {
        if l.is_empty() || l.starts_with('-') || l.ends_with('-') {
            return None;
        }
        last_label = Some(l);
    }
    if let Some(tld) = last_label {
        if tld.len() < 2 || !tld.bytes().all(|b| b.is_ascii_alphabetic()) {
            return None;
        }
    }
    Some(host.to_string())
}

/// Parse a JMComic photo/chapter ID from numeric string, `JM<id>`, or album/photo URL.
pub fn parse_photo_id(reference: &str) -> Result<u64, JobError> {
    let trimmed = reference.trim();
    let stripped = trimmed
        .strip_prefix("JM")
        .or_else(|| trimmed.strip_prefix("jm"))
        .or_else(|| trimmed.strip_prefix("Jm"))
        .unwrap_or(trimmed);
    if !stripped.is_empty()
        && stripped.len() <= 16
        && stripped.bytes().all(|b| b.is_ascii_digit())
        && !stripped.starts_with('0')
    {
        return stripped
            .parse::<u64>()
            .map_err(|_| JobError::job("JM_REF", "无效的 JMComic 章节编号", false));
    }
    if let Some(caps) = jm_url_id_re().captures(trimmed) {
        return caps[1]
            .parse::<u64>()
            .map_err(|_| JobError::job("JM_REF", "无效的 JMComic 章节链接", false));
    }
    Err(JobError::job("JM_REF", "无法解析 JMComic 章节编号", false))
}

/// Parse Master's `jm:<photo_id>:<index>` page reference.
pub fn parse_page_ref(reference: &str) -> Result<(u64, usize), JobError> {
    let rest = reference
        .trim()
        .strip_prefix("jm:")
        .ok_or_else(|| JobError::job("JM_PAGE_REF", "无效的 JMComic 图片引用", false))?;
    let (id_str, idx_str) = rest
        .split_once(':')
        .ok_or_else(|| JobError::job("JM_PAGE_REF", "无效的 JMComic 图片引用格式", false))?;
    if id_str.is_empty()
        || idx_str.is_empty()
        || !id_str.bytes().all(|b| b.is_ascii_digit())
        || !idx_str.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(JobError::job(
            "JM_PAGE_REF",
            "无效的 JMComic 图片引用参数",
            false,
        ));
    }
    let photo_id = id_str
        .parse::<u64>()
        .map_err(|_| JobError::job("JM_PAGE_REF", "JMComic 章节编号越界", false))?;
    let index = idx_str
        .parse::<usize>()
        .map_err(|_| JobError::job("JM_PAGE_REF", "JMComic 页索引越界", false))?;
    Ok((photo_id, index))
}

fn is_safe_filename(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name.len() <= 128
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

async fn read_response_bounded(
    mut resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, JobError> {
    if let Some(cl) = resp.content_length() {
        if cl > max_bytes as u64 {
            return Err(JobError::job(
                "SIZE_LIMIT",
                format!("{label}超出大小限制"),
                false,
            ));
        }
    }
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| JobError::job("NETWORK", format!("读取{label}失败: {e}"), true))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(JobError::job(
                "SIZE_LIMIT",
                format!("{label}超出大小限制"),
                false,
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Generate `(token, tokenparam)` headers for the JMComic mobile API.
pub fn make_token_headers(ts: u64, secret: &str) -> (String, String) {
    let token = md5_hex(&format!("{ts}{secret}"));
    let token_param = format!("{ts},{APP_VERSION}");
    (token, token_param)
}

/// Decrypt AES-256-ECB ciphertext in-place with PKCS7 padding.
pub fn aes_256_ecb_decrypt_pkcs7_in_place(
    buf: &mut Vec<u8>,
    key: &[u8; 32],
) -> Result<(), JobError> {
    if buf.is_empty() || !buf.len().is_multiple_of(16) {
        return Err(JobError::job("JM_DECRYPT", "JMComic 密文长度无效", false));
    }
    let cipher = Aes256::new(GenericArray::from_slice(key));
    for chunk in buf.as_chunks_mut::<16>().0 {
        cipher.decrypt_block(GenericArray::from_mut_slice(chunk));
    }
    let pad = *buf
        .last()
        .ok_or_else(|| JobError::job("JM_DECRYPT", "JMComic 解密结果为空", false))?;
    let pad_len = pad as usize;
    if pad_len == 0 || pad_len > 16 || pad_len > buf.len() {
        return Err(JobError::job("JM_DECRYPT", "JMComic PKCS7 填充无效", false));
    }
    if !buf[buf.len() - pad_len..].iter().all(|&b| b == pad) {
        return Err(JobError::job(
            "JM_DECRYPT",
            "JMComic PKCS7 填充校验失败",
            false,
        ));
    }
    buf.truncate(buf.len() - pad_len);
    Ok(())
}

/// Decrypt AES-256-ECB ciphertext with PKCS7 padding.
pub fn aes_256_ecb_decrypt_pkcs7(ciphertext: &[u8], key: &[u8; 32]) -> Result<Vec<u8>, JobError> {
    let mut buf = ciphertext.to_vec();
    aes_256_ecb_decrypt_pkcs7_in_place(&mut buf, key)?;
    Ok(buf)
}

/// Decode base64 + AES-256-ECB encrypted JMComic API response `data` payload.
pub fn decode_resp_data(
    data_b64: &str,
    key_prefix: &str,
    secret: &str,
) -> Result<String, JobError> {
    let compact: Vec<u8> = data_b64
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    let mut ciphertext = BASE64_STANDARD
        .decode(&compact)
        .map_err(|_| JobError::job("JM_DECRYPT", "JMComic Base64 响应解码失败", false))?;
    let key_hex = md5_hex(&format!("{key_prefix}{secret}"));
    let key_bytes: &[u8; 32] = key_hex
        .as_bytes()
        .try_into()
        .map_err(|_| JobError::job("JM_DECRYPT", "JMComic 密钥长度无效", false))?;
    aes_256_ecb_decrypt_pkcs7_in_place(&mut ciphertext, key_bytes)?;
    String::from_utf8(ciphertext)
        .map_err(|_| JobError::job("JM_DECRYPT", "JMComic 响应不是有效的 UTF-8 文本", false))
}

/// Calculate JMComic horizontal strip count (`0` means no descrambling).
/// Matches `JMComic-Crawler-Python`'s `get_num(eps_id, scramble_id, picture_name)`.
pub fn get_num(photo_id: u64, scramble_id: u64, filename: &str) -> usize {
    let clean = filename.split('?').next().unwrap_or(filename);
    if clean.to_ascii_lowercase().ends_with(".gif") {
        return 0;
    }
    if photo_id < scramble_id {
        return 0;
    }
    if photo_id < SCRAMBLE_268850 {
        return 10;
    }
    let stem = clean
        .rsplit_once('.')
        .map(|(base, _)| base)
        .unwrap_or(clean);
    let hash = md5_hex(&format!("{photo_id}{stem}"));
    let last_ascii = hash.as_bytes()[hash.len() - 1] as u64;
    let modulus = if photo_id < SCRAMBLE_421926 { 10 } else { 8 };
    ((last_ascii % modulus) * 2 + 2) as usize
}

fn descramble_raw_bytes(
    width: u32,
    height: u32,
    channels: usize,
    src_raw: &[u8],
    segments: usize,
) -> Vec<u8> {
    let segs = segments as u32;
    let step = height / segs;
    let remainder = height % segs;
    let row_bytes = width as usize * channels;
    let mut dst_raw = vec![0u8; src_raw.len()];

    let mut bottom = height;
    let mut top = 0u32;
    for index in 0..segs {
        let rows = step + if index == 0 { remainder } else { 0 };
        let src_start = (bottom - rows) as usize * row_bytes;
        let src_end = bottom as usize * row_bytes;
        let dst_start = top as usize * row_bytes;
        let dst_end = (top + rows) as usize * row_bytes;
        dst_raw[dst_start..dst_end].copy_from_slice(&src_raw[src_start..src_end]);
        bottom -= rows;
        top += rows;
    }
    dst_raw
}

/// Reassemble JMComic's reversed horizontal strips.
/// The bottom strip of the scrambled image holds `height / segments + height % segments` rows
/// and moves to the very top (`y = 0`) of the descrambled output.
pub fn descramble_rgb_image(src: &RgbImage, segments: usize) -> RgbImage {
    let width = src.width();
    let height = src.height();
    let Ok(segs) = u32::try_from(segments) else {
        return src.clone();
    };
    if segs <= 1 || width == 0 || height == 0 || segs > height {
        return src.clone();
    }
    let dst_raw = descramble_raw_bytes(width, height, 3, src.as_raw(), segments);
    ImageBuffer::from_raw(width, height, dst_raw).expect("dimensions match buffer length")
}

/// Descramble a decoded `DynamicImage` while preserving `L8` grayscale buffers (1/3 RAM & memcpy).
pub fn descramble_dynamic_image(img: DynamicImage, segments: usize) -> DynamicImage {
    let width = img.width();
    let height = img.height();
    let Ok(segs) = u32::try_from(segments) else {
        return img;
    };
    if segs <= 1 || width == 0 || height == 0 || segs > height {
        return img;
    }
    match img {
        DynamicImage::ImageLuma8(gray) => {
            let dst_raw = descramble_raw_bytes(width, height, 1, gray.as_raw(), segments);
            let out: GrayImage = ImageBuffer::from_raw(width, height, dst_raw)
                .expect("dimensions match buffer length");
            DynamicImage::ImageLuma8(out)
        }
        DynamicImage::ImageRgb8(rgb) => {
            let dst_raw = descramble_raw_bytes(width, height, 3, rgb.as_raw(), segments);
            let out: RgbImage = ImageBuffer::from_raw(width, height, dst_raw)
                .expect("dimensions match buffer length");
            DynamicImage::ImageRgb8(out)
        }
        other => {
            let rgb = other.into_rgb8();
            let dst_raw = descramble_raw_bytes(width, height, 3, rgb.as_raw(), segments);
            let out: RgbImage = ImageBuffer::from_raw(width, height, dst_raw)
                .expect("dimensions match buffer length");
            DynamicImage::ImageRgb8(out)
        }
    }
}

fn parse_u64_field(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn parse_i64_field(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn parse_domain_server_payload(raw_text: &str) -> Vec<String> {
    let cleaned = raw_text.trim().trim_start_matches('\u{feff}').trim();
    let decoded = decode_resp_data(cleaned, "", API_DOMAIN_SERVER_SECRET)
        .unwrap_or_else(|_| cleaned.to_string());
    let json_slice = decoded
        .find('{')
        .map(|pos| &decoded[pos..])
        .unwrap_or(decoded.as_str());
    let mut out = Vec::new();
    match serde_json::from_str::<Value>(json_slice) {
        Ok(Value::Object(map)) => {
            for key in ["Server", "server", "servers", "domains"] {
                if let Some(Value::Array(arr)) = map.get(key) {
                    for item in arr {
                        if let Some(s) = item.as_str().and_then(normalize_domain) {
                            if !out.contains(&s) {
                                out.push(s);
                            }
                        }
                    }
                }
            }
        }
        Ok(Value::Array(arr)) => {
            for item in arr {
                if let Some(s) = item.as_str().and_then(normalize_domain) {
                    if !out.contains(&s) {
                        out.push(s);
                    }
                }
            }
        }
        _ => {}
    }
    out
}

#[derive(Debug)]
enum ApiJsonOutcome {
    Ok(Value),
    NotFound {
        domain: String,
        status: u16,
        msg: String,
    },
    Retry(JobError),
}

fn parse_api_json_response(domain: &str, status: u16, ts: u64, body: &[u8]) -> ApiJsonOutcome {
    if status == 429 {
        return ApiJsonOutcome::Retry(JobError::job(
            "RATE_LIMIT",
            format!("JMComic 请求被限流 ({domain})，请稍后重试"),
            true,
        ));
    }
    if status >= 500 {
        return ApiJsonOutcome::Retry(JobError::job(
            "SERVER_ERROR",
            format!("JMComic API 服务异常 ({domain}): HTTP {status}"),
            true,
        ));
    }

    let text = match std::str::from_utf8(body) {
        Ok(t) => t.trim().trim_start_matches('\u{feff}').trim(),
        Err(_) => {
            return ApiJsonOutcome::Retry(JobError::job(
                "JM_API",
                format!("JMComic API 响应编码无效 ({domain}, HTTP {status})"),
                true,
            ));
        }
    };

    let mut outer: Value = match serde_json::from_str::<Value>(text) {
        Ok(v) if v.is_object() => v,
        _ => {
            if matches!(status, 404 | 410) {
                return ApiJsonOutcome::Retry(JobError::job(
                    "JM_API_404",
                    format!("JMComic API 域名 {domain} 返回非 JSON HTTP {status}（可能域名或接口已失效）"),
                    true,
                ));
            }
            return ApiJsonOutcome::Retry(JobError::job(
                "JM_API",
                format!("JMComic API 域名 {domain} 返回无效 JSON (HTTP {status})"),
                true,
            ));
        }
    };

    let code = parse_i64_field(outer.get("code")).unwrap_or(status as i64);
    let msg = outer
        .get("errorMsg")
        .or_else(|| outer.get("msg"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    if matches!(status, 404 | 410) || code == 404 || code == 410 {
        return ApiJsonOutcome::NotFound {
            domain: domain.to_string(),
            status,
            msg,
        };
    }
    if code == 429 {
        return ApiJsonOutcome::Retry(JobError::job(
            "RATE_LIMIT",
            format!("JMComic 请求被限流 ({domain})，请稍后重试"),
            true,
        ));
    }
    if code != 200 {
        let detail = if msg.is_empty() { "未知错误" } else { &msg };
        return ApiJsonOutcome::Retry(JobError::job(
            "JM_API",
            format!("JMComic API 错误 ({domain}, code={code}): {detail}"),
            true,
        ));
    }
    if status != 200 {
        return ApiJsonOutcome::Retry(JobError::job(
            "JM_HTTP",
            format!("JMComic API 返回异常状态 ({domain}): HTTP {status}"),
            true,
        ));
    }

    match outer.get("data") {
        Some(Value::String(b64)) => match decode_resp_data(b64, &ts.to_string(), APP_DATA_SECRET) {
            Ok(decrypted) => match serde_json::from_str::<Value>(&decrypted) {
                Ok(val) => ApiJsonOutcome::Ok(val),
                Err(_) => ApiJsonOutcome::Retry(JobError::job(
                    "JM_API",
                    format!("JMComic 解密后 JSON 无效 ({domain})"),
                    true,
                )),
            },
            Err(e) => {
                ApiJsonOutcome::Retry(JobError::job(e.code(), format!("{e} ({domain})"), true))
            }
        },
        Some(Value::Object(_) | Value::Array(_)) => {
            match outer.as_object_mut().and_then(|m| m.remove("data")) {
                Some(v) => ApiJsonOutcome::Ok(v),
                None => ApiJsonOutcome::Retry(JobError::job(
                    "JM_API",
                    format!("JMComic API 响应缺少有效 data 字段 ({domain})"),
                    true,
                )),
            }
        }
        Some(_) | None => ApiJsonOutcome::Retry(JobError::job(
            "JM_API",
            format!("JMComic API 响应缺少有效 data 字段 ({domain})"),
            true,
        )),
    }
}

struct PhotoDetail {
    photo_id: u64,
    scramble_id: u64,
    images: Vec<String>,
    fetched_at: Instant,
    ttl: Duration,
}

struct JmState {
    api_domains: Vec<String>,
    image_domains: Vec<String>,
    last_domain_refresh: Option<Instant>,
    next_setting_check: Option<Instant>,
    photo_cache: HashMap<u64, Arc<PhotoDetail>>,
}

pub struct JmProvider {
    http: Client,
    max_pages: usize,
    has_custom_domains: bool,
    state: Mutex<JmState>,
}

impl JmProvider {
    pub fn new(http: Client, max_pages: usize, custom_api_domains: Vec<String>) -> Self {
        let mut api_domains = Vec::new();
        for d in &custom_api_domains {
            if let Some(norm) = normalize_domain(d) {
                if !api_domains.contains(&norm) {
                    api_domains.push(norm);
                }
            }
        }
        let has_custom_domains = !api_domains.is_empty();
        if api_domains.is_empty() {
            api_domains = DEFAULT_API_DOMAINS
                .iter()
                .map(|s| (*s).to_string())
                .collect();
        }
        let image_domains = DEFAULT_IMAGE_DOMAINS
            .iter()
            .map(|s| (*s).to_string())
            .collect();

        Self {
            http,
            max_pages,
            has_custom_domains,
            state: Mutex::new(JmState {
                api_domains,
                image_domains,
                last_domain_refresh: None,
                next_setting_check: None,
                photo_cache: HashMap::new(),
            }),
        }
    }

    async fn promote_api_domain(&self, domain: &str) {
        let mut st = self.state.lock().await;
        if let Some(pos) = st.api_domains.iter().position(|d| d == domain) {
            if pos > 0 {
                let item = st.api_domains.remove(pos);
                st.api_domains.insert(0, item);
            }
        }
    }

    async fn refresh_api_domains_from_server(&self) -> bool {
        {
            let st = self.state.lock().await;
            if let Some(last) = st.last_domain_refresh {
                if last.elapsed() < DOMAIN_REFRESH_COOLDOWN {
                    return false;
                }
            }
        }

        for endpoint in API_DOMAIN_SERVER_LIST {
            let Ok(resp) = self
                .http
                .get(*endpoint)
                .timeout(Duration::from_secs(10))
                .header("Accept-Encoding", "identity")
                .header("User-Agent", APP_USER_AGENT)
                .send()
                .await
            else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            let Ok(bytes) = read_response_bounded(resp, 256 * 1024, "JMComic 域名响应").await
            else {
                continue;
            };
            let Ok(text) = std::str::from_utf8(&bytes) else {
                continue;
            };
            let discovered = parse_domain_server_payload(text);
            if !discovered.is_empty() {
                let mut st = self.state.lock().await;
                st.last_domain_refresh = Some(Instant::now());
                let count = discovered.len();
                let mut added = false;
                for d in discovered.into_iter().rev() {
                    if !st.api_domains.iter().any(|existing| existing == &d) {
                        st.api_domains.insert(0, d);
                        added = true;
                    }
                }
                st.api_domains.truncate(16);
                eprintln!(
                    "{{\"level\":\"INFO\",\"event\":\"jm_domains_refreshed\",\"count\":{count},\"added\":{added}}}"
                );
                return added;
            }
        }
        {
            let mut st = self.state.lock().await;
            st.last_domain_refresh = Some(Instant::now());
        }
        eprintln!("{{\"level\":\"WARNING\",\"event\":\"jm_domains_refresh_failed\"}}");
        false
    }

    async fn send_api_request(
        &self,
        domain: &str,
        path_and_query: &str,
        secret: &str,
    ) -> Result<(u64, u16, Vec<u8>), JobError> {
        let ts = current_unix_secs();
        let (token, token_param) = make_token_headers(ts, secret);
        let url = format!("https://{domain}{path_and_query}");
        let resp = self
            .http
            .get(&url)
            .timeout(Duration::from_secs(20))
            .header("User-Agent", APP_USER_AGENT)
            .header("Accept-Encoding", "identity")
            .header("Accept-Language", "zh-CN,zh;q=0.9,en-US;q=0.8,en;q=0.7")
            .header("X-Requested-With", "com.JMComic3.app")
            .header("Referer", format!("https://{domain}"))
            .header("token", token)
            .header("tokenparam", token_param)
            .send()
            .await
            .map_err(|e| {
                JobError::job(
                    "NETWORK",
                    format!("JMComic API 连接失败 ({domain}): {e}"),
                    true,
                )
            })?;

        let status = resp.status().as_u16();
        let bytes =
            read_response_bounded(resp, JSON_LIMIT, &format!("JMComic API 响应 ({domain})"))
                .await?;
        Ok((ts, status, bytes))
    }

    async fn api_get_text(
        &self,
        path_and_query: &str,
        secret: &str,
        required_substring: Option<&str>,
    ) -> Result<(u64, String), JobError> {
        if !self.has_custom_domains {
            let _ = self.refresh_api_domains_from_server().await;
        }

        let mut last_err = JobError::job("NETWORK", "JMComic 无可用 API 域名", true);
        let domains = self.state.lock().await.api_domains.clone();
        for domain in domains {
            let (ts, status, bytes) =
                match self.send_api_request(&domain, path_and_query, secret).await {
                    Ok(res) => res,
                    Err(e) => {
                        last_err = e;
                        continue;
                    }
                };
            if status == 429 {
                return Err(JobError::job(
                    "RATE_LIMIT",
                    "JMComic 请求被限流，请稍后重试",
                    true,
                ));
            }
            if status != 200 {
                last_err = JobError::job(
                    if matches!(status, 404 | 410) {
                        "JM_API_404"
                    } else {
                        "JM_HTTP"
                    },
                    format!("JMComic API 返回异常状态 ({domain}): HTTP {status}"),
                    true,
                );
                continue;
            }
            let Ok(text) = String::from_utf8(bytes) else {
                last_err = JobError::job(
                    "JM_API",
                    format!("JMComic API 响应编码无效 ({domain})"),
                    true,
                );
                continue;
            };
            if let Some(needle) = required_substring {
                if !text.contains(needle) {
                    last_err = JobError::job(
                        "JM_API",
                        format!("JMComic API 响应内容不完整 ({domain})"),
                        true,
                    );
                    continue;
                }
            }
            self.promote_api_domain(&domain).await;
            return Ok((ts, text));
        }

        Err(last_err)
    }

    async fn api_get_json(&self, path_and_query: &str) -> Result<Value, JobError> {
        if !self.has_custom_domains {
            let _ = self.refresh_api_domains_from_server().await;
        }

        let mut last_err = JobError::job("NETWORK", "JMComic 无可用 API 域名", true);
        let mut json_not_found: Option<(String, u16, String)> = None;
        let mut saw_retryable_err = false;
        let domains = self.state.lock().await.api_domains.clone();

        for domain in domains {
            let (ts, status, bytes) = match self
                .send_api_request(&domain, path_and_query, APP_TOKEN_SECRET)
                .await
            {
                Ok(res) => res,
                Err(e) => {
                    let log = serde_json::json!({
                        "level": "WARNING",
                        "event": "jm_api_try_failed",
                        "domain": domain,
                        "error": e.to_string(),
                    });
                    eprintln!("{log}");
                    if e.code() != "SIZE_LIMIT" {
                        saw_retryable_err = true;
                    }
                    last_err = e;
                    continue;
                }
            };

            match parse_api_json_response(&domain, status, ts, &bytes) {
                ApiJsonOutcome::Ok(val) => {
                    self.promote_api_domain(&domain).await;
                    return Ok(val);
                }
                ApiJsonOutcome::NotFound {
                    domain,
                    status,
                    msg,
                } => {
                    let log = serde_json::json!({
                        "level": "WARNING",
                        "event": "jm_api_not_found",
                        "domain": domain,
                        "status": status,
                        "path": path_and_query,
                        "msg": msg,
                    });
                    eprintln!("{log}");
                    json_not_found = Some((domain, status, msg));
                }
                ApiJsonOutcome::Retry(err) => {
                    if err.code() == "RATE_LIMIT" {
                        return Err(err);
                    }
                    let log = serde_json::json!({
                        "level": "WARNING",
                        "event": "jm_api_try_failed",
                        "domain": domain,
                        "status": status,
                        "error": err.to_string(),
                    });
                    eprintln!("{log}");
                    if err.code() != "SIZE_LIMIT" {
                        saw_retryable_err = true;
                    }
                    last_err = err;
                }
            }
        }

        if let Some((domain, status, msg)) = json_not_found {
            if !saw_retryable_err {
                let detail = if msg.is_empty() {
                    format!("JMComic 章节不存在 ({domain}, HTTP {status})")
                } else {
                    format!("JMComic 章节不存在 ({domain}, HTTP {status}: {msg})")
                };
                return Err(JobError::job("JM_NOT_FOUND", detail, false));
            }
        }

        Err(last_err)
    }

    async fn ensure_image_host(&self) {
        {
            let mut st = self.state.lock().await;
            let now = Instant::now();
            if st.next_setting_check.is_some_and(|next| now < next) {
                return;
            }
            // Reserve a short retry window while in-flight to prevent stampede and avoid a 600s lockout on failure.
            st.next_setting_check = Some(now + SETTING_RETRY_COOLDOWN);
        }
        if let Ok(setting) = self.api_get_json("/setting").await {
            if let Some(host) = setting.get("img_host").and_then(|v| v.as_str()) {
                if let Some(norm) = normalize_domain(host) {
                    let mut st = self.state.lock().await;
                    st.image_domains.retain(|d| d != &norm);
                    st.image_domains.insert(0, norm);
                    st.image_domains.truncate(16);
                    st.next_setting_check = Some(Instant::now() + SETTING_REFRESH_COOLDOWN);
                }
            }
        }
    }

    async fn fetch_scramble_id(&self, photo_id: u64) -> (u64, bool) {
        let query = format!(
            "/chapter_view_template?id={photo_id}&mode=vertical&page=0&app_img_shunt=1&express=off"
        );
        if let Ok((_, html)) = self
            .api_get_text(&query, APP_TOKEN_SECRET_2, Some("scramble_id"))
            .await
        {
            if let Some(caps) = scramble_id_re().captures(&html) {
                if let Ok(val) = caps[1].parse::<u64>() {
                    if val > 0 {
                        return (val, false);
                    }
                }
            }
        }
        (DEFAULT_SCRAMBLE_ID, true)
    }

    async fn get_photo_detail(&self, photo_id: u64) -> Result<Arc<PhotoDetail>, JobError> {
        {
            let st = self.state.lock().await;
            if let Some(cached) = st.photo_cache.get(&photo_id) {
                if cached.fetched_at.elapsed() < cached.ttl {
                    return Ok(Arc::clone(cached));
                }
            }
        }

        self.ensure_image_host().await;

        let data = self
            .api_get_json(&format!("/chapter?id={photo_id}"))
            .await?;
        let raw_images = data
            .get("images")
            .and_then(|v| v.as_array())
            .ok_or_else(|| JobError::job("JM_PAGES", "JMComic 章节缺少图片列表", false))?;
        let mut images = Vec::with_capacity(raw_images.len());
        for item in raw_images {
            let name = item
                .as_str()
                .map(|s| s.trim().split('?').next().unwrap_or("").to_string())
                .unwrap_or_default();
            if !is_safe_filename(&name) {
                return Err(JobError::job(
                    "JM_PAGES",
                    "JMComic 返回了无效的图片文件名",
                    false,
                ));
            }
            images.push(name);
        }
        if images.is_empty() || images.len() > self.max_pages {
            return Err(JobError::job(
                "PAGE_LIMIT",
                "JMComic 章节为空或页数超出限制",
                false,
            ));
        }

        let (scramble_id, is_fallback) = match parse_u64_field(data.get("scramble_id")) {
            Some(v) if v > 0 => (v, false),
            _ => self.fetch_scramble_id(photo_id).await,
        };

        let detail = Arc::new(PhotoDetail {
            photo_id,
            scramble_id,
            images,
            fetched_at: Instant::now(),
            ttl: if is_fallback {
                Duration::from_secs(30)
            } else {
                CHAPTER_CACHE_TTL
            },
        });

        let mut st = self.state.lock().await;
        if st.photo_cache.len() >= CHAPTER_CACHE_MAX && !st.photo_cache.contains_key(&photo_id) {
            if let Some(oldest_key) = st
                .photo_cache
                .iter()
                .min_by_key(|(_, v)| v.fetched_at)
                .map(|(k, _)| *k)
            {
                st.photo_cache.remove(&oldest_key);
            }
        }
        st.photo_cache.insert(photo_id, Arc::clone(&detail));
        Ok(detail)
    }

    async fn verify_public_image_url(&self, url: &Url) -> Result<(), JobError> {
        let port_ok = matches!((url.scheme(), url.port()), ("https", None | Some(443)));
        let Some(host_str) = url.host_str().and_then(normalize_domain) else {
            return Err(JobError::job("NETWORK", "JMComic 图片域名不安全", true));
        };
        if url.scheme() != "https"
            || !url.username().is_empty()
            || url.password().is_some()
            || !port_ok
        {
            return Err(JobError::job("NETWORK", "JMComic 图片地址不安全", true));
        }
        let port = url.port_or_known_default().unwrap_or(443);
        let addrs = tokio::net::lookup_host((host_str.as_str(), port))
            .await
            .map_err(|_| JobError::job("NETWORK", "JMComic 图片域名解析失败", true))?;
        let mut saw_any = false;
        for addr in addrs {
            saw_any = true;
            if !ht_core::security::is_public_ip(addr.ip()) {
                return Err(JobError::job(
                    "NETWORK",
                    "JMComic 图片目标为非公网地址",
                    false,
                ));
            }
        }
        if !saw_any {
            return Err(JobError::job("NETWORK", "JMComic 图片域名无法解析", true));
        }
        Ok(())
    }

    async fn fetch_image_with_redirects(
        &self,
        initial_url: &str,
    ) -> Result<reqwest::Response, JobError> {
        let mut current = Url::parse(initial_url)
            .map_err(|_| JobError::job("JM_IMAGE", "JMComic 图片地址无效", false))?;
        for redirects in 0..=MAX_REDIRECTS {
            self.verify_public_image_url(&current).await?;
            let resp = self
                .http
                .get(current.clone())
                .timeout(Duration::from_secs(60))
                .header("User-Agent", APP_USER_AGENT)
                .header("Accept-Encoding", "identity")
                .header(
                    "Accept",
                    "image/avif,image/webp,image/apng,image/*,*/*;q=0.8",
                )
                .send()
                .await
                .map_err(|e| {
                    JobError::job("NETWORK", format!("JMComic 图片下载失败: {e}"), true)
                })?;

            let status = resp.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if redirects == MAX_REDIRECTS {
                    return Err(JobError::job("NETWORK", "JMComic 图片重定向次数过多", true));
                }
                let loc = resp
                    .headers()
                    .get("Location")
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| {
                        JobError::job("NETWORK", "JMComic 图片重定向缺少 Location", true)
                    })?;
                let next = current
                    .join(loc)
                    .map_err(|_| JobError::job("NETWORK", "JMComic 图片重定向地址无效", true))?;
                if current.scheme() == "https" && next.scheme() != "https" {
                    return Err(JobError::job("NETWORK", "JMComic 图片重定向不安全", true));
                }
                current = next;
                continue;
            }
            return Ok(resp);
        }
        Err(JobError::job("NETWORK", "JMComic 图片重定向失败", true))
    }

    pub async fn get_manga(&self, reference: &str) -> Result<Manga, JobError> {
        let album_id = parse_photo_id(reference)?;
        let data = self.api_get_json(&format!("/album?id={album_id}")).await?;
        let title = data
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| JobError::job("JM_METADATA", "JMComic 漫画缺少标题", false))?
            .to_string();

        let extract_str_list = |key: &str| -> Vec<String> {
            match data.get(key) {
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect(),
                Some(Value::String(s)) if !s.trim().is_empty() => vec![s.clone()],
                _ => vec![],
            }
        };

        let authors = extract_str_list("author");
        let mut combined_tags: Vec<String> = Vec::new();
        for field in ["actors", "characters", "works", "tags"] {
            for tag in normalize_tags(extract_str_list(field)) {
                if !combined_tags.contains(&tag) {
                    combined_tags.push(tag);
                }
            }
        }
        let tags = normalize_tags(combined_tags);

        let mut chapters = Vec::new();
        if let Some(series) = data.get("series").and_then(|v| v.as_array()) {
            for (idx, item) in series.iter().enumerate() {
                let cid = item
                    .get("id")
                    .and_then(|v| {
                        v.as_str()
                            .map(String::from)
                            .or_else(|| v.as_u64().map(|n| n.to_string()))
                    })
                    .unwrap_or_default();
                if cid.is_empty() {
                    continue;
                }
                let raw_name = item
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                let sort_label = item
                    .get("sort")
                    .and_then(|v| {
                        v.as_str()
                            .map(String::from)
                            .or_else(|| v.as_u64().map(|n| n.to_string()))
                    })
                    .unwrap_or_else(|| (idx + 1).to_string());
                let ch_title = if raw_name.is_empty() {
                    format!("第 {sort_label} 话")
                } else {
                    raw_name.to_string()
                };
                chapters.push(Chapter {
                    source_id: cid,
                    ordinal: (idx + 1) as i64,
                    title: ch_title,
                    pages: vec![],
                    telegraph_url: None,
                });
            }
        }
        if chapters.is_empty() {
            chapters.push(Chapter {
                source_id: album_id.to_string(),
                ordinal: 1,
                title: title.clone(),
                pages: vec![],
                telegraph_url: None,
            });
        }

        Ok(Manga {
            source: "jmcomic".to_string(),
            source_id: album_id.to_string(),
            title,
            authors,
            chapters,
            cover_url: None,
            tags,
            index_url: None,
        })
    }

    pub async fn get_pages(&self, chapter_id: &str) -> Result<Vec<Page>, JobError> {
        let photo_id = parse_photo_id(chapter_id)?;
        let detail = self.get_photo_detail(photo_id).await?;
        let pages = detail
            .images
            .iter()
            .enumerate()
            .map(|(idx, filename)| Page {
                number: (idx + 1) as u32,
                url: format!("jm:{}:{}", detail.photo_id, idx),
                expected_name: Some(filename.clone()),
            })
            .collect();
        Ok(pages)
    }

    /// Stream raw image bytes directly to `destination` and return the required descramble
    /// segment count (`0` for unscrambled/GIF images). Descrambling runs in the single-page
    /// optimize pass so each JMComic page is decoded and encoded only ONCE.
    pub async fn download(
        &self,
        page: &Page,
        destination: &Path,
        max_bytes: u64,
    ) -> Result<usize, JobError> {
        let (photo_id, index) = parse_page_ref(&page.url)?;
        let detail = self.get_photo_detail(photo_id).await?;
        let filename = detail
            .images
            .get(index)
            .ok_or_else(|| JobError::job("JM_PAGES", "JMComic 图片索引超出章节页数", false))?
            .clone();

        let segments = get_num(detail.photo_id, detail.scramble_id, &filename);
        let image_domains = self.state.lock().await.image_domains.clone();
        let mut downloaded = false;
        let mut last_err: Option<JobError> = None;

        for domain in image_domains {
            let url = format!(
                "https://{domain}/media/photos/{}/{filename}",
                detail.photo_id
            );
            let resp = match self.fetch_image_with_redirects(&url).await {
                Ok(r) => r,
                Err(e) => {
                    last_err = Some(e);
                    continue;
                }
            };
            let status = resp.status().as_u16();
            if status == 429 {
                return Err(JobError::job("RATE_LIMIT", "JMComic 图片请求被限流", true));
            }
            if status >= 500 {
                last_err = Some(JobError::job(
                    "SERVER_ERROR",
                    format!("JMComic 图床服务异常 ({domain}): HTTP {status}"),
                    true,
                ));
                continue;
            }
            if matches!(status, 404 | 410) {
                let not_found_err = JobError::job(
                    "JM_NOT_FOUND",
                    format!("JMComic 图片不存在 ({domain}): HTTP {status}"),
                    false,
                );
                if !last_err.as_ref().is_some_and(JobError::retryable) {
                    last_err = Some(not_found_err);
                }
                continue;
            }
            if status != 200 {
                last_err = Some(JobError::job(
                    "JM_HTTP",
                    format!("JMComic 图片返回异常状态 ({domain}): HTTP {status}"),
                    true,
                ));
                continue;
            }

            match stream_response_to_file(resp, destination, max_bytes, "JMComic").await {
                Ok(0) => {
                    let _ = tokio::fs::remove_file(destination).await;
                    last_err = Some(JobError::job("BAD_IMAGE", "JMComic 返回了空图片", true));
                    continue;
                }
                Ok(_) => {
                    let mut st = self.state.lock().await;
                    if let Some(pos) = st.image_domains.iter().position(|d| d == &domain) {
                        if pos > 0 {
                            let item = st.image_domains.remove(pos);
                            st.image_domains.insert(0, item);
                        }
                    }
                    downloaded = true;
                    break;
                }
                Err(e) => {
                    let _ = tokio::fs::remove_file(destination).await;
                    if matches!(e.code(), "SIZE_LIMIT" | "FILESYSTEM") {
                        return Err(e);
                    }
                    last_err = Some(e);
                }
            }
        }

        if !downloaded {
            return Err(last_err
                .unwrap_or_else(|| JobError::job("NETWORK", "JMComic 无可用图床域名", true)));
        }

        Ok(segments)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockEncrypt;
    use image::Rgb;

    #[test]
    fn parses_refs_and_domains() {
        assert_eq!(parse_photo_id("543210").unwrap(), 543210);
        assert_eq!(parse_photo_id("JM12345").unwrap(), 12345);
        assert_eq!(
            parse_photo_id("https://18comic.vip/photo/98765/").unwrap(),
            98765
        );
        assert!(parse_photo_id("0").is_err());
        assert!(parse_photo_id("abc").is_err());

        assert_eq!(parse_page_ref("jm:543210:0").unwrap(), (543210, 0));
        assert_eq!(parse_page_ref("jm:543210:23").unwrap(), (543210, 23));
        assert!(parse_page_ref("https://example.com/1.jpg").is_err());
        assert!(parse_page_ref("jm:abc:1").is_err());

        assert_eq!(
            normalize_domain("https://cdn-msp.example.com/media/"),
            Some("cdn-msp.example.com".to_string())
        );
        assert!(normalize_domain("not a domain").is_none());
    }

    #[test]
    fn generates_token_and_decrypts_aes_ecb_payload() {
        let ts = 1_700_000_000u64;
        let (token, param) = make_token_headers(ts, APP_TOKEN_SECRET);
        assert_eq!(token.len(), 32);
        assert_eq!(token, md5_hex(&format!("{ts}{APP_TOKEN_SECRET}")));
        assert_eq!(param, format!("{ts},{APP_VERSION}"));

        let plaintext = br#"{"images":["00001.webp","00002.webp"],"scramble_id":220980}"#;
        let key_hex = md5_hex(&format!("{ts}{APP_DATA_SECRET}"));
        let key: &[u8; 32] = key_hex.as_bytes().try_into().unwrap();

        let pad = 16 - (plaintext.len() % 16);
        let mut buf = plaintext.to_vec();
        buf.resize(plaintext.len() + pad, pad as u8);
        let cipher = Aes256::new(GenericArray::from_slice(key));
        for chunk in buf.as_chunks_mut::<16>().0 {
            cipher.encrypt_block(GenericArray::from_mut_slice(chunk));
        }
        let encoded = BASE64_STANDARD.encode(&buf);

        let decoded = decode_resp_data(&encoded, &ts.to_string(), APP_DATA_SECRET).unwrap();
        assert_eq!(decoded.as_bytes(), plaintext);
    }

    #[test]
    fn computes_get_num_across_all_thresholds() {
        assert_eq!(get_num(100_000, 220_980, "00001.webp"), 0);
        assert_eq!(get_num(500_000, 220_980, "00001.gif"), 0);
        assert_eq!(get_num(220_980, 220_980, "00001.jpg"), 10);
        assert_eq!(get_num(268_849, 220_980, "00001.webp"), 10);

        let hash_mid = md5_hex("30000000001");
        let expected_mid = ((hash_mid.as_bytes()[31] as u64 % 10) * 2 + 2) as usize;
        assert_eq!(get_num(300_000, 220_980, "00001.webp"), expected_mid);

        let hash_new = md5_hex("50000000001");
        let expected_new = ((hash_new.as_bytes()[31] as u64 % 8) * 2 + 2) as usize;
        assert_eq!(get_num(500_000, 220_980, "00001.webp"), expected_new);
    }

    #[test]
    fn descrambles_reversed_horizontal_strips_with_remainder() {
        // Height 11, 3 segments => step=3, remainder=2.
        // Original logical rows 0..11 encoded with row y filled with color [y, 0, 0].
        // Scrambled layout (bottom-to-top):
        //   top strip in scrambled (y=0..3)   = orig rows 8..11
        //   mid strip in scrambled (y=3..6)   = orig rows 5..8
        //   bottom strip in scrambled (y=6..11) = orig rows 0..5 (step+remainder=5 rows)
        let width = 4u32;
        let height = 11u32;
        let mut scrambled = RgbImage::new(width, height);
        let order = [8u32, 9, 10, 5, 6, 7, 0, 1, 2, 3, 4];
        for (dst_y, orig_y) in order.iter().enumerate() {
            for x in 0..width {
                scrambled.put_pixel(x, dst_y as u32, Rgb([*orig_y as u8, 10, 20]));
            }
        }

        let restored = descramble_rgb_image(&scrambled, 3);
        for y in 0..height {
            assert_eq!(restored.get_pixel(0, y), &Rgb([y as u8, 10, 20]));
        }
    }

    #[test]
    fn parses_domain_server_payload_with_bom_and_encryption() {
        let plaintext = br#"{"Server":["www.fresh-api.example","cdn.second.example"]}"#;
        let key_hex = md5_hex(API_DOMAIN_SERVER_SECRET);
        let key: &[u8; 32] = key_hex.as_bytes().try_into().unwrap();
        let pad = 16 - (plaintext.len() % 16);
        let mut buf = plaintext.to_vec();
        buf.resize(plaintext.len() + pad, pad as u8);
        let cipher = Aes256::new(GenericArray::from_slice(key));
        for chunk in buf.as_chunks_mut::<16>().0 {
            cipher.encrypt_block(GenericArray::from_mut_slice(chunk));
        }
        let encoded = format!("\u{feff} {}\n", BASE64_STANDARD.encode(&buf));
        let domains = parse_domain_server_payload(&encoded);
        assert_eq!(domains, vec!["www.fresh-api.example", "cdn.second.example"]);
    }

    #[test]
    fn distinguishes_html_404_from_jm_json_404() {
        match parse_api_json_response("dead.example", 404, 1, b"<html>404 Not Found</html>") {
            ApiJsonOutcome::Retry(err) => assert_eq!(err.code(), "JM_API_404"),
            other => panic!("expected retryable non-json 404, got {other:?}"),
        }
        match parse_api_json_response(
            "api.example",
            200,
            1,
            br#"{"code":"404","errorMsg":"not found"}"#,
        ) {
            ApiJsonOutcome::NotFound { domain, msg, .. } => {
                assert_eq!(domain, "api.example");
                assert_eq!(msg, "not found");
            }
            other => panic!("expected json NotFound, got {other:?}"),
        }
        match parse_api_json_response("cf.example", 200, 1, b"<html>Challenge</html>") {
            ApiJsonOutcome::Retry(err) => assert_eq!(err.code(), "JM_API"),
            other => panic!("expected retryable invalid json, got {other:?}"),
        }
    }

    #[test]
    fn descrambles_dynamic_luma_and_part_file() {
        use image::codecs::jpeg::JpegEncoder;
        use image::ExtendedColorType;
        use std::fs::File;
        use std::io::{BufWriter, Write};

        let dir = std::env::temp_dir().join("ht_jm_part_opt_test");
        let _ = std::fs::create_dir_all(&dir);
        let part_path = dir.join("000001.part");

        let img = RgbImage::from_pixel(4, 10, Rgb([12, 34, 56]));
        {
            let file = File::create(&part_path).unwrap();
            let mut writer = BufWriter::new(file);
            let mut enc = JpegEncoder::new_with_quality(&mut writer, 90);
            enc.encode(img.as_raw(), 4, 10, ExtendedColorType::Rgb8)
                .unwrap();
            writer.flush().unwrap();
        }

        let ext = crate::detect_image_ext(&part_path, 1024 * 1024, 1000).unwrap();
        assert_eq!(ext, ".jpg");

        let gray = GrayImage::from_fn(2, 6, |_x, y| image::Luma([y as u8]));
        let out = descramble_dynamic_image(DynamicImage::ImageLuma8(gray), 2);
        assert!(matches!(out, DynamicImage::ImageLuma8(_)));
        let restored = out.to_luma8();
        assert_eq!(restored.get_pixel(0, 0)[0], 3);
        assert_eq!(restored.get_pixel(0, 3)[0], 0);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
