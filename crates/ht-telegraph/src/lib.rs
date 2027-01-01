use futures_util::StreamExt;
use ht_core::{manga_display_id, source_display_name, JobError};
use ht_storage::{upload_catbox, upload_telegraph_proxy, MultiStorage, S3Client};
use regex::Regex;
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::{Mutex, Semaphore};
use tracing::{debug, info, warn};
use url::Url;
use uuid::Uuid;

const TELEGRAM_BOT_UA: &str = "TelegramBot (like TwitterBot)";

fn flood_wait_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)FLOOD_WAIT_?(\d+)?").unwrap())
}

fn meta_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)<meta\b[^>]*>").unwrap())
}

fn og_image_prop_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)\bproperty=["']og:image["']"#).unwrap())
}

fn meta_content_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)\bcontent=["']([^"']+)["']"#).unwrap())
}

fn img_src_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)<img\b[^>]*\bsrc=["']([^"']+)["']"#).unwrap())
}

fn unescape_basic(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';').filter(|&i| i > 0 && i <= 10) {
            let ent = &after[..semi];
            let decoded = match ent {
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "amp" => Some('&'),
                "nbsp" => Some(' '),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => u32::from_str_radix(&ent[2..], 16)
                    .ok()
                    .filter(|&v| v != 0)
                    .and_then(char::from_u32),
                _ if ent.starts_with('#') => ent[1..]
                    .parse::<u32>()
                    .ok()
                    .filter(|&v| v != 0)
                    .and_then(char::from_u32),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

#[derive(Debug, Default, Clone, Copy)]
struct SafeWarmResolver;

impl reqwest::dns::Resolve for SafeWarmResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?;
            let mut out = Vec::new();
            for addr in addrs {
                if !ht_core::security::is_public_ip(addr.ip()) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("拒绝连接到非公网地址: {}", addr.ip()),
                    )) as Box<dyn std::error::Error + Send + Sync>);
                }
                out.push(addr);
            }
            if out.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("域名无可用解析结果: {host}"),
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            let iter: reqwest::dns::Addrs = Box::new(out.into_iter());
            Ok(iter)
        })
    }
}

fn safe_warm_client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        Client::builder()
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(10))
            .pool_max_idle_per_host(4)
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(Arc::new(SafeWarmResolver))
            .build()
            .unwrap_or_else(|_| Client::new())
    })
}

pub fn extract_telegraph_path(path_or_url: &str) -> String {
    let raw = path_or_url.trim();
    if raw.is_empty() || raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return String::new();
    }
    let clean = if raw.contains("://") {
        let Ok(parsed) = Url::parse(raw) else {
            return String::new();
        };
        if !matches!(parsed.scheme(), "http" | "https")
            || parsed.host_str().map(|h| h.to_ascii_lowercase()).as_deref() != Some("telegra.ph")
        {
            return String::new();
        }
        parsed.path().trim_matches('/').to_string()
    } else {
        raw.split('?')
            .next()
            .unwrap_or("")
            .split('#')
            .next()
            .unwrap_or("")
            .trim_matches('/')
            .to_string()
    };
    if clean.is_empty() || clean.contains('/') || clean == "." || clean == ".." {
        return String::new();
    }
    clean
}

pub fn is_valid_telegraph_url(value: &str) -> Option<String> {
    let v = value.trim();
    if v.is_empty() || v.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let parsed = Url::parse(v).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().map(|h| h.to_ascii_lowercase()).as_deref() != Some("telegra.ph")
    {
        return None;
    }
    let path = parsed.path().trim_end_matches('/');
    let slug = path.strip_prefix('/')?;
    if slug.is_empty()
        || slug.contains('/')
        || slug.contains('\\')
        || slug.contains('<')
        || slug.contains('>')
        || slug.contains('\'')
        || slug.contains('"')
        || slug == "."
        || slug == ".."
    {
        return None;
    }
    Some(format!("https://telegra.ph{path}"))
}

pub fn flood_wait_seconds(error_msg: &str, attempt: usize) -> Option<u64> {
    if !error_msg.to_ascii_uppercase().contains("FLOOD_WAIT") {
        return None;
    }
    let raw = flood_wait_re()
        .captures(error_msg)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<u64>().ok())
        .unwrap_or(((attempt + 1) * 2) as u64);
    Some(raw.clamp(1, 120))
}

fn percent_encoded_len(text: &str) -> usize {
    let mut len = 0usize;
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'~') {
            len += 1;
        } else {
            len += 3;
        }
    }
    len
}

pub fn trim_to_slug_budget(
    head: &str,
    suffix: &str,
    max_len: usize,
    max_slug_bytes: usize,
) -> String {
    let candidate = if !head.trim().is_empty() {
        format!("{}{suffix}", head.trim_end())
    } else {
        suffix.trim().to_string()
    };
    if candidate.chars().count() <= max_len && percent_encoded_len(&candidate) <= max_slug_bytes {
        return candidate;
    }
    let head_chars: Vec<char> = head.chars().collect();
    if !suffix.is_empty()
        && suffix.chars().count() < max_len
        && percent_encoded_len(suffix) < max_slug_bytes
    {
        let mut lo = 0usize;
        let mut hi = head_chars.len().min(max_len - suffix.chars().count());
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let prefix: String = head_chars[..mid].iter().collect();
            let trial = format!("{}{suffix}", prefix.trim_end());
            if trial.chars().count() <= max_len && percent_encoded_len(&trial) <= max_slug_bytes {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        return if lo > 0 {
            let prefix: String = head_chars[..lo].iter().collect();
            format!("{}{suffix}", prefix.trim_end())
        } else {
            suffix.trim_start_matches([' ', '-']).to_string()
        };
    }

    let combined: Vec<char> = format!("{head}{suffix}").trim().chars().collect();
    let mut lo = 0usize;
    let mut hi = combined.len().min(max_len);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let trial: String = combined[..mid].iter().collect();
        let trial_trimmed = trial.trim_end();
        if trial_trimmed.chars().count() <= max_len
            && percent_encoded_len(trial_trimmed) <= max_slug_bytes
        {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let out: String = combined[..lo].iter().collect();
    let out = out.trim_end().to_string();
    if out.is_empty() {
        combined.into_iter().take(1).collect()
    } else {
        out
    }
}

pub fn format_chapter_page_title(manga_title: &str, chapter_title: &str, ordinal: i64) -> String {
    let m = manga_title.split_whitespace().collect::<Vec<_>>().join(" ");
    let c = chapter_title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let generic = [
        format!("第{ordinal}话"),
        format!("第 {ordinal} 话"),
        format!("第{ordinal}話"),
        format!("第 {ordinal} 話"),
        "全本".to_string(),
        "单行本".to_string(),
    ];
    let fallback = format!("第{ordinal}话");
    let (head, suffix) =
        if c.is_empty() || c == m || m.starts_with(&c) || generic.iter().any(|g| g == &c) {
            (m, format!(" - 第{ordinal}话"))
        } else if c.starts_with(&m) {
            (c, String::new())
        } else {
            let h = if !m.is_empty() {
                format!("{m} - 第{ordinal}话 {c}").trim().to_string()
            } else {
                c
            };
            (h, String::new())
        };
    if head.is_empty() && suffix.is_empty() {
        return fallback;
    }
    let res = trim_to_slug_budget(&head, &suffix, 64, 180);
    if res.is_empty() {
        fallback
    } else {
        res
    }
}

pub fn extract_og_image(page_html: &str) -> Option<String> {
    for m in meta_tag_re().find_iter(page_html) {
        let tag = m.as_str();
        if !og_image_prop_re().is_match(tag) {
            continue;
        }
        if let Some(caps) = meta_content_re().captures(tag) {
            let url = unescape_basic(&caps[1]).trim().to_string();
            if url.starts_with("http://") || url.starts_with("https://") {
                return Some(url);
            }
        }
    }
    None
}

pub fn extract_img_srcs(page_html: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for caps in img_src_re().captures_iter(page_html) {
        let url = unescape_basic(&caps[1]).trim().to_string();
        if (url.starts_with("http://") || url.starts_with("https://")) && seen.insert(url.clone()) {
            out.push(url);
        }
    }
    out
}

pub fn extract_node_images(nodes: &Value) -> Vec<String> {
    fn walk(node: &Value, seen: &mut HashSet<String>, out: &mut Vec<String>) {
        match node {
            Value::Array(arr) => {
                for item in arr {
                    walk(item, seen, out);
                }
            }
            Value::Object(map) => {
                if map
                    .get("tag")
                    .and_then(|v| v.as_str())
                    .map(|s| s.eq_ignore_ascii_case("img"))
                    .unwrap_or(false)
                {
                    if let Some(src) = map
                        .get("attrs")
                        .and_then(|a| a.get("src"))
                        .and_then(|s| s.as_str())
                        .map(str::trim)
                    {
                        if (src.starts_with("http://") || src.starts_with("https://"))
                            && seen.insert(src.to_string())
                        {
                            out.push(src.to_string());
                        }
                    }
                }
                if let Some(children) = map.get("children") {
                    walk(children, seen, out);
                }
            }
            _ => {}
        }
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    walk(nodes, &mut seen, &mut out);
    out
}

async fn read_bounded(resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err("SIZE_LIMIT: response body exceeds limit".to_string());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

async fn drain_bounded(resp: reqwest::Response, max_bytes: usize) -> bool {
    let mut total = 0usize;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else {
            return false;
        };
        total = total.saturating_add(chunk.len());
        if total >= max_bytes {
            break;
        }
    }
    true
}

fn is_http_url(raw: &str) -> bool {
    Url::parse(raw)
        .map(|u| {
            matches!(u.scheme(), "http" | "https")
                && u.host_str().is_some()
                && u.username().is_empty()
                && u.password().is_none()
        })
        .unwrap_or(false)
}

async fn is_safe_warm_url(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return false;
    }
    let port_ok = matches!(
        (parsed.scheme(), parsed.port()),
        ("https", None | Some(443)) | ("http", None | Some(80))
    );
    if !port_ok {
        return false;
    }
    let Some(url::Host::Domain(host)) = parsed.host() else {
        return false;
    };
    if !ht_core::security::is_safe_public_hostname(host) {
        return false;
    }
    let port = parsed.port_or_known_default().unwrap_or(443);
    let safe = match tokio::net::lookup_host((host, port)).await {
        Ok(addrs) => {
            let mut saw_any = false;
            let mut all_public = true;
            for addr in addrs {
                saw_any = true;
                if !ht_core::security::is_public_ip(addr.ip()) {
                    all_public = false;
                    break;
                }
            }
            saw_any && all_public
        }
        Err(_) => false,
    };
    safe
}

async fn get_safe_with_redirects(
    http: &Client,
    initial_url: &str,
    max_redirects: usize,
) -> Option<reqwest::Response> {
    let mut current = Url::parse(initial_url).ok()?;
    for hops in 0..=max_redirects {
        if !is_safe_warm_url(current.as_str()).await {
            return None;
        }
        let resp = http
            .get(current.clone())
            .header("User-Agent", TELEGRAM_BOT_UA)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .ok()?;
        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if hops == max_redirects {
                return None;
            }
            let loc = resp.headers().get("location")?.to_str().ok()?;
            let next = current.join(loc).ok()?;
            if current.scheme() == "https" && next.scheme() != "https" {
                return None;
            }
            current = next;
            continue;
        }
        return Some(resp);
    }
    None
}

pub async fn warm_telegraph_preview(_http: &Client, page_url: &str) -> bool {
    let http = safe_warm_client();
    let mut page_ok = false;
    let mut og_image: Option<String> = None;
    let mut html_text = String::new();

    for attempt in 0..3 {
        if let Some(resp) = get_safe_with_redirects(http, page_url, 4).await {
            if resp.status().as_u16() == 200 {
                if let Ok(bytes) = read_bounded(resp, 2 * 1024 * 1024).await {
                    html_text = String::from_utf8_lossy(&bytes).into_owned();
                    page_ok = true;
                    og_image = extract_og_image(&html_text);
                    if og_image.is_some() {
                        break;
                    }
                }
            }
        }
        if attempt < 2 {
            tokio::time::sleep(Duration::from_millis(500 * (attempt + 1) as u64)).await;
        }
    }

    if !page_ok {
        warn!(url = %page_url, "warm_telegraph_page_unready");
        return false;
    }

    async fn fetch_img(http: &Client, url: &str, retries: usize) -> bool {
        for attempt in 0..=retries {
            if let Some(resp) = get_safe_with_redirects(http, url, 4).await {
                let status = resp.status().as_u16();
                let ct = resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if status != 200 || !(ct.is_empty() || ct.starts_with("image/")) {
                    if attempt < retries {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        continue;
                    }
                    warn!(url = %url, status = status, content_type = %ct, "warm_telegraph_image_bad_response");
                    return false;
                }
                return drain_bounded(resp, 8 * 1024 * 1024).await;
            }
            if attempt < retries {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
        warn!(url = %url, "warm_telegraph_image_unreachable");
        false
    }

    let mut cover_ok = true;
    if let Some(ref cover) = og_image {
        cover_ok = fetch_img(http, cover, 1).await;
        if !cover_ok {
            warn!(url = %page_url, cover = %cover, "warm_telegraph_cover_failed");
        }
    } else {
        warn!(url = %page_url, "warm_telegraph_missing_og_image");
    }

    let extra: Vec<String> = extract_img_srcs(&html_text)
        .into_iter()
        .filter(|u| Some(u) != og_image.as_ref())
        .collect();
    let mut extras_ok = true;
    if !extra.is_empty() {
        let sem = Arc::new(Semaphore::new(8));
        let mut join_set = tokio::task::JoinSet::new();
        for u in extra {
            let http = http.clone();
            let sem = sem.clone();
            join_set.spawn(async move {
                let _permit = sem.acquire().await.ok()?;
                Some(fetch_img(&http, &u, 0).await)
            });
        }
        while let Some(res) = join_set.join_next().await {
            if let Ok(Some(false)) = res {
                extras_ok = false;
            }
        }
    }
    cover_ok && extras_ok
}

#[derive(Debug, Clone)]
pub struct ChapterPageResult {
    pub primary_url: String,
    pub all_urls: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct IndexChapterLink {
    pub ordinal: i64,
    pub title: String,
    pub telegraph_url: String,
}

#[derive(Clone)]
pub struct TelegraphClient {
    http: Client,
    pub api_url: String,
    pub upload_url: String,
    initial_token: String,
    token_state: Arc<Mutex<Option<String>>>,
    token_ready: Arc<AtomicBool>,
    pub author_name: String,
    pub author_url: String,
    pub token_file: Option<PathBuf>,
    pub catbox_userhash: String,
    pub s3: Option<S3Client>,
    pub storage: Option<MultiStorage>,
    pub max_images_per_page: usize,
}

impl TelegraphClient {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        api_url: &str,
        upload_url: &str,
        access_token: &str,
        author_name: &str,
        author_url: &str,
        token_file: Option<PathBuf>,
        catbox_userhash: &str,
        s3: Option<S3Client>,
        max_images_per_page: usize,
    ) -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| Client::new());
        let initial = access_token.trim().to_string();
        let ready = !initial.is_empty();
        let state = if ready {
            Some(initial.clone())
        } else {
            None
        };
        Self {
            http,
            api_url: api_url.trim_end_matches('/').to_string(),
            upload_url: {
                let u = upload_url.trim();
                if u.is_empty() {
                    "https://catbox.moe/user/api.php".to_string()
                } else {
                    u.to_string()
                }
            },
            initial_token: initial,
            token_state: Arc::new(Mutex::new(state)),
            token_ready: Arc::new(AtomicBool::new(ready)),
            author_name: author_name.to_string(),
            author_url: author_url.to_string(),
            token_file,
            catbox_userhash: catbox_userhash.trim().to_string(),
            s3,
            storage: None,
            max_images_per_page: max_images_per_page.max(1),
        }
    }

    pub fn with_storage(mut self, storage: MultiStorage) -> Self {
        self.storage = Some(storage);
        self
    }

    pub fn http(&self) -> &Client {
        &self.http
    }

    pub async fn has_token_ready(&self) -> bool {
        if !self.initial_token.is_empty() || self.token_ready.load(Ordering::SeqCst) {
            return true;
        }
        if let Some(ref p) = self.token_file {
            if let Ok(m) = tokio::fs::symlink_metadata(p).await {
                if !m.file_type().is_symlink() && m.is_file() && m.len() > 0 && m.len() <= 4096 {
                    if let Ok(s) = tokio::fs::read_to_string(p).await {
                        if !s.trim().is_empty() {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    pub async fn ensure_token(&self) -> Result<String, JobError> {
        let mut guard = self.token_state.lock().await;
        if let Some(ref t) = *guard {
            self.token_ready.store(true, Ordering::SeqCst);
            return Ok(t.clone());
        }
        let token = self.load_or_create_token().await?;
        *guard = Some(token.clone());
        self.token_ready.store(true, Ordering::SeqCst);
        Ok(token)
    }

    async fn load_or_create_token(&self) -> Result<String, JobError> {
        if let Some(ref path) = self.token_file {
            if let Ok(meta) = tokio::fs::symlink_metadata(path).await {
                if meta.file_type().is_symlink() {
                    return Err(JobError::job(
                        "TELEGRAPH_ERROR",
                        "Telegraph 令牌文件不能是符号链接",
                        false,
                    ));
                }
                if meta.is_file() {
                    let content = tokio::fs::read_to_string(path).await.unwrap_or_default();
                    let trimmed = content.trim().to_string();
                    if !trimmed.is_empty() {
                        return Ok(trimmed);
                    }
                }
            }
        }

        info!(author = %self.author_name, "creating_telegraph_account");
        let payload = json!({
            "short_name": self.author_name.chars().take(32).collect::<String>(),
            "author_name": self.author_name.chars().take(128).collect::<String>(),
            "author_url": self.author_url.chars().take(512).collect::<String>(),
        });
        let resp = self
            .http
            .post(format!("{}/createAccount", self.api_url))
            .json(&payload)
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|e| {
                JobError::job(
                    "TELEGRAPH_ERROR",
                    format!("创建 Telegraph 账号网络失败: {e}"),
                    true,
                )
            })?;
        let status = resp.status();
        let body = read_bounded(resp, 64 * 1024).await.map_err(|e| {
            JobError::job(
                "TELEGRAPH_ERROR",
                format!("创建 Telegraph 账号读取响应失败: {e}"),
                true,
            )
        })?;
        if !status.is_success() {
            let text = String::from_utf8_lossy(&body);
            let retryable = status.as_u16() == 429 || status.is_server_error();
            return Err(JobError::job(
                "TELEGRAPH_ERROR",
                format!(
                    "创建 Telegraph 账号失败 HTTP {status}: {}",
                    text.chars().take(200).collect::<String>()
                ),
                retryable,
            ));
        }
        let data: Value = serde_json::from_slice(&body).map_err(|e| {
            JobError::job(
                "TELEGRAPH_ERROR",
                format!("创建 Telegraph 账号响应无效: {e}"),
                true,
            )
        })?;
        if !data.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
            let err = data
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("未知错误");
            return Err(JobError::job(
                "TELEGRAPH_ERROR",
                format!("创建 Telegraph 账号失败: {err}"),
                true,
            ));
        }
        let token = data
            .get("result")
            .and_then(|r| r.get("access_token"))
            .and_then(|t| t.as_str())
            .ok_or_else(|| {
                JobError::job(
                    "TELEGRAPH_ERROR",
                    "创建 Telegraph 账号缺少 access_token",
                    false,
                )
            })?
            .to_string();

        if let Some(ref path) = self.token_file {
            if let Some(parent) = path.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
                let tmp = parent.join(format!(".telegraph-token-{}", Uuid::new_v4().simple()));
                let dest = path.clone();
                let tok = token.clone();
                let save_res = tokio::task::spawn_blocking(move || -> Result<(), std::io::Error> {
                    use std::io::Write;
                    let mut opts = std::fs::OpenOptions::new();
                    opts.write(true).create_new(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::OpenOptionsExt;
                        opts.mode(0o600);
                    }
                    let mut f = opts.open(&tmp)?;
                    if let Err(e) = f.write_all(tok.as_bytes()).and_then(|()| f.sync_all()) {
                        drop(f);
                        let _ = std::fs::remove_file(&tmp);
                        return Err(e);
                    }
                    drop(f);
                    if let Err(e) = std::fs::rename(&tmp, &dest) {
                        let _ = std::fs::remove_file(&tmp);
                        return Err(e);
                    }
                    Ok(())
                })
                .await;
                match save_res {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => warn!(error = %e, "save_telegraph_token_failed"),
                    Err(e) => warn!(error = %e, "save_telegraph_token_join_failed"),
                }
            }
        }
        Ok(token)
    }

    pub async fn upload_image(
        &self,
        image_path: &Path,
        s3_key: Option<&str>,
    ) -> Result<String, JobError> {
        self.upload_image_with_meta(image_path, None, None, None, None, s3_key)
            .await
    }

    pub async fn upload_image_with_meta(
        &self,
        image_path: &Path,
        storage_id: Option<&str>,
        chapter_ordinal: Option<i64>,
        page_token: Option<&str>,
        version: Option<&str>,
        s3_key: Option<&str>,
    ) -> Result<String, JobError> {
        let img_meta = tokio::fs::symlink_metadata(image_path)
            .await
            .map_err(|_| {
                JobError::job(
                    "TELEGRAPH_ERROR",
                    format!("图片不存在: {}", image_path.display()),
                    false,
                )
            })?;
        if img_meta.file_type().is_symlink() || !img_meta.is_file() {
            return Err(JobError::job(
                "TELEGRAPH_ERROR",
                format!("拒绝上传非法图片路径: {}", image_path.display()),
                false,
            ));
        }
        if let Some(ref multi) = self.storage {
            match multi
                .upload_image(
                    image_path,
                    storage_id,
                    chapter_ordinal,
                    page_token,
                    version,
                    s3_key,
                )
                .await
            {
                Ok(outcome) => {
                    if let Some(url) = outcome.public_url {
                        return Ok(url);
                    }
                    // Local primary succeeded without a public URL (and cloud backup didn't return one):
                    // fall back to HTTP image host so Telegraph receives a valid HTTPS src URL.
                }
                Err(e) => {
                    if multi.is_cloud_enabled() || multi.is_local_enabled() {
                        return Err(e);
                    }
                }
            }
        } else if let Some(ref s3) = self.s3 {
            if s3.is_configured() {
                return s3.upload_file(image_path, s3_key).await;
            }
        }
        let target = {
            let u = self.upload_url.trim();
            if u.is_empty() || u.trim_end_matches('/') == "https://telegra.ph/upload" {
                "https://catbox.moe/user/api.php"
            } else {
                u
            }
        };
        let is_catbox = url::Url::parse(target)
            .ok()
            .is_some_and(|u| {
                u.scheme() == "https"
                    && u.host_str()
                        .is_some_and(|h| h == "catbox.moe" || h.ends_with(".catbox.moe"))
            });
        if is_catbox {
            return upload_catbox(&self.http, target, &self.catbox_userhash, image_path).await;
        }
        match upload_telegraph_proxy(&self.http, target, image_path).await {
            Ok(url) => Ok(url),
            Err(e) => {
                warn!(url = %target, error = %e, "custom_upload_failed_falling_back_to_catbox");
                upload_catbox(
                    &self.http,
                    "https://catbox.moe/user/api.php",
                    &self.catbox_userhash,
                    image_path,
                )
                .await
            }
        }
    }

    async fn post_api(
        &self,
        endpoint: &str,
        payload: &[(&str, String)],
        action_label: &str,
        skip_errors: &[&str],
        retryable_on_error: Option<bool>,
    ) -> Result<Option<Value>, JobError> {
        for attempt in 0..3 {
            match self
                .http
                .post(format!("{}/{endpoint}", self.api_url))
                .form(payload)
                .timeout(Duration::from_secs(60))
                .send()
                .await
            {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let retry_after_hdr = resp
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok());
                    let body = read_bounded(resp, 4 * 1024 * 1024)
                        .await
                        .map_err(|e| {
                            JobError::job(
                                "TELEGRAPH_ERROR",
                                format!("Telegraph {action_label}读取响应失败: {e}"),
                                true,
                            )
                        })?;
                    if status != 200 {
                        let text = String::from_utf8_lossy(&body);
                        if (status == 429 || status >= 500) && attempt < 2 {
                            let wait = retry_after_hdr
                                .unwrap_or(1 + attempt as u64)
                                .clamp(1, 60);
                            tokio::time::sleep(Duration::from_secs(wait)).await;
                            continue;
                        }
                        let retryable = status == 429 || status >= 500;
                        let delay = if status == 429 {
                            retry_after_hdr.unwrap_or(5).clamp(1, 120) as f64
                        } else {
                            0.0
                        };
                        return Err(JobError::job_delay(
                            "TELEGRAPH_ERROR",
                            format!(
                                "Telegraph 操作失败: HTTP {status}: {}",
                                text.chars().take(200).collect::<String>()
                            ),
                            retryable,
                            delay,
                        ));
                    }
                    let data: Value = serde_json::from_slice(&body).map_err(|e| {
                        JobError::job(
                            "TELEGRAPH_ERROR",
                            format!("Telegraph {action_label}响应无效: {e}"),
                            true,
                        )
                    })?;
                    if !data.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                        let err_msg = data
                            .get("error")
                            .and_then(|v| v.as_str())
                            .unwrap_or("未知错误");
                        if skip_errors.iter().any(|e| err_msg.contains(e)) {
                            debug!(endpoint = %endpoint, error = %err_msg, "telegraph_error_skipped");
                            return Ok(None);
                        }
                        let flood_wait = flood_wait_seconds(err_msg, attempt);
                        if let Some(wait) = flood_wait {
                            if attempt < 2 {
                                info!(endpoint = %endpoint, wait = wait, "telegraph_flood_wait");
                                tokio::time::sleep(Duration::from_secs(wait)).await;
                                continue;
                            }
                        }
                        let retryable = retryable_on_error
                            .unwrap_or_else(|| flood_wait.is_some());
                        return Err(JobError::job_delay(
                            "TELEGRAPH_ERROR",
                            format!("Telegraph {action_label}失败: {err_msg}"),
                            retryable,
                            flood_wait.unwrap_or(0) as f64,
                        ));
                    }
                    return Ok(Some(data));
                }
                Err(e) => {
                    if attempt == 2 {
                        return Err(JobError::job(
                            "TELEGRAPH_ERROR",
                            format!("Telegraph {action_label}网络失败: {e}"),
                            true,
                        ));
                    }
                    tokio::time::sleep(Duration::from_secs(1 + attempt as u64)).await;
                }
            }
        }
        Err(JobError::job(
            "TELEGRAPH_ERROR",
            format!("Telegraph {action_label}重试耗尽"),
            true,
        ))
    }

    async fn create_placeholder_page_json(
        &self,
        content_json: String,
    ) -> Result<(String, String), JobError> {
        let token = self.ensure_token().await?;
        let temp_title = Uuid::new_v4().to_string();
        let eff_author: String = self.author_name.chars().take(128).collect();
        let eff_author_url: String = self.author_url.chars().take(512).collect();

        let data = self
            .post_api(
                "createPage",
                &[
                    ("access_token", token),
                    ("title", temp_title),
                    ("author_name", eff_author),
                    ("author_url", eff_author_url),
                    ("content", content_json),
                    ("return_content", "false".to_string()),
                ],
                "发布页面",
                &[],
                None,
            )
            .await?
            .ok_or_else(|| JobError::job("TELEGRAPH_ERROR", "发布页面未返回数据", true))?;

        let result = data
            .get("result")
            .ok_or_else(|| JobError::job("TELEGRAPH_ERROR", "发布页面缺少 result 字段", true))?;
        let page_url = result
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| JobError::job("TELEGRAPH_ERROR", "发布页面缺少 url", true))?
            .to_string();
        let page_path = result
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or(&page_url)
            .to_string();
        Ok((page_url, page_path))
    }

    pub async fn create_page(&self, title: &str, content: &Value) -> Result<String, JobError> {
        let final_title: String = {
            let t = title.trim();
            if t.is_empty() {
                "Manga".to_string()
            } else {
                t.chars().take(250).collect()
            }
        };
        let eff_author: String = self.author_name.chars().take(128).collect();
        let eff_author_url: String = self.author_url.chars().take(512).collect();
        let content_json = serde_json::to_string(content).unwrap_or_else(|_| "[]".to_string());
        let (page_url, page_path) = self
            .create_placeholder_page_json(content_json.clone())
            .await?;

        match self
            .edit_page_json(
                &page_path,
                &final_title,
                content_json,
                Some(&eff_author),
                Some(&eff_author_url),
            )
            .await
        {
            Ok(true) => Ok(page_url),
            Ok(false) => {
                warn!(url = %page_url, title = %final_title, "telegraph_title_replace_failed");
                let _ = self.delete_pages(&[page_path]).await;
                Err(JobError::job(
                    "TELEGRAPH_ERROR",
                    "Telegraph 更新页面内容失败",
                    true,
                ))
            }
            Err(e) => {
                warn!(url = %page_url, error = %e, "telegraph_edit_after_create_failed");
                if !e.to_string().to_ascii_uppercase().contains("FLOOD_WAIT") {
                    let _ = self.delete_pages(&[page_path]).await;
                }
                Err(e)
            }
        }
    }

    pub async fn get_page_images(&self, path_or_url: &str) -> Result<Vec<String>, JobError> {
        let clean = extract_telegraph_path(path_or_url);
        if clean.is_empty() {
            return Ok(vec![]);
        }
        let data = self
            .post_api(
                "getPage",
                &[("path", clean), ("return_content", "true".to_string())],
                "读取页面",
                &["PAGE_NOT_FOUND"],
                Some(true),
            )
            .await?;
        let Some(data) = data else {
            return Ok(vec![]);
        };
        let content = data
            .get("result")
            .and_then(|r| r.get("content"))
            .unwrap_or(&Value::Null);
        Ok(extract_node_images(content))
    }

    async fn edit_page_json(
        &self,
        path: &str,
        title: &str,
        content_json: String,
        author_name: Option<&str>,
        author_url: Option<&str>,
    ) -> Result<bool, JobError> {
        let clean = extract_telegraph_path(path);
        if clean.is_empty() {
            return Ok(false);
        }
        let token = self.ensure_token().await?;
        let eff_author: String = author_name
            .unwrap_or(&self.author_name)
            .chars()
            .take(128)
            .collect();
        let eff_author_url: String = author_url
            .unwrap_or(&self.author_url)
            .chars()
            .take(512)
            .collect();
        let final_title: String = {
            let t = title.trim().chars().take(250).collect::<String>();
            if t.is_empty() {
                "Manga".to_string()
            } else {
                t
            }
        };
        let res = self
            .post_api(
                "editPage",
                &[
                    ("access_token", token),
                    ("path", clean),
                    ("title", final_title),
                    ("author_name", eff_author),
                    ("author_url", eff_author_url),
                    ("content", content_json),
                    ("return_content", "false".to_string()),
                ],
                "编辑页面",
                &["PAGE_NOT_FOUND", "ACCESS_DENIED", "PAGE_SAVE_FAILED"],
                Some(true),
            )
            .await?;
        Ok(res.is_some())
    }

    pub async fn edit_page(
        &self,
        path: &str,
        title: &str,
        content: &Value,
        author_name: Option<&str>,
        author_url: Option<&str>,
    ) -> Result<bool, JobError> {
        let content_json = serde_json::to_string(content).unwrap_or_else(|_| "[]".to_string());
        self.edit_page_json(path, title, content_json, author_name, author_url)
            .await
    }

    pub async fn delete_page(&self, path_or_url: &str) -> Result<bool, JobError> {
        let empty = json!([{ "tag": "p", "children": ["该内容已被删除或下架。"] }]);
        self.edit_page(path_or_url, "已删除", &empty, Some(""), Some(""))
            .await
    }

    pub async fn delete_pages(&self, urls: &[String]) -> usize {
        let mut count = 0usize;
        for u in urls {
            match self.delete_page(u).await {
                Ok(true) => count += 1,
                Ok(false) => warn!(url = %u, "delete_telegraph_page_skipped_or_failed"),
                Err(e) => warn!(url = %u, error = %e, "delete_telegraph_page_failed"),
            }
        }
        count
    }

    pub async fn create_chapter_page(
        &self,
        manga_title: &str,
        chapter_title: &str,
        ordinal: i64,
        image_urls: &[String],
    ) -> Result<ChapterPageResult, JobError> {
        if image_urls.is_empty() {
            return Err(JobError::job(
                "TELEGRAPH_ERROR",
                "没有图片可发布到 Telegraph",
                false,
            ));
        }
        let safe_urls: Vec<String> = image_urls
            .iter()
            .filter(|u| is_http_url(u))
            .cloned()
            .collect();
        if safe_urls.is_empty() {
            return Err(JobError::job(
                "TELEGRAPH_ERROR",
                "没有有效的 HTTP(S) 图片可发布到 Telegraph",
                false,
            ));
        }
        let page_title = format_chapter_page_title(manga_title, chapter_title, ordinal);
        let limit = self.max_images_per_page;

        if safe_urls.len() <= limit {
            let nodes: Vec<Value> = safe_urls
                .iter()
                .map(|u| json!({ "tag": "figure", "children": [{ "tag": "img", "attrs": { "src": u } }] }))
                .collect();
            let url = self.create_page(&page_title, &Value::Array(nodes)).await?;
            return Ok(ChapterPageResult {
                primary_url: url.clone(),
                all_urls: vec![url],
            });
        }

        let num_pages = safe_urls.len().div_ceil(limit);
        let suffixes: Vec<String> = if num_pages == 2 {
            vec![" (上)".into(), " (下)".into()]
        } else if num_pages == 3 {
            vec![" (上)".into(), " (中)".into(), " (下)".into()]
        } else {
            (0..num_pages)
                .map(|i| format!(" (第{}/{num_pages}卷)", i + 1))
                .collect()
        };
        let subtitles: Vec<String> = suffixes
            .iter()
            .map(|s| trim_to_slug_budget(&page_title, s, 64, 180))
            .collect();
        let chunks: Vec<&[String]> = safe_urls.chunks(limit).collect();
        let mut chunk_nodes: Vec<Vec<Value>> = chunks
            .iter()
            .map(|chunk| {
                chunk
                    .iter()
                    .map(|u| json!({ "tag": "figure", "children": [{ "tag": "img", "attrs": { "src": u } }] }))
                    .collect()
            })
            .collect();

        let eff_author: String = self.author_name.chars().take(128).collect();
        let eff_author_url: String = self.author_url.chars().take(512).collect();
        let mut page_urls = Vec::with_capacity(num_pages);
        let mut page_paths = Vec::with_capacity(num_pages);
        for (idx, nodes) in chunk_nodes.iter().enumerate() {
            let content_json = serde_json::to_string(nodes).unwrap_or_else(|_| "[]".to_string());
            match self.create_placeholder_page_json(content_json).await {
                Ok((url, path)) => {
                    page_urls.push(url);
                    page_paths.push(path);
                }
                Err(e) => {
                    if !page_paths.is_empty()
                        && !e.to_string().to_ascii_uppercase().contains("FLOOD_WAIT")
                    {
                        let _ = self.delete_pages(&page_paths).await;
                    }
                    return Err(e);
                }
            }
            if idx + 1 < num_pages {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }

        for (idx, ((sub, part_path), img_nodes)) in subtitles
            .iter()
            .zip(page_paths.iter())
            .zip(chunk_nodes.drain(..))
            .enumerate()
        {
            let mut nav_children: Vec<Value> = Vec::new();
            if idx > 0 {
                nav_children.push(json!({
                    "tag": "a", "attrs": { "href": page_urls[idx - 1] }, "children": ["⬅️ 上一卷"]
                }));
            }
            if idx > 0 && idx + 1 < num_pages {
                nav_children.push(json!("  |  "));
            }
            if idx + 1 < num_pages {
                nav_children.push(json!({
                    "tag": "a", "attrs": { "href": page_urls[idx + 1] }, "children": ["➡️ 下一卷"]
                }));
            }
            let nav_bar = json!({ "tag": "p", "children": nav_children });
            let mut full = Vec::with_capacity(img_nodes.len() + 2);
            if idx == 0 {
                full.extend(img_nodes);
                full.push(nav_bar);
            } else {
                full.push(nav_bar.clone());
                full.extend(img_nodes);
                full.push(nav_bar);
            }
            match self
                .edit_page(
                    part_path,
                    sub,
                    &Value::Array(full),
                    Some(&eff_author),
                    Some(&eff_author_url),
                )
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    let _ = self.delete_pages(&page_paths).await;
                    return Err(JobError::job(
                        "TELEGRAPH_ERROR",
                        format!("Telegraph 写入第 {} 卷内容失败", idx + 1),
                        true,
                    ));
                }
                Err(e) => {
                    if !e.to_string().to_ascii_uppercase().contains("FLOOD_WAIT") {
                        let _ = self.delete_pages(&page_paths).await;
                    }
                    return Err(e);
                }
            }
            if idx + 1 < num_pages {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }

        Ok(ChapterPageResult {
            primary_url: page_urls[0].clone(),
            all_urls: page_urls,
        })
    }

    pub async fn create_index_page(
        &self,
        manga_title: &str,
        authors: &[String],
        tags: &[String],
        source_id: &str,
        chapters: &[IndexChapterLink],
        source: &str,
    ) -> Result<String, JobError> {
        let clean = manga_title.split_whitespace().collect::<Vec<_>>().join(" ");
        let page_title = if clean.is_empty() {
            "目录".to_string()
        } else {
            trim_to_slug_budget(&clean, " - 目录", 64, 180)
        };
        let display_id = manga_display_id(source, source_id.trim());
        let source_label = source_display_name(source);
        let authors_text = if authors.is_empty() {
            "未知".to_string()
        } else {
            authors.join(", ")
        };
        let tags_text = if tags.is_empty() {
            "无".to_string()
        } else {
            tags.join(", ")
        };

        let items: Vec<Value> = chapters
            .iter()
            .filter(|ch| is_http_url(&ch.telegraph_url))
            .map(|ch| {
                json!({
                    "tag": "li",
                    "children": [{
                        "tag": "a",
                        "attrs": { "href": ch.telegraph_url },
                        "children": [format!("第 {} 话: {}", ch.ordinal, ch.title)],
                    }]
                })
            })
            .collect();
        if items.is_empty() {
            return Err(JobError::job(
                "TELEGRAPH_ERROR",
                "没有有效的 HTTP(S) 章节链接可生成目录",
                false,
            ));
        }

        let nodes = json!([
            { "tag": "h3", "children": [manga_title] },
            { "tag": "p", "children": [format!("📝 作者: {authors_text}")] },
            { "tag": "p", "children": [format!("🏷 标签: {tags_text}")] },
            { "tag": "p", "children": [format!("🆔 漫画ID: {display_id}")] },
            { "tag": "p", "children": [format!("📖 来源: {source_label}")] },
            { "tag": "hr" },
            { "tag": "h4", "children": ["📖 章节列表"] },
            { "tag": "ol", "children": items },
        ]);

        self.create_page(&page_title, &nodes).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct SlugCase {
        manga_title: String,
        chapter_title: String,
        ordinal: i64,
        expected: String,
    }

    #[test]
    fn golden_telegraph_slug_cases() {
        let raw = include_str!("../../../tests/fixtures/golden/telegraph_slug_cases.json");
        let cases: Vec<SlugCase> = serde_json::from_str(raw).unwrap();
        for c in cases {
            assert_eq!(
                format_chapter_page_title(&c.manga_title, &c.chapter_title, c.ordinal),
                c.expected
            );
        }
    }
}
