use crate::models::is_gallery_source;
use regex::Regex;
use std::sync::OnceLock;
use url::Url;

pub const GALLERY_ID_PATTERN: &str = r"[1-9][0-9]{0,15}";
pub const FORCE_FLAGS: &[&str] = &["force", "-f", "--force", "强制"];

pub fn gallery_host(source: &str) -> Option<&'static str> {
    match source {
        "ehentai" => Some("e-hentai.org"),
        "exhentai" => Some("exhentai.org"),
        "nhentai" => Some("nhentai.net"),
        _ => None,
    }
}

pub fn gallery_name(source: &str) -> Option<&'static str> {
    match source {
        "ehentai" => Some("E-Hentai"),
        "exhentai" => Some("ExHentai"),
        "nhentai" => Some("nHentai"),
        _ => None,
    }
}

fn has_bad_chars(s: &str) -> bool {
    s.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn re_gallery_id() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[1-9][0-9]{0,15}$").unwrap())
}

fn re_nh_path() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^/g/([1-9][0-9]{0,15})/?$").unwrap())
}

fn re_eh_path() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^/g/([1-9][0-9]{0,15})/([0-9a-f]{10})/?$").unwrap())
}

fn re_jm_path() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"/(?:album|photo)/([1-9][0-9]{0,15})(?:/|$)").unwrap())
}

fn re_looks_like_id() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^(?:jm|nh|ex|eh)?[1-9][0-9]{0,15}$").unwrap())
}

fn re_nh_prefix() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^nh[1-9][0-9]{0,15}$").unwrap())
}

fn re_ex_eh_prefix() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^(ex|eh)[1-9][0-9]{0,15}$").unwrap())
}

pub fn parse_gallery_reference(
    reference: &str,
    source: &str,
    allow_id: bool,
) -> Result<(String, String), String> {
    let host = gallery_host(source).ok_or_else(|| format!("不支持的数据源: {source}"))?;
    let name = gallery_name(source).unwrap_or(source);
    let value = reference.trim();

    let (example, ref_type) = if source == "nhentai" {
        let stripped = if allow_id
            && (value.starts_with("nh")
                || value.starts_with("NH")
                || value.starts_with("Nh")
                || value.starts_with("nH"))
        {
            &value[2..]
        } else {
            value
        };
        if allow_id && re_gallery_id().is_match(stripped) {
            return Ok((
                stripped.to_string(),
                format!("https://{host}/g/{stripped}/"),
            ));
        }
        (
            format!("https://{host}/g/123456/"),
            if allow_id {
                "数字画廊 ID 或 HTTPS"
            } else {
                "HTTPS"
            },
        )
    } else {
        (format!("https://{host}/g/123456/0123456789/"), "HTTPS")
    };

    let msg = format!("请输入 {name} {ref_type} 画廊链接，例如 {example}");
    if has_bad_chars(value) {
        return Err(msg);
    }
    let parsed = Url::parse(value).map_err(|_| msg.clone())?;
    let parsed_host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let port_ok = matches!(parsed.port(), None | Some(443));
    if parsed.scheme() != "https"
        || parsed_host != host
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || !port_ok
    {
        return Err(msg);
    }

    let caps = if source == "nhentai" {
        re_nh_path().captures(parsed.path())
    } else {
        re_eh_path().captures(parsed.path())
    };
    let caps = caps.ok_or(msg)?;
    let gid = caps[1].to_string();
    let canonical = format!(
        "https://{host}{}/",
        parsed.path().to_ascii_lowercase().trim_end_matches('/')
    );
    Ok((gid, canonical))
}

pub fn parse_reference(reference: &str, domains: &[String]) -> Result<String, String> {
    let value = reference.trim();
    if value.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("jm"))
        && re_gallery_id().is_match(&value[2..])
    {
        return Ok(value[2..].to_string());
    }
    if re_gallery_id().is_match(value) {
        return Ok(value.to_string());
    }
    let err_msg = "只支持数字漫画 ID（如 123456 或 JM123456）或 HTTPS 漫画链接".to_string();
    if has_bad_chars(value) {
        return Err(err_msg);
    }
    let parsed = Url::parse(value).map_err(|_| err_msg.clone())?;
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    if parsed.scheme() != "https"
        || host.is_empty()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || !matches!(parsed.port(), None | Some(443))
    {
        return Err(err_msg);
    }
    if !domains.is_empty() && !domains.iter().any(|d| d.eq_ignore_ascii_case(&host)) {
        return Err(format!("链接域名 {host} 不在白名单配置中"));
    }
    let caps = re_jm_path()
        .captures(parsed.path())
        .ok_or_else(|| "无法从链接解析漫画 ID".to_string())?;
    Ok(caps[1].to_string())
}

pub fn looks_like_submission_reference(reference: &str) -> bool {
    let value = reference.trim();
    if value.is_empty() {
        return false;
    }
    let lower = value.to_ascii_lowercase();
    if re_looks_like_id().is_match(value) {
        return true;
    }
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return true;
    }
    lower.contains("comic") || lower.contains("album") || lower.contains("photo")
}

pub fn resolve_submission_reference(
    reference: &str,
    gallery_source: Option<&str>,
    domains: &[String],
) -> Result<(String, String, String), String> {
    let value = reference.trim();
    if value.is_empty() {
        return Err("请输入漫画 ID 或链接".to_string());
    }
    if has_bad_chars(value) {
        return Err("每行仅支持输入一个漫画 ID 或链接（请换行分隔）".to_string());
    }

    if let Some(src) = gallery_source {
        if is_gallery_source(src) {
            let (sid, url) = parse_gallery_reference(value, src, true)?;
            return Ok((src.to_string(), sid, url));
        }
        if src == "jmcomic" {
            let sid = parse_reference(value, domains)?;
            return Ok(("jmcomic".to_string(), sid.clone(), sid));
        }
        return Err(format!("不支持的数据源: {src}"));
    }

    if value.contains("://") {
        if let Ok(parsed) = Url::parse(value) {
            let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
            for src in ["ehentai", "exhentai", "nhentai"] {
                if gallery_host(src) == Some(host.as_str()) {
                    let (sid, url) = parse_gallery_reference(value, src, false)?;
                    return Ok((src.to_string(), sid, url));
                }
            }
        }
    }

    if re_nh_prefix().is_match(value) {
        let (sid, url) = parse_gallery_reference(value, "nhentai", true)?;
        return Ok(("nhentai".to_string(), sid, url));
    }

    if let Some(caps) = re_ex_eh_prefix().captures(value) {
        let src = if caps[1].eq_ignore_ascii_case("ex") {
            "exhentai"
        } else {
            "ehentai"
        };
        parse_gallery_reference(value, src, false)?;
    }

    let sid = parse_reference(value, domains)?;
    Ok(("jmcomic".to_string(), sid.clone(), sid))
}

pub fn parse_batch_lines(text: &str) -> (Vec<(String, bool)>, bool) {
    let mut items = Vec::new();
    let mut batch_force = false;
    for raw_line in text.lines() {
        let stripped = raw_line.trim();
        if stripped.is_empty() {
            continue;
        }
        let tokens: Vec<&str> = stripped.split_whitespace().collect();
        let is_force = |t: &str| {
            let low = t.to_ascii_lowercase();
            FORCE_FLAGS.iter().any(|f| *f == low || *f == t)
        };
        if tokens.iter().all(|t| is_force(t)) {
            batch_force = true;
            continue;
        }
        let line_force = tokens.iter().any(|t| is_force(t));
        let ref_tokens: Vec<&str> = tokens.into_iter().filter(|t| !is_force(t)).collect();
        items.push((ref_tokens.join(" "), line_force));
    }
    if batch_force {
        for (_, flag) in &mut items {
            *flag = true;
        }
    }
    (items, batch_force)
}

pub fn original_work_url(
    source: &str,
    source_id: &str,
    chapter_source_ids: &[String],
) -> Option<String> {
    let clean_id = source_id.trim();
    match source.to_ascii_lowercase().as_str() {
        "jmcomic" | "jm" => {
            let album_id = if clean_id
                .get(..2)
                .is_some_and(|p| p.eq_ignore_ascii_case("jm"))
            {
                &clean_id[2..]
            } else {
                clean_id
            };
            if re_gallery_id().is_match(album_id) {
                Some(format!("https://18comic.vip/album/{album_id}/"))
            } else {
                None
            }
        }
        "nhentai" => {
            if re_gallery_id().is_match(clean_id) {
                Some(format!("https://nhentai.net/g/{clean_id}/"))
            } else {
                None
            }
        }
        "ehentai" | "exhentai" => {
            for ref_id in chapter_source_ids {
                if let Ok((gid, url)) = parse_gallery_reference(ref_id, source, false) {
                    if gid == clean_id {
                        return Some(url);
                    }
                }
            }
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct GoldenCase {
        input: String,
        gallery_source: Option<String>,
        domains: Vec<String>,
        ok: bool,
        source: Option<String>,
        source_id: Option<String>,
        canonical: Option<String>,
    }

    #[test]
    fn golden_reference_cases() {
        let raw = include_str!("../../../tests/fixtures/golden/reference_cases.json");
        let cases: Vec<GoldenCase> = serde_json::from_str(raw).unwrap();
        assert!(!cases.is_empty());
        for c in cases {
            let res =
                resolve_submission_reference(&c.input, c.gallery_source.as_deref(), &c.domains);
            assert_eq!(res.is_ok(), c.ok, "case={}", c.input);
            if let Ok((src, sid, canon)) = res {
                assert_eq!(Some(src), c.source, "source for {}", c.input);
                assert_eq!(Some(sid), c.source_id, "source_id for {}", c.input);
                assert_eq!(Some(canon), c.canonical, "canonical for {}", c.input);
            }
        }
    }

    #[test]
    fn batch_lines_parsing() {
        let (items, gf) = parse_batch_lines("123456\nnh654321 force\n\nFORCE\n");
        assert!(gf);
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|(_, f)| *f));
    }

    #[test]
    fn multibyte_utf8_does_not_panic() {
        assert!(parse_reference("漫画标题", &[]).is_err());
        assert!(original_work_url("jmcomic", "漫画标题", &[]).is_none());
    }
}
