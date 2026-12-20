use regex::Regex;
use std::collections::{BTreeSet, VecDeque};
use std::env;
use std::sync::{Arc, Mutex, OnceLock};

const SECRET_ENV_MARKERS: &[&str] = &[
    "TOKEN",
    "PASSWORD",
    "SECRET",
    "COOKIE",
    "API_KEY",
    "ACCESS_KEY",
    "KEY_ID",
    "APPLICATION_KEY",
    "USERHASH",
];

fn bot_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b\d{5,}:[A-Za-z0-9_-]{20,}\b").unwrap())
}

fn url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"https?://\S+").unwrap())
}

fn kv_secret_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)(password|token|secret|cookie|authorization)(["']?\s*[:=]\s*)(?:(?:Bearer|Key|Basic)\s+)?([^\s,}]+)"#).unwrap()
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
    }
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
}
