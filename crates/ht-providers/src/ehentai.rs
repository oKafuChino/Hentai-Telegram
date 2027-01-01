use crate::stream_response_to_file;
use ht_core::JobError;
use ht_core::{normalize_tags, Chapter, Manga, Page};
use regex::Regex;
use reqwest::Client;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;
use url::Url;

const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const MEDIA_DOMAINS: &[&str] = &["e-hentai.org", "exhentai.org", "ehgt.org", "hath.network"];
const HTML_LIMIT: usize = 4 * 1024 * 1024;
const MAX_RELOADS: usize = 3;

fn gallery_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^/g/([1-9][0-9]{0,15})/([0-9a-f]{10})/?$").unwrap())
}

fn page_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^/s/[0-9a-f]{10}/([1-9][0-9]{0,15})-([1-9][0-9]{0,5})/?$").unwrap()
    })
}

fn page_count_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)<td[^>]*class=[^>]*\bgdt2\b[^>]*>\s*([1-9][0-9]{0,6})\s+pages?\s*</td>")
            .unwrap()
    })
}

fn gdt_section_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)href=["'](https?://[^"']+/s/[0-9a-f]{10}/[1-9][0-9]{0,15}-[1-9][0-9]{0,5}/?)["']"#).unwrap())
}

fn main_img_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?is)<img\b[^>]*\bid=["']img["'][^>]*>"#).unwrap())
}

fn attr_src_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)\bsrc=["']([^"']+)["']"#).unwrap())
}

fn reload_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"\bnl\(\s*['"]([a-zA-Z0-9_-]{1,80})['"]\s*\)"#).unwrap())
}

fn unescape_html_basic(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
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

#[derive(Debug, Default)]
pub struct ParsedGalleryPage {
    pub page_count: usize,
    pub page_links: Vec<String>,
    pub image_url: Option<String>,
    pub reload_token: Option<String>,
    pub title_en: Option<String>,
    pub title_jp: Option<String>,
    pub artists: Vec<String>,
    pub tags: Vec<String>,
}

fn title_gn_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?is)<h1[^>]*\bid=["']gn["'][^>]*>(.*?)</h1>"#).unwrap())
}

fn title_gj_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?is)<h1[^>]*\bid=["']gj["'][^>]*>(.*?)</h1>"#).unwrap())
}

fn tag_anchor_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?is)<a[^>]*\bid=["'](ta_[^"']+)["'][^>]*>(.*?)</a>"#).unwrap())
}

fn strip_html_tags(input: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"<[^>]+>").unwrap());
    let plain = re.replace_all(input, "");
    unescape_html_basic(&plain)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn parse_gallery_html(html: &str) -> ParsedGalleryPage {
    let mut out = ParsedGalleryPage::default();
    if let Some(caps) = page_count_re().captures(html) {
        out.page_count = caps[1].parse::<usize>().unwrap_or(0);
    }
    if let Some(caps) = title_gn_re().captures(html) {
        let t = strip_html_tags(&caps[1]);
        if !t.is_empty() {
            out.title_en = Some(t);
        }
    }
    if let Some(caps) = title_gj_re().captures(html) {
        let t = strip_html_tags(&caps[1]);
        if !t.is_empty() {
            out.title_jp = Some(t);
        }
    }
    for caps in tag_anchor_re().captures_iter(html) {
        let id = &caps[1];
        let val = strip_html_tags(&caps[2]);
        if val.is_empty() {
            continue;
        }
        out.tags.push(val.clone());
        if id.starts_with("ta_artist:") {
            out.artists.push(val);
        }
    }

    // Collect /s/... links strictly inside the #gdt gallery container (stop before comments/footer).
    let search_slice = if let Some(idx) = html
        .find("id=\"gdt\"")
        .or_else(|| html.find("id='gdt'"))
    {
        let tail = &html[idx..];
        let end = ["id=\"cdiv\"", "id='cdiv'", "class=\"gtb\"", "class='gtb'"]
            .into_iter()
            .filter_map(|m| tail.find(m))
            .min()
            .unwrap_or(tail.len());
        &tail[..end]
    } else {
        ""
    };
    for caps in gdt_section_re().captures_iter(search_slice) {
        out.page_links.push(unescape_html_basic(&caps[1]));
    }

    if let Some(img_tag) = main_img_re().find(html) {
        let tag_str = img_tag.as_str();
        if let Some(src_caps) = attr_src_re().captures(tag_str) {
            out.image_url = Some(unescape_html_basic(&src_caps[1]));
        }
        if let Some(tok_caps) = reload_token_re().captures(tag_str) {
            out.reload_token = Some(tok_caps[1].to_string());
        }
    }
    if out.reload_token.is_none() {
        if let Some(tok_caps) = reload_token_re().captures(html) {
            out.reload_token = Some(tok_caps[1].to_string());
        }
    }
    out
}

pub fn extract_exhentai_cookie(raw_header: &str) -> Option<String> {
    if raw_header.is_empty()
        || raw_header
            .bytes()
            .any(|b| b == b'\r' || b == b'\n' || b == 0)
    {
        return None;
    }
    let names = ["ipb_member_id", "ipb_pass_hash", "igneous"];
    let mut map: HashMap<&str, String> = HashMap::new();
    for part in raw_header.split(';') {
        let part = part.trim();
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        let k = k.trim();
        let v = v.trim();
        if names.contains(&k)
            && !v.is_empty()
            && !v
                .bytes()
                .any(|b| b.is_ascii_whitespace() || !(0x20..0x7f).contains(&b) || b == b';')
        {
            map.entry(k).or_insert_with(|| v.to_string());
        }
    }
    if map.len() < names.len() {
        return None;
    }
    Some(
        names
            .iter()
            .filter_map(|n| map.get(n).map(|v| format!("{n}={v}")))
            .collect::<Vec<_>>()
            .join("; "),
    )
}

fn validate_media_url(raw: &str) -> Option<String> {
    let parsed = Url::parse(raw).ok()?;
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let allowed = MEDIA_DOMAINS
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")));
    if !allowed {
        return None;
    }
    if let Some(port) = parsed.port() {
        let hath_ok = host.ends_with(".hath.network") && port >= 1024;
        if port != 443 && !hath_ok {
            return None;
        }
    }
    Some(raw.to_string())
}

pub struct EHentaiProvider {
    source: &'static str,
    host: &'static str,
    name: &'static str,
    http: Client,
    max_pages: usize,
    cookie_header: Option<String>,
    exhentai_required: bool,
}

impl EHentaiProvider {
    pub fn ehentai(http: Client, max_pages: usize) -> Self {
        Self {
            source: "ehentai",
            host: "e-hentai.org",
            name: "E-Hentai",
            http,
            max_pages,
            cookie_header: None,
            exhentai_required: false,
        }
    }

    pub fn exhentai(http: Client, max_pages: usize, raw_cookie: &str) -> Self {
        Self {
            source: "exhentai",
            host: "exhentai.org",
            name: "ExHentai",
            http,
            max_pages,
            cookie_header: extract_exhentai_cookie(raw_cookie),
            exhentai_required: true,
        }
    }

    fn err(&self, code: &str, msg: &str) -> JobError {
        JobError::job(
            format!("{}_{}", self.source.to_ascii_uppercase(), code),
            format!("{} {msg}", self.name),
            false,
        )
    }

    fn parse_gallery_url(&self, reference: &str) -> Result<(String, String), JobError> {
        let parsed =
            Url::parse(reference.trim()).map_err(|_| self.err("REF", "画廊链接格式无效"))?;
        let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
        if parsed.scheme() != "https" || host != self.host {
            return Err(self.err("REF", "画廊域名不受支持"));
        }
        let caps = gallery_path_re()
            .captures(parsed.path())
            .ok_or_else(|| self.err("REF", "无法解析画廊 ID 与 Token"))?;
        let gid = caps[1].to_string();
        let canonical = format!(
            "https://{}{}/",
            self.host,
            parsed.path().to_ascii_lowercase().trim_end_matches('/')
        );
        Ok((gid, canonical))
    }

    fn ensure_cookie(&self) -> Result<(), JobError> {
        if self.exhentai_required && self.cookie_header.is_none() {
            return Err(JobError::job(
                "EXHENTAI_CONFIG",
                "请在工作节点配置有效的 EXHENTAI_COOKIE 后重试",
                false,
            ));
        }
        Ok(())
    }

    fn check_status(&self, status: u16, site: bool) -> Result<(), JobError> {
        if status == 509 {
            return Err(self.err("QUOTA", "图片配额已用完"));
        }
        if status == 429 {
            return Err(JobError::job(
                "RATE_LIMIT",
                format!("{} 请求被限流，请稍后重试", self.name),
                true,
            ));
        }
        if status >= 500 {
            return Err(JobError::job(
                "SERVER_ERROR",
                format!("{} 服务暂时不可用", self.name),
                true,
            ));
        }
        if site && ((300..400).contains(&status) || matches!(status, 401 | 403)) {
            return Err(self.err("ACCESS", "拒绝访问，请检查链接、权限和 Cookie"));
        }
        if site && matches!(status, 404 | 410) {
            return Err(self.err("NOT_FOUND", "画廊或图片页面不存在"));
        }
        if !site && matches!(status, 301 | 302 | 303 | 307 | 308 | 403 | 404 | 410) {
            return Err(JobError::job(
                "IMAGE_SERVER",
                format!("{} 图片服务器返回 HTTP {status}", self.name),
                true,
            ));
        }
        if status != 200 {
            return Err(self.err("HTTP", "返回了意外的 HTTP 状态"));
        }
        Ok(())
    }

    async fn fetch_html(&self, url: &str) -> Result<ParsedGalleryPage, JobError> {
        self.ensure_cookie()?;
        let mut req = self
            .http
            .get(url)
            .header("User-Agent", USER_AGENT)
            .header(
                "Accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .header("Accept-Language", "en-US,en;q=0.9");
        if let Some(cookie) = &self.cookie_header {
            req = req.header("Cookie", cookie);
        }

        let mut resp = req.send().await.map_err(|e| {
            JobError::job("NETWORK", format!("{} 页面连接失败: {e}", self.name), true)
        })?;
        self.check_status(resp.status().as_u16(), true)?;
        if resp.content_length().is_some_and(|cl| cl > HTML_LIMIT as u64) {
            return Err(JobError::job(
                "SIZE_LIMIT",
                format!("{} 页面超出大小限制", self.name),
                false,
            ));
        }
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| {
            JobError::job("NETWORK", format!("{} 页面读取失败: {e}", self.name), true)
        })? {
            if bytes.len().saturating_add(chunk.len()) > HTML_LIMIT {
                return Err(JobError::job(
                    "SIZE_LIMIT",
                    format!("{} 页面超出大小限制", self.name),
                    false,
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        let text = String::from_utf8_lossy(&bytes);
        Ok(parse_gallery_html(&text))
    }

    pub fn source_name(&self) -> &'static str {
        self.source
    }

    pub async fn get_manga(&self, reference: &str) -> Result<Manga, JobError> {
        let (gid, url) = self.parse_gallery_url(reference)?;
        let parsed = self.fetch_html(&url).await?;
        let title = parsed
            .title_en
            .or(parsed.title_jp)
            .ok_or_else(|| self.err("GALLERY", "画廊信息不可读，请检查链接、权限和 Cookie"))?;
        if parsed.page_count == 0 {
            return Err(self.err("GALLERY", "画廊信息不可读，请检查链接、权限和 Cookie"));
        }
        if parsed.page_count > self.max_pages {
            return Err(JobError::job(
                "PAGE_LIMIT",
                format!("{} 画廊页数超出限制", self.name),
                false,
            ));
        }
        Ok(Manga {
            source: self.source.to_string(),
            source_id: gid,
            title,
            authors: normalize_tags(parsed.artists),
            chapters: vec![Chapter {
                source_id: url,
                ordinal: 1,
                title: "全本".to_string(),
                pages: vec![],
                telegraph_url: None,
            }],
            cover_url: None,
            tags: normalize_tags(parsed.tags),
            index_url: None,
        })
    }

    pub async fn get_pages(&self, chapter_id: &str) -> Result<Vec<Page>, JobError> {
        let (gid, url) = self.parse_gallery_url(chapter_id)?;
        let mut html = self.fetch_html(&url).await?;
        let count = html.page_count;
        if count == 0 {
            return Err(self.err("GALLERY", "画廊信息不可读，请检查访问权限和 Cookie"));
        }
        if count > self.max_pages {
            return Err(JobError::job(
                "PAGE_LIMIT",
                format!("{} 画廊页数超出限制", self.name),
                false,
            ));
        }

        let mut pages: BTreeMap<u32, Page> = BTreeMap::new();
        for page_index in 0..count {
            if page_index > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                html = self.fetch_html(&format!("{url}?p={page_index}")).await?;
            }
            let before = pages.len();
            for link in &html.page_links {
                if let Ok(parsed) = Url::parse(link) {
                    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
                    if parsed.scheme() == "https" && host == self.host {
                        if let Some(caps) = page_path_re().captures(parsed.path()) {
                            if caps[1] == gid {
                                if let Ok(num) = caps[2].parse::<u32>() {
                                    if num >= 1 && (num as usize) <= count {
                                        pages.entry(num).or_insert_with(|| Page {
                                            number: num,
                                            url: format!("https://{}{}", self.host, parsed.path()),
                                            expected_name: None,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if pages.len() == count {
                return Ok((1..=count as u32)
                    .map(|n| pages.remove(&n).unwrap())
                    .collect());
            }
            if pages.len() == before {
                break;
            }
        }
        Err(self.err("PAGES", "画廊页清单不完整"))
    }

    async fn fetch_image_file(
        &self,
        html: &ParsedGalleryPage,
        page_url: &str,
        destination: &Path,
        max_bytes: u64,
    ) -> Result<(), JobError> {
        let raw_img = html
            .image_url
            .as_deref()
            .ok_or_else(|| self.err("IMAGE", "页面未提供图片，请检查权限和图片配额"))?;
        let base = Url::parse(page_url).map_err(|_| self.err("IMAGE", "图片页面地址无效"))?;
        let joined = base
            .join(raw_img)
            .map_err(|_| self.err("IMAGE", "图片地址解析失败"))?;
        let image_url = validate_media_url(joined.as_str())
            .ok_or_else(|| self.err("IMAGE", "返回的图片地址域名不受支持"))?;
        if joined.path().to_ascii_lowercase().ends_with("/509.gif") {
            return Err(self.err("QUOTA", "图片配额已用完"));
        }

        let resp = self
            .http
            .get(&image_url)
            .header("User-Agent", USER_AGENT)
            .header("Referer", page_url)
            .send()
            .await
            .map_err(|e| {
                JobError::job(
                    "NETWORK",
                    format!("{} 图片服务器连接失败: {e}", self.name),
                    true,
                )
            })?;
        self.check_status(resp.status().as_u16(), false)?;
        let written = stream_response_to_file(resp, destination, max_bytes, self.name).await?;
        if written == 0 {
            let _ = tokio::fs::remove_file(destination).await;
            return Err(JobError::job(
                "IMAGE_SERVER",
                format!("{} 返回了空图片", self.name),
                true,
            ));
        }
        Ok(())
    }

    pub async fn download(
        &self,
        page: &Page,
        destination: &Path,
        max_bytes: u64,
    ) -> Result<(), JobError> {
        self.ensure_cookie()?;
        let parsed = Url::parse(&page.url).map_err(|_| self.err("IMAGE", "图片页面地址无效"))?;
        let caps = page_path_re()
            .captures(parsed.path())
            .ok_or_else(|| self.err("IMAGE", "图片页面路径无效"))?;
        if caps[2].parse::<u32>().ok() != Some(page.number) {
            return Err(self.err("IMAGE", "图片页码不匹配"));
        }
        let page_url = format!("https://{}{}", self.host, parsed.path());
        let mut html = self.fetch_html(&page_url).await?;
        let mut seen_tokens: HashSet<String> = HashSet::new();
        let mut reloads = 0usize;

        loop {
            match self
                .fetch_image_file(&html, &page_url, destination, max_bytes)
                .await
            {
                Ok(()) => return Ok(()),
                Err(err) => {
                    let _ = tokio::fs::remove_file(destination).await;
                    let recoverable = matches!(
                        err.code(),
                        "NETWORK" | "TIMEOUT" | "SERVER_ERROR" | "IMAGE_SERVER"
                    );
                    let tok = html.reload_token.clone();
                    if !recoverable
                        || reloads >= MAX_RELOADS
                        || tok.as_deref().is_none()
                        || seen_tokens.contains(tok.as_deref().unwrap())
                    {
                        return Err(err);
                    }
                    let token = tok.unwrap();
                    seen_tokens.insert(token.clone());
                    reloads += 1;
                    let reload_url = format!("{page_url}?nl={token}");
                    html = self.fetch_html(&reload_url).await?;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_gallery_html_and_cookies() {
        let html = r#"
            <html><body>
            <table><tr><td class="gdt2">2 pages</td></tr></table>
            <div id="gdt">
              <a href="https://e-hentai.org/s/0123456789/123-1">p1</a>
              <a href="https://e-hentai.org/s/abcdef0123/123-2">p2</a>
            </div>
            <img id="img" src="https://test.hath.network:443/h/abc.jpg" onerror="return nl('12345-67890')" />
            </body></html>
        "#;
        let parsed = parse_gallery_html(html);
        assert_eq!(parsed.page_count, 2);
        assert_eq!(parsed.page_links.len(), 2);
        assert_eq!(
            parsed.image_url.as_deref(),
            Some("https://test.hath.network:443/h/abc.jpg")
        );
        assert_eq!(parsed.reload_token.as_deref(), Some("12345-67890"));

        assert_eq!(
            extract_exhentai_cookie("ipb_member_id=1; ipb_pass_hash=abc; igneous=xyz; extra=9"),
            Some("ipb_member_id=1; ipb_pass_hash=abc; igneous=xyz".to_string())
        );
        assert!(extract_exhentai_cookie("ipb_member_id=1").is_none());
    }
}
