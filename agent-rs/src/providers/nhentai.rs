use crate::error::AgentError;
use crate::models::Page;
use crate::providers::stream_response_to_file;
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
    RE.get_or_init(|| Regex::new(r"(?i)^/?(?:[a-z0-9_-]+/)*[a-z0-9_.-]+\.(?:jpe?g|png|webp|gif)$").unwrap())
}

fn image_server_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^i[0-9]*\.nhentai\.net(?::443)?$").unwrap())
}

pub fn parse_gallery_id(reference: &str) -> Result<String, AgentError> {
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
        .map_err(|_| AgentError::job("NHENTAI_REF", "无效的 nHentai 画廊链接", false))?;
    if parsed.scheme() != "https" {
        return Err(AgentError::job("NHENTAI_REF", "仅支持 HTTPS nHentai 链接", false));
    }
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    if host != "nhentai.net" {
        return Err(AgentError::job("NHENTAI_REF", "不支持的 nHentai 域名", false));
    }
    let caps = gallery_id_re()
        .captures(parsed.path())
        .ok_or_else(|| AgentError::job("NHENTAI_REF", "无法解析 nHentai 画廊编号", false))?;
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
}

impl NHentaiProvider {
    pub fn new(http: Client, max_pages: usize, api_key: String) -> Self {
        Self {
            http,
            max_pages,
            api_key,
        }
    }

    async fn get_json(&self, endpoint: &str) -> Result<Value, AgentError> {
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
            .map_err(|e| AgentError::job("NETWORK", format!("nHentai 网络连接失败: {e}"), true))?;
        let status = resp.status().as_u16();
        if status == 429 {
            let delay = resp
                .headers()
                .get("Retry-After")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                .map(|d| d.min(86400) as f64)
                .unwrap_or(0.0);
            return Err(AgentError::job_delay(
                "RATE_LIMIT",
                "nHentai 请求被限流，请稍后重试",
                true,
                delay,
            ));
        }
        if status >= 500 {
            return Err(AgentError::job("SERVER_ERROR", "nHentai 服务暂时不可用", true));
        }
        if matches!(status, 401 | 403) || (300..400).contains(&status) {
            return Err(AgentError::job(
                "NHENTAI_ACCESS",
                "nHentai 拒绝访问，请检查 NHENTAI_API_KEY 和访问权限",
                false,
            ));
        }
        if matches!(status, 404 | 410) {
            return Err(AgentError::job("NHENTAI_NOT_FOUND", "nHentai 画廊或图片不存在", false));
        }
        if status != 200 {
            return Err(AgentError::job(
                "NHENTAI_HTTP",
                format!("nHentai 返回了意外的 HTTP 状态 {status}"),
                false,
            ));
        }

        let bytes = resp
            .bytes()
            .await
            .map_err(|e| AgentError::job("NETWORK", format!("读取 nHentai 响应失败: {e}"), true))?;
        if bytes.len() > JSON_LIMIT {
            return Err(AgentError::job("SIZE_LIMIT", "nHentai API 响应超出大小限制", false));
        }
        serde_json::from_slice(&bytes)
            .map_err(|_| AgentError::job("NHENTAI_API", "nHentai API 返回的 JSON 数据无效", false))
    }

    pub async fn get_pages(&self, chapter_id: &str) -> Result<Vec<Page>, AgentError> {
        let gallery_id = parse_gallery_id(chapter_id)?;
        let gallery = self.get_json(&format!("galleries/{gallery_id}")).await?;
        let returned_id = gallery.get("id").and_then(|v| v.as_u64());
        if returned_id.map(|v| v.to_string()).as_deref() != Some(gallery_id.as_str()) {
            return Err(AgentError::job("NHENTAI_GALLERY", "nHentai 返回了不匹配的画廊编号", false));
        }
        let count = gallery
            .get("num_pages")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| AgentError::job("PAGE_LIMIT", "nHentai 画廊页数无效", false))?
            as usize;
        if count == 0 || count > self.max_pages {
            return Err(AgentError::job("PAGE_LIMIT", "nHentai 画廊页数超出限制或为空", false));
        }

        let cdn = self.get_json("cdn").await?;
        let origin = cdn
            .get("image_servers")
            .and_then(|v| v.as_array())
            .and_then(|arr| {
                arr.iter()
                    .filter_map(|item| item.as_str())
                    .find_map(validate_cdn_origin)
            })
            .ok_or_else(|| AgentError::job("NHENTAI_CDN", "nHentai 未返回可用的图片服务器", false))?;

        let entries = gallery
            .get("pages")
            .and_then(|v| v.as_array())
            .ok_or_else(|| AgentError::job("NHENTAI_PAGES", "nHentai 画廊页清单不完整", false))?;
        if entries.len() != count {
            return Err(AgentError::job("NHENTAI_PAGES", "nHentai 画廊页清单不完整", false));
        }

        let mut pages: Vec<Option<Page>> = vec![None; count];
        for entry in entries {
            let num = entry
                .get("number")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| AgentError::job("NHENTAI_PAGES", "nHentai 图片页码无效", false))?
                as usize;
            if num == 0 || num > count || pages[num - 1].is_some() {
                return Err(AgentError::job("NHENTAI_PAGES", "nHentai 图片页码无效或重复", false));
            }
            let path = entry
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AgentError::job("NHENTAI_PAGES", "nHentai 返回的图片路径无效", false))?;
            if !image_path_re().is_match(path)
                || path.split('/').any(|part| part == "." || part == "..")
            {
                return Err(AgentError::job("NHENTAI_PAGES", "nHentai 返回的图片路径无效", false));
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
            .ok_or_else(|| AgentError::job("NHENTAI_PAGES", "nHentai 画廊页清单不完整", false))
    }

    pub async fn download(&self, page: &Page, destination: &Path, max_bytes: u64) -> Result<(), AgentError> {
        let parsed = Url::parse(&page.url)
            .map_err(|_| AgentError::job("NHENTAI_IMAGE", "nHentai 图片地址无效", false))?;
        let host_origin = format!(
            "{}://{}",
            parsed.scheme(),
            parsed.host_str().unwrap_or("")
        );
        let origin = validate_cdn_origin(&host_origin)
            .ok_or_else(|| AgentError::job("NHENTAI_IMAGE", "nHentai 图片地址域名无效", false))?;
        if !image_path_re().is_match(parsed.path())
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(AgentError::job("NHENTAI_IMAGE", "nHentai 图片地址路径无效", false));
        }

        let url = format!("{origin}{}", parsed.path());
        let resp = self
            .http
            .get(&url)
            .header("User-Agent", USER_AGENT)
            .header("Referer", format!("{SITE}/"))
            .send()
            .await
            .map_err(|e| AgentError::job("NETWORK", format!("nHentai 图片下载失败: {e}"), true))?;
        let status = resp.status().as_u16();
        if status == 429 {
            return Err(AgentError::job("RATE_LIMIT", "nHentai 图片请求被限流", true));
        }
        if status >= 500 {
            return Err(AgentError::job("SERVER_ERROR", "nHentai 图片服务暂时不可用", true));
        }
        if status != 200 {
            return Err(AgentError::job(
                "NHENTAI_HTTP",
                format!("nHentai 图片返回异常状态 {status}"),
                false,
            ));
        }
        stream_response_to_file(resp, destination, max_bytes, "nHentai").await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_nhentai_refs_and_cdn() {
        assert_eq!(parse_gallery_id("123456").unwrap(), "123456");
        assert_eq!(parse_gallery_id("NH98765").unwrap(), "98765");
        assert_eq!(
            parse_gallery_id("https://nhentai.net/g/42/").unwrap(),
            "42"
        );
        assert!(parse_gallery_id("https://evil.example/g/42/").is_err());

        assert_eq!(
            validate_cdn_origin("https://i3.nhentai.net"),
            Some("https://i3.nhentai.net".to_string())
        );
        assert!(validate_cdn_origin("https://evil.nhentai.com").is_none());
    }
}
