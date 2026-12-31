use regex::Regex;
use std::collections::{BTreeSet, VecDeque};
use std::env;
use std::sync::{Arc, Mutex, OnceLock};

const SECRET_ENV_MARKERS: &[&str] = &[
    "TOKEN",
    "PASSWORD",
    "PASSWD",
    "SECRET",
    "COOKIE",
    "API_KEY",
    "ACCESS_KEY",
    "KEY_ID",
    "APPLICATION_KEY",
    "USERHASH",
    "PRIVATE_KEY",
    "WEBHOOK",
    "CREDENTIAL",
    "AUTH",
    "SESSION",
];

fn bot_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:\bbot|\b)\d{5,}:[A-Za-z0-9_-]{20,}\b").unwrap())
}

fn url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"https?://\S+").unwrap())
}

fn url_userinfo_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)((?:https?|postgres(?:ql)?|mysql|redis|amqps?)://)[^/\s:@]+:[^/\s@]+@")
            .unwrap()
    })
}

fn header_secret_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)\b(cookie|set-cookie|authorization)(["']?\s*[:=]\s*["']?)[^\r\n"']+"#)
            .unwrap()
    })
}

fn kv_secret_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)(password|passwd|token|secret|api[-_]?key|access[-_]?key|secret[-_]?key|x-api-key|userhash|pass_hash|igneous|session)(["']?\s*[:=]\s*)(?:(?:Bearer|Key|Basic)\s+)?([^\s,}"';]+)"#).unwrap()
    })
}

pub fn collect_env_secrets() -> Vec<String> {
    let mut vals: Vec<String> = env::vars()
        .filter(|(k, v)| {
            v.len() >= 4
                && SECRET_ENV_MARKERS
                    .iter()
                    .any(|m| k.to_ascii_uppercase().contains(m))
        })
        .map(|(_, v)| v)
        .collect();
    vals.sort_by_key(|v| std::cmp::Reverse(v.len()));
    vals.dedup();
    vals
}

pub fn redact_secrets(
    text: &str,
    secrets: &[String],
    redact_urls: bool,
    max_len: Option<usize>,
) -> String {
    let mut value = text.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            value = value.replace(secret, "[REDACTED]");
        }
    }
    value = bot_token_re()
        .replace_all(&value, "[REDACTED]")
        .into_owned();
    if redact_urls {
        value = url_re().replace_all(&value, "[URL REDACTED]").into_owned();
    } else {
        value = url_userinfo_re()
            .replace_all(&value, "$1[REDACTED]@")
            .into_owned();
    }
    value = header_secret_re()
        .replace_all(&value, "$1$2[REDACTED]")
        .into_owned();
    value = kv_secret_re()
        .replace_all(&value, "$1$2[REDACTED]")
        .into_owned();
    match max_len {
        Some(limit) => value.chars().take(limit).collect(),
        None => value,
    }
}

#[derive(Clone)]
pub struct RecentLogs {
    lines: Arc<Mutex<VecDeque<String>>>,
    secrets: Arc<Vec<String>>,
    max_lines: usize,
}

impl Default for RecentLogs {
    fn default() -> Self {
        Self::new(100)
    }
}

impl RecentLogs {
    pub fn new(max_lines: usize) -> Self {
        Self {
            lines: Arc::new(Mutex::new(VecDeque::with_capacity(max_lines))),
            secrets: Arc::new(collect_env_secrets()),
            max_lines,
        }
    }

    pub fn push(&self, raw_line: &str) {
        let redacted = redact_secrets(raw_line, &self.secrets, true, Some(4000))
            .replace('\r', "\\r")
            .replace('\n', "\\n");
        if let Ok(mut buf) = self.lines.lock() {
            if buf.len() >= self.max_lines {
                buf.pop_front();
            }
            buf.push_back(redacted);
        }
    }

    pub fn snapshot(&self) -> String {
        let buf = self.lines.lock().unwrap_or_else(|e| e.into_inner());
        if buf.is_empty() {
            "暂无日志".to_string()
        } else {
            buf.iter().cloned().collect::<Vec<_>>().join("\n")
        }
    }

    pub fn lines(&self) -> Vec<String> {
        let buf = self.lines.lock().unwrap_or_else(|e| e.into_inner());
        buf.iter().cloned().collect()
    }
}

#[derive(Clone)]
pub struct UserService {
    admin_ids: BTreeSet<i64>,
}

impl UserService {
    pub fn new(admin_ids: BTreeSet<i64>) -> Self {
        Self { admin_ids }
    }

    pub fn is_admin(&self, user_id: i64) -> bool {
        user_id > 0 && self.admin_ids.contains(&user_id)
    }

    pub fn require_admin(&self, user_id: i64) -> Result<(), String> {
        if self.is_admin(user_id) {
            Ok(())
        } else {
            Err("抱歉，本机器人为私有频道管理机器人，仅管理员可用。".to_string())
        }
    }

    pub fn admin_ids(&self) -> &BTreeSet<i64> {
        &self.admin_ids
    }
}

pub fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for c in input.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(c),
        }
    }
    out
}

pub fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

pub fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Return `true` only for globally routable unicast IP addresses (blocks loopback,
/// RFC1918 private, link-local/metadata, CGNAT, unspecified, multicast, and reserved ranges).
pub fn is_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let oct = v4.octets();
            let is_this_network = oct[0] == 0;
            let is_cgnat = oct[0] == 100 && (oct[1] & 0xC0) == 64;
            let is_bench = oct[0] == 198 && (oct[1] & 0xFE) == 18;
            let is_doc = (oct[0] == 192 && oct[1] == 0 && oct[2] == 2)
                || (oct[0] == 198 && oct[1] == 51 && oct[2] == 100)
                || (oct[0] == 203 && oct[1] == 0 && oct[2] == 113);
            let is_reserved = oct[0] >= 240;
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_unspecified()
                || is_this_network
                || is_cgnat
                || is_bench
                || is_doc
                || is_reserved)
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_public_ip(std::net::IpAddr::V4(mapped));
            }
            let seg = v6.segments();
            let is_ula = (seg[0] & 0xFE00) == 0xFC00;
            let is_link_local = (seg[0] & 0xFFC0) == 0xFE80;
            let is_site_local = (seg[0] & 0xFFC0) == 0xFEC0;
            let is_doc = seg[0] == 0x2001 && seg[1] == 0x0DB8;
            let is_teredo = seg[0] == 0x2001 && seg[1] == 0x0000;
            let is_6to4 = seg[0] == 0x2002;
            let is_nat64_well_known = seg[0] == 0x0064
                && seg[1] == 0xFF9B
                && seg[2] == 0
                && seg[3] == 0
                && seg[4] == 0
                && seg[5] == 0;
            let is_nat64_local = seg[0] == 0x0064 && seg[1] == 0xFF9B && seg[2] == 0x0001;
            let is_discard = seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0;
            let is_ipv4_compat =
                seg[0] == 0 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 && seg[4] == 0 && seg[5] == 0;
            !(v6.is_loopback()
                || v6.is_multicast()
                || v6.is_unspecified()
                || is_ula
                || is_link_local
                || is_site_local
                || is_doc
                || is_teredo
                || is_6to4
                || is_nat64_well_known
                || is_nat64_local
                || is_discard
                || is_ipv4_compat)
        }
    }
}

pub fn is_safe_public_hostname(host: &str) -> bool {
    let lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
    !(lower.is_empty()
        || lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
        || lower.ends_with(".arpa")
        || lower.parse::<std::net::IpAddr>().is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_tokens_and_urls() {
        let secrets = vec!["my-super-secret".to_string()];
        let out = redact_secrets(
            "err my-super-secret 123456:ABCDEFGHIJKLMNOPQRSTUV https://a.b/c?x=1 token=abc",
            &secrets,
            true,
            None,
        );
        assert!(!out.contains("my-super-secret"));
        assert!(!out.contains("ABCDEFGHIJKLMNOPQRSTUV"));
        assert!(!out.contains("https://a.b"));
        assert!(out.contains("token=[REDACTED]"));
    }

    #[test]
    fn redacts_bot_url_headers_and_userinfo() {
        let out = redact_secrets(
            "POST https://api.telegram.org/bot123456789:ABCDEFGHIJKLMNOPQRSTUVWX/sendMessage\n\
             Cookie: ipb_member_id=123; ipb_pass_hash=abc; igneous=xyz\n\
             Authorization: AWS4-HMAC-SHA256 Credential=AKIA/2026 Signature=deadbeef\n\
             postgres://admin:superpass@db.internal:5432/app userhash=deadbeef1234",
            &[],
            false,
            None,
        );
        assert!(!out.contains("123456789:ABCDEFGHIJKLMNOPQRSTUVWX"));
        assert!(!out.contains("ipb_pass_hash=abc"));
        assert!(!out.contains("igneous=xyz"));
        assert!(!out.contains("Signature=deadbeef"));
        assert!(!out.contains("superpass"));
        assert!(!out.contains("deadbeef1234"));
        assert!(out.contains("postgres://[REDACTED]@db.internal:5432/app"));

        let json_hdr = redact_secrets(
            r#"{"Authorization": "Bearer super-secret-jwt", "Cookie": "ipb_pass_hash=abcdef"}"#,
            &[],
            false,
            None,
        );
        assert!(!json_hdr.contains("super-secret-jwt"));
        assert!(!json_hdr.contains("abcdef"));
    }
}
