use std::env;
use std::path::PathBuf;
use url::Url;

const DEFAULT_NATIVE_SOURCES: &[&str] = &["jmcomic", "ehentai", "exhentai", "nhentai"];

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub master_url: String,
    pub worker_token: String,
    pub storage_root: PathBuf,
    pub capabilities: Vec<String>,
    pub download_concurrency: usize,
    pub operation_timeout_secs: u64,
    pub heartbeat_interval_secs: u64,
    pub poll_interval_secs: u64,
    pub disk_space_check_enabled: bool,
    pub min_free_space_gb: u64,
    pub exhentai_cookie: String,
    pub nhentai_api_key: String,
    pub jm_api_domains: Vec<String>,
    pub provider_command: Option<String>,
    pub telegraph_upload_url: String,
    pub catbox_userhash: String,
    pub max_chapter_pages: usize,
}

impl AgentConfig {
    pub fn from_env() -> Result<Self, String> {
        let master_url = env::var("MASTER_URL")
            .unwrap_or_default()
            .trim()
            .trim_end_matches('/')
            .to_string();
        if master_url.is_empty() {
            return Err("MASTER_URL 必须配置（Master 节点的 HTTP/HTTPS 地址）".to_string());
        }
        let parsed = Url::parse(&master_url)
            .map_err(|_| "MASTER_URL 必须是合法的 http:// 或 https:// 地址".to_string())?;
        if !matches!(parsed.scheme(), "http" | "https")
            || parsed.host_str().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err("MASTER_URL 必须是合法的 http:// 或 https:// 地址（不含查询参数或片段）".to_string());
        }

        let worker_token = env::var("WORKER_TOKEN")
            .unwrap_or_default()
            .trim()
            .to_string();
        if worker_token.is_empty() {
            return Err("WORKER_TOKEN 必须配置".to_string());
        }

        let provider_command = env::var("PROVIDER_COMMAND")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());

        let raw_sources = env::var("WORKER_SOURCES").unwrap_or_default();
        let capabilities = normalize_sources(&raw_sources, provider_command.is_some())?;

        let raw_jm_domains = env::var("JM_API_DOMAINS")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| env::var("PROVIDER_DOMAINS").ok())
            .unwrap_or_default();
        let jm_api_domains = parse_csv(&raw_jm_domains);

        let raw_upload = env::var("TELEGRAPH_UPLOAD_URL")
            .unwrap_or_default()
            .trim()
            .to_string();
        let telegraph_upload_url = if raw_upload.is_empty()
            || raw_upload.trim_end_matches('/') == "https://telegra.ph/upload"
        {
            "https://catbox.moe/user/api.php".to_string()
        } else {
            raw_upload
        };

        Ok(Self {
            master_url,
            worker_token,
            storage_root: PathBuf::from(
                env::var("STORAGE_ROOT").unwrap_or_else(|_| "./data/worker-storage".to_string()),
            ),
            capabilities,
            download_concurrency: parse_usize("DOWNLOAD_CONCURRENCY", 2).clamp(1, 16),
            operation_timeout_secs: parse_u64("OPERATION_TIMEOUT", 180).max(15),
            heartbeat_interval_secs: parse_u64("NODE_HEARTBEAT_INTERVAL", 20).max(5),
            poll_interval_secs: parse_u64("WORKER_POLL_INTERVAL", 3).clamp(1, 60),
            disk_space_check_enabled: parse_bool("DISK_SPACE_CHECK_ENABLED", false),
            min_free_space_gb: parse_u64("MIN_FREE_SPACE_GB", 2),
            exhentai_cookie: env::var("EXHENTAI_COOKIE")
                .unwrap_or_default()
                .trim()
                .to_string(),
            nhentai_api_key: env::var("NHENTAI_API_KEY")
                .unwrap_or_default()
                .trim()
                .to_string(),
            jm_api_domains,
            provider_command,
            telegraph_upload_url,
            catbox_userhash: env::var("CATBOX_USERHASH")
                .unwrap_or_default()
                .trim()
                .to_string(),
            max_chapter_pages: parse_usize("MAX_CHAPTER_PAGES", 2000).max(1),
        })
    }
}

pub fn normalize_sources(raw: &str, _has_command_provider: bool) -> Result<Vec<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(DEFAULT_NATIVE_SOURCES
            .iter()
            .map(|s| (*s).to_string())
            .collect());
    }

    let mut result = Vec::new();
    for part in trimmed.split(',') {
        let item = part.trim().to_ascii_lowercase();
        if item.is_empty() {
            continue;
        }
        let mapped = match item.as_str() {
            "jm" | "jmcomic" => "jmcomic",
            "ex" | "exhentai" => "exhentai",
            "eh" | "ehentai" => "ehentai",
            "nh" | "nhentai" => "nhentai",
            other => return Err(format!("不支持的图源能力: {other}")),
        };
        if !result.iter().any(|existing| existing == mapped) {
            result.push(mapped.to_string());
        }
    }
    if result.is_empty() {
        return Err("WORKER_SOURCES 至少需要包含一个有效图源".to_string());
    }
    Ok(result)
}

fn parse_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_bool(name: &str, default: bool) -> bool {
    match env::var(name) {
        Ok(val) if !val.trim().is_empty() => {
            matches!(
                val.trim().to_ascii_lowercase().as_str(),
                "true" | "1" | "yes"
            )
        }
        _ => default,
    }
}

fn parse_u64(name: &str, default: u64) -> u64 {
    env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default)
}

fn parse_usize(name: &str, default: usize) -> usize {
    env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_source_aliases_and_defaults() {
        assert_eq!(
            normalize_sources("", false).unwrap(),
            vec!["jmcomic", "ehentai", "exhentai", "nhentai"]
        );
        assert_eq!(
            normalize_sources("", true).unwrap(),
            vec!["jmcomic", "ehentai", "exhentai", "nhentai"]
        );
        assert_eq!(
            normalize_sources("ex,nh,EX", false).unwrap(),
            vec!["exhentai", "nhentai"]
        );
        assert!(normalize_sources("unknown", false).is_err());
    }
}
