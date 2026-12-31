use crate::stream_response_to_file;
use ht_core::JobError;
use ht_core::{normalize_tags, Chapter, Manga, Page};
use regex::Regex;
use reqwest::Client;
use serde_json::Value;
use std::path::Path;
use std::sync::OnceLock;
use url::Url;

const SITE: &str = "https://nhentai.net";
const API: &str = "https://nhentai.net/api/v2";
const USER_AGENT: &str = "Hentai-Telegram-Agent/1.0";
const JSON_LIMIT: usize = 4 * 1024 * 1024;

fn gallery_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/g/([1-9][0-9]{0,15})/?$").unwrap())
}

fn image_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^/?(?:[a-z0-9_-]+/)*[a-z0-9_.-]+\.(?:jpe?g|png|webp|gif)$").unwrap()
    })
}

fn image_server_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^i[0-9]*\.nhentai\.net(?::443)?$").unwrap())
}

pub fn parse_gallery_id(reference: &str) -> Result<String, JobError> {
    let trimmed = reference.trim();
    let stripped = trimmed
        .strip_prefix("nh")
        .or_else(|| trimmed.strip_prefix("NH"))
        .unwrap_or(trimmed);
    if !stripped.is_empty()
        && stripped.len() <= 16
        && stripped.bytes().all(|b| b.is_ascii_digit())
        && !stripped.starts_with('0')
    {
        return Ok(stripped.to_string());
    }
    let parsed = Url::parse(trimmed)
        .map_err(|_| JobError::job("NHENTAI_REF", "无效的 nHentai 画廊链接", false))?;
    if parsed.scheme() != "https" {
        return Err(JobError::job(
            "NHENTAI_REF",
            "仅支持 HTTPS nHentai 链接",
            false,
        ));
    }
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    if host != "nhentai.net" {
        return Err(JobError::job("NHENTAI_REF", "不支持的 nHentai 域名", false));
    }
    let caps = gallery_id_re()
        .captures(parsed.path())
        .ok_or_else(|| JobError::job("NHENTAI_REF", "无法解析 nHentai 画廊编号", false))?;
    Ok(caps[1].to_string())
}

pub fn validate_cdn_origin(server: &str) -> Option<String> {
    let parsed = Url::parse(server).ok()?;
    if parsed.scheme() != "https"
        || (parsed.path() != "" && parsed.path() != "/")
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let netloc = match parsed.port() {
        Some(p) => format!("{host}:{p}"),
        None => host,
    };
    if image_server_re().is_match(&netloc) {
        Some(format!("https://{netloc}"))
    } else {
        None
    }
}

pub struct NHentaiProvider {
    http: Client,
    max_pages: usize,
    api_key: String,
    image_origins: std::sync::Mutex<Vec<String>>,
}

impl NHentaiProvider {
    pub fn new(http: Client, max_pages: usize, api_key: String) -> Self {
        Self {
            http,
            max_pages,
            api_key,
            image_origins: std::sync::Mutex::new(Vec::new()),
        }
    }

    async fn get_json(&self, endpoint: &str) -> Result<Value, JobError> {
        let url = format!("{API}/{endpoint}");
        let mut req = self
            .http
            .get(&url)
            .header("User-Agent", USER_AGENT)
            .header("Accept", "application/json");
        if !self.api_key.is_empty() {
            req = req.header("Authorization", format!("Key {}", self.api_key));
        }

        let resp = req
            .send()
            .await
            .map_err(|e| JobError::job("NETWORK", format!("nHentai 网络连接失败: {e}"), true))?;
        let status = resp.status().as_u16();
        if status == 429 {
            let delay = resp
                .headers()
                .get("Retry-After")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                .map(|d| d.min(86400) as f64)
                .unwrap_or(0.0);
            return Err(JobError::job_delay(
                "RATE_LIMIT",
                "nHentai 请求被限流，请稍后重试",
                true,
                delay,
            ));
        }
        if status >= 500 {
            return Err(JobError::job(
                "SERVER_ERROR",
                "nHentai 服务暂时不可用",
                true,
            ));
        }
        if matches!(status, 401 | 403) || (300..400).contains(&status) {
            return Err(JobError::job(
                "NHENTAI_ACCESS",
                "nHentai 拒绝访问，请检查 NHENTAI_API_KEY 和访问权限",
                false,
            ));
        }
        if matches!(status, 404 | 410) {
            return Err(JobError::job(
                "NHENTAI_NOT_FOUND",
                "nHentai 画廊或图片不存在",
                false,
            ));
        }
        if status != 200 {
            return Err(JobError::job(
                "NHENTAI_HTTP",
                format!("nHentai 返回了意外的 HTTP 状态 {status}"),
                false,
            ));
        }

        let mut resp = resp;
        if resp.content_length().is_some_and(|cl| cl > JSON_LIMIT as u64) {
            return Err(JobError::job(
                "SIZE_LIMIT",
                "nHentai API 响应超出大小限制",
                false,
            ));
        }
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| JobError::job("NETWORK", format!("读取 nHentai 响应失败: {e}"), true))?
        {
            if bytes.len().saturating_add(chunk.len()) > JSON_LIMIT {
                return Err(JobError::job(
                    "SIZE_LIMIT",
                    "nHentai API 响应超出大小限制",
                    false,
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes)
            .map_err(|_| JobError::job("NHENTAI_API", "nHentai API 返回的 JSON 数据无效", false))
    }

    pub async fn get_manga(&self, reference: &str) -> Result<Manga, JobError> {
        let gallery_id = parse_gallery_id(reference)?;
        let gallery_url = format!("{SITE}/g/{gallery_id}/");
        let gallery = self.get_json(&format!("galleries/{gallery_id}")).await?;
        let returned_id = gallery.get("id").and_then(|v| v.as_u64());
        if returned_id.map(|v| v.to_string()).as_deref() != Some(gallery_id.as_str()) {
            return Err(JobError::job(
                "NHENTAI_GALLERY",
                "nHentai 返回了不匹配的画廊编号",
                false,
            ));
        }
        let count_u64 = gallery
            .get("num_pages")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| JobError::job("PAGE_LIMIT", "nHentai 画廊页数无效", false))?;
        let count = usize::try_from(count_u64)
            .map_err(|_| JobError::job("PAGE_LIMIT", "nHentai 画廊页数超出限制", false))?;
        if count == 0 || count > self.max_pages {
            return Err(JobError::job(
                "PAGE_LIMIT",
                "nHentai 画廊页数超出限制或为空",
                false,
            ));
        }
        let titles = gallery
            .get("title")
            .and_then(|v| v.as_object())
            .ok_or_else(|| JobError::job("NHENTAI_GALLERY", "nHentai 画廊缺少标题", false))?;
        let title = ["japanese", "english", "pretty"]
            .into_iter()
            .find_map(|k| {
                titles
                    .get(k)
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .ok_or_else(|| JobError::job("NHENTAI_GALLERY", "nHentai 画廊缺少标题", false))?
            .to_string();
        let tags_arr = gallery
            .get("tags")
            .and_then(|v| v.as_array())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let artists: Vec<String> = tags_arr
            .iter()
            .filter(|t| t.get("type").and_then(|v| v.as_str()) == Some("artist"))
            .filter_map(|t| t.get("name").and_then(|v| v.as_str()).map(String::from))
            .collect();
        let all_tags: Vec<String> = tags_arr
            .iter()
            .filter_map(|t| t.get("name").and_then(|v| v.as_str()).map(String::from))
            .collect();

        Ok(Manga {
            source: "nhentai".to_string(),
            source_id: gallery_id,
            title,
            authors: normalize_tags(artists),
            chapters: vec![Chapter {
                source_id: gallery_url,
                ordinal: 1,
                title: "全本".to_string(),
                pages: vec![],
                telegraph_url: None,
            }],
            cover_url: None,
            tags: normalize_tags(all_tags),
            index_url: None,
        })
    }

    pub async fn get_pages(&self, chapter_id: &str) -> Result<Vec<Page>, JobError> {
        let gallery_id = parse_gallery_id(chapter_id)?;
        let gallery = self.get_json(&format!("galleries/{gallery_id}")).await?;
        let returned_id = gallery.get("id").and_then(|v| v.as_u64());
        if returned_id.map(|v| v.to_string()).as_deref() != Some(gallery_id.as_str()) {
            return Err(JobError::job(
                "NHENTAI_GALLERY",
                "nHentai 返回了不匹配的画廊编号",
                false,
            ));
        }
        let count_u64 = gallery
            .get("num_pages")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| JobError::job("PAGE_LIMIT", "nHentai 画廊页数无效", false))?;
        let count = usize::try_from(count_u64)
            .map_err(|_| JobError::job("PAGE_LIMIT", "nHentai 画廊页数超出限制", false))?;
        if count == 0 || count > self.max_pages {
            return Err(JobError::job(
                "PAGE_LIMIT",
                "nHentai 画廊页数超出限制或为空",
                false,
            ));
        }

        let cdn = self.get_json("cdn").await?;
        let origins: Vec<String> = cdn
            .get("image_servers")
            .and_then(|v| v.as_array())
            .map(|arr| {
                let mut out = Vec::new();
                for item in arr {
                    if let Some(o) = item.as_str().and_then(validate_cdn_origin) {
                        if !out.contains(&o) {
                            out.push(o);
                        }
                    }
                }
                out
            })
            .unwrap_or_default();
        if origins.is_empty() {
            return Err(JobError::job(
                "NHENTAI_CDN",
                "nHentai 未返回可用的图片服务器",
                false,
            ));
        }
        let origin = &origins[0];
        if let Ok(mut guard) = self.image_origins.lock() {
            *guard = origins.clone();
        }

        let entries = gallery
            .get("pages")
            .and_then(|v| v.as_array())
            .ok_or_else(|| JobError::job("NHENTAI_PAGES", "nHentai 画廊页清单不完整", false))?;
        if entries.len() != count {
            return Err(JobError::job(
                "NHENTAI_PAGES",
                "nHentai 画廊页清单不完整",
                false,
            ));
        }

        let mut pages: Vec<Option<Page>> = vec![None; count];
        for entry in entries {
            let num_u64 = entry
                .get("number")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| JobError::job("NHENTAI_PAGES", "nHentai 图片页码无效", false))?;
            let num = usize::try_from(num_u64)
                .map_err(|_| JobError::job("NHENTAI_PAGES", "nHentai 图片页码无效", false))?;
            if num == 0 || num > count || pages[num - 1].is_some() {
                return Err(JobError::job(
                    "NHENTAI_PAGES",
                    "nHentai 图片页码无效或重复",
                    false,
                ));
            }
            let path = entry.get("path").and_then(|v| v.as_str()).ok_or_else(|| {
                JobError::job("NHENTAI_PAGES", "nHentai 返回的图片路径无效", false)
            })?;
            if !image_path_re().is_match(path)
                || path.split('/').any(|part| part == "." || part == "..")
            {
                return Err(JobError::job(
                    "NHENTAI_PAGES",
                    "nHentai 返回的图片路径无效",
                    false,
                ));
            }
            pages[num - 1] = Some(Page {
                number: num as u32,
                url: format!("{origin}/{}", path.trim_start_matches('/')),
                expected_name: None,
            });
        }

        pages
            .into_iter()
            .collect::<Option<Vec<Page>>>()
            .ok_or_else(|| JobError::job("NHENTAI_PAGES", "nHentai 画廊页清单不完整", false))
    }

    pub async fn download(
        &self,
        page: &Page,
        destination: &Path,
        max_bytes: u64,
    ) -> Result<(), JobError> {
        let parsed = Url::parse(&page.url)
            .map_err(|_| JobError::job("NHENTAI_IMAGE", "nHentai 图片地址无效", false))?;
        if !matches!(parsed.port(), None | Some(443)) {
            return Err(JobError::job(
                "NHENTAI_IMAGE",
                "nHentai 图片地址端口无效",
                false,
            ));
        }
        let host_origin = format!("{}://{}", parsed.scheme(), parsed.host_str().unwrap_or(""));
        let origin = validate_cdn_origin(&host_origin)
            .ok_or_else(|| JobError::job("NHENTAI_IMAGE", "nHentai 图片地址域名无效", false))?;
        if !image_path_re().is_match(parsed.path())
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(JobError::job(
                "NHENTAI_IMAGE",
                "nHentai 图片地址路径无效",
                false,
            ));
        }

        let mut candidates = vec![origin.clone()];
        if let Ok(extra) = self.image_origins.lock() {
            for o in extra.iter() {
                if o != &origin && !candidates.contains(o) {
                    candidates.push(o.clone());
                }
            }
        }
        let mut last_err = JobError::job("NETWORK", "nHentai 图片下载失败", true);
        let path = parsed.path();
        for (idx, cand_origin) in candidates.iter().enumerate() {
            let url = format!("{cand_origin}{path}");
            let resp = match self
                .http
                .get(&url)
                .timeout(std::time::Duration::from_secs(60))
                .header("User-Agent", USER_AGENT)
                .header("Referer", format!("{SITE}/"))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    last_err = JobError::job("NETWORK", format!("nHentai 图片下载失败: {e}"), true);
                    continue;
                }
            };
            let status = resp.status().as_u16();
            if status == 429 {
                let delay = resp
                    .headers()
                    .get("Retry-After")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .map(|d| d.min(86400) as f64)
                    .unwrap_or(0.0);
                return Err(JobError::job_delay(
                    "RATE_LIMIT",
                    "nHentai 图片请求被限流",
                    true,
                    delay,
                ));
            }
            if status >= 500 {
                last_err = JobError::job("SERVER_ERROR", "nHentai 图片服务暂时不可用", true);
                continue;
            }
            if (matches!(status, 404 | 410) || (300..400).contains(&status))
                && idx + 1 < candidates.len()
            {
                last_err = JobError::job(
                    "NHENTAI_HTTP",
                    format!("nHentai 图片返回异常状态 {status}"),
                    true,
                );
                continue;
            }
            if status != 200 {
                return Err(JobError::job(
                    "NHENTAI_HTTP",
                    format!("nHentai 图片返回异常状态 {status}"),
                    false,
                ));
            }
            let written = stream_response_to_file(resp, destination, max_bytes, "nHentai").await?;
            if written == 0 {
                let _ = tokio::fs::remove_file(destination).await;
                last_err = JobError::job("BAD_IMAGE", "nHentai 返回了空图片", true);
                continue;
            }
            return Ok(());
        }
        Err(last_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_nhentai_refs_and_cdn() {
        assert_eq!(parse_gallery_id("123456").unwrap(), "123456");
        assert_eq!(parse_gallery_id("NH98765").unwrap(), "98765");
        assert_eq!(parse_gallery_id("https://nhentai.net/g/42/").unwrap(), "42");
        assert!(parse_gallery_id("https://evil.example/g/42/").is_err());

        assert_eq!(
            validate_cdn_origin("https://i3.nhentai.net"),
            Some("https://i3.nhentai.net".to_string())
        );
        assert!(validate_cdn_origin("https://evil.nhentai.com").is_none());
    }
}
