use crate::models::{normalize_source_alias, ImagePolicy};
use std::collections::BTreeSet;
use std::env;
use std::fmt;
use url::Url;

pub const VALID_WORKER_SOURCES: &[&str] = &["jmcomic", "exhentai", "ehentai", "nhentai"];
pub const VALID_DISPATCH_POLICIES: &[&str] = &["affinity", "strict", "fifo"];
pub const VALID_STORAGE_TARGETS: &[&str] = &["local", "cloud"];
pub const DEFAULT_UPLOAD_URL: &str = "https://catbox.moe/user/api.php";

pub fn normalize_storage_target(raw: &str) -> Result<String, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "local" | "disk" | "fs" => Ok("local".to_string()),
        "cloud" | "s3" | "r2" | "b2" | "object" => Ok("cloud".to_string()),
        other => Err(format!(
            "不支持的存储目标: {other}（可选值: local、cloud、s3、r2、b2）"
        )),
    }
}

fn env_str(name: &str) -> String {
    env::var(name).unwrap_or_default().trim().to_string()
}

fn env_opt(names: &[&str]) -> String {
    for name in names {
        let val = env_str(name);
        if !val.is_empty() {
            return val;
        }
    }
    String::new()
}

fn env_i64(name: &str, default: i64) -> Result<i64, String> {
    match env::var(name) {
        Ok(v) if !v.trim().is_empty() => v
            .trim()
            .parse::<i64>()
            .map_err(|_| format!("{name} 必须是整数")),
        _ => Ok(default),
    }
}

fn env_bool(name: &str, default: bool) -> Result<bool, String> {
    match env::var(name) {
        Ok(v) if !v.trim().is_empty() => match v.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Ok(true),
            "false" | "0" | "no" | "off" => Ok(false),
            _ => Err(format!("{name} 必须是布尔值 (true/false/1/0/yes/no/on/off)")),
        },
        _ => Ok(default),
    }
}

fn validate_http_url(name: &str, raw: &str) -> Result<(), String> {
    if raw.is_empty() {
        return Ok(());
    }
    if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!("{name} 不能包含空白或控制字符"));
    }
    let parsed = Url::parse(raw)
        .map_err(|_| format!("{name} 必须是合法的 http:// 或 https:// 地址"))?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(format!("{name} 必须是合法的 http:// 或 https:// 地址"));
    }
    Ok(())
}

fn env_f64(name: &str, default: f64, low: Option<f64>, high: Option<f64>) -> Result<f64, String> {
    let mut val = match env::var(name) {
        Ok(v) if !v.trim().is_empty() => v
            .trim()
            .parse::<f64>()
            .map_err(|_| format!("{name} 必须是数字"))?,
        _ => default,
    };
    if !val.is_finite() {
        return Err(format!("{name} 必须是有限数字"));
    }
    if let Some(lo) = low {
        val = val.max(lo);
    }
    if let Some(hi) = high {
        val = val.min(hi);
    }
    Ok(val)
}

pub fn normalize_worker_sources(raw: &str) -> Result<Vec<String>, String> {
    let items: Vec<String> = raw
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if items.is_empty() {
        return Ok(VALID_WORKER_SOURCES
            .iter()
            .map(|s| (*s).to_string())
            .collect());
    }
    let mut out = Vec::new();
    for item in items {
        let mapped =
            normalize_source_alias(&item).ok_or_else(|| format!("不支持的图源能力: {item}"))?;
        if !out.iter().any(|s| s == mapped) {
            out.push(mapped.to_string());
        }
    }
    Ok(out)
}

pub fn parse_default_tags(raw: &str) -> Vec<String> {
    let mut candidates = Vec::new();
    for part in raw.split([',', '，', ';', '；', '\n', '\r']) {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let pieces: Vec<&str> = if trimmed.matches('#').count() > 1 {
            trimmed.split('#').collect()
        } else {
            vec![trimmed]
        };
        for piece in pieces {
            let clean = piece.trim().trim_start_matches('#').trim();
            if !clean.is_empty() {
                candidates.push(clean.to_string());
            }
        }
    }
    crate::models::normalize_tags(candidates)
}

#[derive(Clone)]
pub struct Settings {
    pub telegram_bot_token: String,
    pub allowed_user_ids: BTreeSet<i64>,
    pub telegram_channel_id: String,
    pub channel_default_tags: Vec<String>,
    pub database_url: String,
    pub storage_root: String,
    pub download_concurrency: usize,
    pub retry_max_attempts: u32,
    pub min_free_space_gb: u64,
    pub resume_free_space_gb: u64,
    pub disk_space_check_enabled: bool,
    pub provider_command: String,
    pub provider_domains: Vec<String>,
    pub jm_api_domains: Vec<String>,
    pub update_command: String,
    pub exhentai_cookie: String,
    pub nhentai_api_key: String,
    pub operation_timeout: u64,
    pub max_page_bytes: u64,
    pub max_pixels: u64,
    pub max_chapter_pages: usize,
    pub max_task_bytes: u64,
    pub telegraph_api_url: String,
    pub telegraph_upload_url: String,
    pub telegraph_access_token: String,
    pub telegraph_author_name: String,
    pub telegraph_author_url: String,
    pub telegraph_max_images_per_page: usize,
    pub telegraph_cover_jpeg: bool,
    pub telegraph_publish_delay: f64,
    pub telegram_cache_chat_id: String,
    pub instant_view_prewarm_delay: f64,
    pub catbox_userhash: String,
    pub s3_endpoint_url: String,
    pub s3_bucket_name: String,
    pub s3_access_key_id: String,
    pub s3_secret_access_key: String,
    pub s3_public_url: String,
    pub s3_region_name: String,
    pub s3_key_prefix: String,
    pub storage_local_enabled: bool,
    pub storage_cloud_enabled: bool,
    pub storage_primary: String,
    pub storage_backup_enabled: bool,
    pub storage_backup_media: bool,
    pub local_storage_public_url: String,
    pub image_format: String,
    pub image_optimize_enabled: bool,
    pub image_jpeg_quality: u8,
    pub image_max_width: u32,
    pub image_min_compress_bytes: u64,
    pub max_width_bw: u32,
    pub max_width_color: u32,
    pub max_slice_height: u32,
    pub quality_bw: u8,
    pub quality_color: u8,
    pub grayscale_threshold: f32,
    pub miniapp_enabled: bool,
    pub miniapp_host: String,
    pub miniapp_port: u16,
    pub miniapp_public_url: String,
    pub miniapp_init_data_ttl: i64,
    pub miniapp_send_bot_notifications: bool,
    pub multi_node_enabled: bool,
    pub local_worker_enabled: bool,
    pub worker_api_enabled: bool,
    pub worker_compress_on_master: bool,
    pub worker_compress_concurrency: usize,
    pub experimental_shard_enabled: bool,
    pub experimental_shard_pages: usize,
    pub node_lease_seconds: i64,
    pub node_heartbeat_interval: i64,
    pub node_dispatch_policy: String,
}

impl fmt::Debug for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Settings")
            .field("telegram_bot_token", &"<redacted>")
            .field("allowed_user_ids", &self.allowed_user_ids)
            .field("telegram_channel_id", &self.telegram_channel_id)
            .field("channel_default_tags", &self.channel_default_tags)
            .field("database_url", &self.database_url)
            .field("storage_root", &self.storage_root)
            .field("s3_bucket_name", &self.s3_bucket_name)
            .field("storage_local_enabled", &self.storage_local_enabled)
            .field("storage_cloud_enabled", &self.storage_cloud_enabled)
            .field("storage_primary", &self.storage_primary)
            .field("storage_backup_enabled", &self.storage_backup_enabled)
            .field("storage_backup_media", &self.storage_backup_media)
            .field("miniapp_enabled", &self.miniapp_enabled)
            .field("miniapp_port", &self.miniapp_port)
            .field("multi_node_enabled", &self.multi_node_enabled)
            .field("node_dispatch_policy", &self.node_dispatch_policy)
            .finish()
    }
}

impl Settings {
    pub fn from_env() -> Result<Self, String> {
        let token = env_str("TELEGRAM_BOT_TOKEN");
        if token.is_empty()
            || token == "replace-me"
            || token.contains("...")
            || token.starts_with("123456789:ABCDEF")
            || token
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '?' | '#'))
        {
            return Err("TELEGRAM_BOT_TOKEN 必须配置为有效的 Bot Token".to_string());
        }
        let users_raw = env_str("TELEGRAM_ALLOWED_USER_IDS");
        if users_raw.is_empty() {
            return Err("TELEGRAM_ALLOWED_USER_IDS 必须配置至少一个管理员数字 ID".to_string());
        }
        let mut allowed = BTreeSet::new();
        for part in users_raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let id = part
                .parse::<i64>()
                .map_err(|_| "TELEGRAM_ALLOWED_USER_IDS 必须是逗号分隔的数字 ID".to_string())?;
            if id <= 0 {
                return Err("TELEGRAM_ALLOWED_USER_IDS 必须包含正整数 ID".to_string());
            }
            allowed.insert(id);
        }
        if allowed.is_empty() {
            return Err("TELEGRAM_ALLOWED_USER_IDS 必须包含正整数 ID".to_string());
        }

        let minimum = env_i64("MIN_FREE_SPACE_GB", 2)?;
        let resume = env_i64("RESUME_FREE_SPACE_GB", 5)?;
        if minimum < 0 || resume <= minimum {
            return Err("RESUME_FREE_SPACE_GB 必须大于 MIN_FREE_SPACE_GB".to_string());
        }

        let raw_upload = env_str("TELEGRAPH_UPLOAD_URL");
        let upload_url = if raw_upload.is_empty()
            || raw_upload.trim_end_matches('/') == "https://telegra.ph/upload"
        {
            DEFAULT_UPLOAD_URL.to_string()
        } else {
            validate_http_url("TELEGRAPH_UPLOAD_URL", &raw_upload)?;
            raw_upload
        };

        let r2_acc = env_str("R2_ACCOUNT_ID");
        if !r2_acc.is_empty()
            && !r2_acc
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err("R2_ACCOUNT_ID 只能包含字母、数字和连字符".to_string());
        }
        let r2_default_ep = if r2_acc.is_empty() {
            String::new()
        } else {
            format!("https://{r2_acc}.r2.cloudflarestorage.com")
        };
        let mut s3_endpoint = env_opt(&["S3_ENDPOINT_URL", "R2_ENDPOINT_URL", "B2_ENDPOINT_URL"]);
        if s3_endpoint.is_empty() {
            s3_endpoint = r2_default_ep;
        }
        validate_http_url("S3_ENDPOINT_URL", &s3_endpoint)?;
        let s3_bucket = env_opt(&["S3_BUCKET_NAME", "R2_BUCKET_NAME", "B2_BUCKET_NAME"]);
        if !s3_bucket.is_empty()
            && s3_bucket
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '?' | '#'))
        {
            return Err("S3_BUCKET_NAME 包含非法字符".to_string());
        }
        let s3_key_id = env_opt(&["S3_ACCESS_KEY_ID", "R2_ACCESS_KEY_ID", "B2_KEY_ID"]);
        let s3_secret = env_opt(&[
            "S3_SECRET_ACCESS_KEY",
            "R2_SECRET_ACCESS_KEY",
            "B2_APPLICATION_KEY",
        ]);
        let s3_public = env_opt(&[
            "S3_PUBLIC_URL",
            "R2_PUBLIC_URL",
            "R2_CUSTOM_DOMAIN",
            "B2_PUBLIC_URL",
        ]);
        if !s3_public.is_empty() {
            let check_pub = if s3_public.contains("://") {
                s3_public.clone()
            } else {
                format!("https://{s3_public}")
            };
            validate_http_url("S3_PUBLIC_URL", &check_pub)?;
        }
        let s3_region = {
            let r = env_opt(&["S3_REGION_NAME", "R2_REGION_NAME", "B2_REGION_NAME"]);
            if r.is_empty() {
                "auto".to_string()
            } else {
                r
            }
        };
        let s3_prefix = {
            let p = env_opt(&["S3_KEY_PREFIX", "R2_KEY_PREFIX"]);
            if p.is_empty() {
                "manga/".to_string()
            } else {
                p
            }
        };

        let s3_is_configured = !s3_endpoint.is_empty()
            && !s3_bucket.is_empty()
            && !s3_key_id.is_empty()
            && !s3_secret.is_empty();
        let storage_local_enabled = env_bool("STORAGE_LOCAL_ENABLED", true)?;
        let storage_cloud_enabled = env_bool("STORAGE_CLOUD_ENABLED", s3_is_configured)?;
        if storage_cloud_enabled && !s3_is_configured {
            return Err(
                "已启用 STORAGE_CLOUD_ENABLED=true，但 S3/R2/B2 对象存储配置不完整".to_string(),
            );
        }
        if !storage_local_enabled && !storage_cloud_enabled {
            return Err(
                "STORAGE_LOCAL_ENABLED 和 STORAGE_CLOUD_ENABLED 不能同时为 false".to_string(),
            );
        }
        let raw_primary = env_str("STORAGE_PRIMARY");
        let storage_primary = if raw_primary.is_empty() {
            if storage_cloud_enabled && s3_is_configured {
                "cloud".to_string()
            } else {
                "local".to_string()
            }
        } else {
            let norm = normalize_storage_target(&raw_primary)?;
            if norm == "local" && !storage_local_enabled {
                return Err("STORAGE_PRIMARY=local 与 STORAGE_LOCAL_ENABLED=false 冲突".to_string());
            }
            if norm == "cloud" && !storage_cloud_enabled {
                return Err("STORAGE_PRIMARY=cloud 与 STORAGE_CLOUD_ENABLED=false 冲突".to_string());
            }
            norm
        };
        let storage_backup_enabled = env_bool("STORAGE_BACKUP_ENABLED", true)?;
        let storage_backup_media = env_bool("STORAGE_BACKUP_MEDIA", false)?;
        let local_storage_public_url = env_str("LOCAL_STORAGE_PUBLIC_URL")
            .trim_end_matches('/')
            .to_string();
        if !local_storage_public_url.is_empty() {
            if local_storage_public_url
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
            {
                return Err("LOCAL_STORAGE_PUBLIC_URL 不能包含空白或控制字符".to_string());
            }
            let parsed = Url::parse(&local_storage_public_url).map_err(|_| {
                "LOCAL_STORAGE_PUBLIC_URL 必须是合法的 http:// 或 https:// 地址".to_string()
            })?;
            if !matches!(parsed.scheme(), "http" | "https")
                || parsed.host_str().is_none()
                || !parsed.username().is_empty()
                || parsed.password().is_some()
            {
                return Err(
                    "LOCAL_STORAGE_PUBLIC_URL 必须是合法的 http:// 或 https:// 地址".to_string(),
                );
            }
        }

        let mut img_format = env_str("IMAGE_FORMAT").to_ascii_uppercase();
        if img_format.is_empty() {
            img_format = "WEBP".to_string();
        }
        if img_format == "JPG" {
            img_format = "JPEG".to_string();
        }
        if !matches!(img_format.as_str(), "WEBP" | "JPEG") {
            return Err(format!("不支持的 IMAGE_FORMAT: {img_format}（仅支持 WEBP 或 JPEG）"));
        }

        let miniapp_enabled = env_bool("MINIAPP_ENABLED", false)?;
        let miniapp_host = {
            let h = env_str("MINIAPP_HOST");
            if h.is_empty() {
                "127.0.0.1".to_string()
            } else {
                h
            }
        };
        let miniapp_port_i64 = env_i64("MINIAPP_PORT", 8080)?;
        if !(1..=65535).contains(&miniapp_port_i64) {
            return Err("miniapp_port 必须在 1 到 65535 之间".to_string());
        }
        let miniapp_public_url = env_str("MINIAPP_PUBLIC_URL")
            .trim_end_matches('/')
            .to_string();
        if !miniapp_public_url.is_empty() {
            if miniapp_public_url
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
            {
                return Err("MINIAPP_PUBLIC_URL 不能包含空白或控制字符".to_string());
            }
            let parsed = Url::parse(&miniapp_public_url)
                .map_err(|_| "MINIAPP_PUBLIC_URL 必须是合法的 https:// 公网地址".to_string())?;
            if parsed.scheme() != "https"
                || parsed.host_str().is_none()
                || !parsed.username().is_empty()
                || parsed.password().is_some()
            {
                return Err("MINIAPP_PUBLIC_URL 必须是合法的 https:// 公网地址".to_string());
            }
        } else if miniapp_enabled {
            return Err(
                "启用 MINIAPP_ENABLED 时必须配置以 https:// 开头的 MINIAPP_PUBLIC_URL".to_string(),
            );
        }

        let multi_node_enabled = env_bool("MULTI_NODE_ENABLED", false)?;
        let local_worker_enabled = env_bool("LOCAL_WORKER_ENABLED", true)?;
        let worker_api_enabled = env_bool("WORKER_API_ENABLED", multi_node_enabled)?;
        let worker_compress_on_master = env_bool("WORKER_COMPRESS_ON_MASTER", true)?;
        let worker_compress_concurrency =
            env_i64("WORKER_COMPRESS_CONCURRENCY", 2)?.clamp(1, 16) as usize;
        let experimental_shard_enabled = env_bool("EXPERIMENTAL_SHARD_ENABLED", false)?;
        let experimental_shard_pages = env_i64("EXPERIMENTAL_SHARD_PAGES", 0)?.clamp(0, 64) as usize;
        let node_lease_seconds = env_i64("NODE_LEASE_SECONDS", 120)?;
        let node_heartbeat_interval = env_i64("NODE_HEARTBEAT_INTERVAL", 20)?;
        if node_lease_seconds < 30 {
            return Err("NODE_LEASE_SECONDS 不能小于 30".to_string());
        }
        if node_heartbeat_interval < 5 || node_heartbeat_interval >= node_lease_seconds {
            return Err("NODE_HEARTBEAT_INTERVAL 必须在 5 到 NODE_LEASE_SECONDS 之间".to_string());
        }
        let node_dispatch_policy = {
            let p = env_str("NODE_DISPATCH_POLICY").to_ascii_lowercase();
            if p.is_empty() {
                "affinity".to_string()
            } else {
                p
            }
        };
        if !VALID_DISPATCH_POLICIES.contains(&node_dispatch_policy.as_str()) {
            return Err("NODE_DISPATCH_POLICY 必须是 affinity、strict 或 fifo".to_string());
        }

        let settings = Self {
            telegram_bot_token: token,
            allowed_user_ids: allowed,
            telegram_channel_id: env_str("TELEGRAM_CHANNEL_ID"),
            channel_default_tags: parse_default_tags(&env_str("CHANNEL_DEFAULT_TAGS")),
            database_url: {
                let u = env_str("DATABASE_URL");
                if u.is_empty() {
                    "sqlite+aiosqlite:///./data/app/hentai_telegram.db".to_string()
                } else {
                    u
                }
            },
            storage_root: {
                let r = env_str("STORAGE_ROOT");
                if r.is_empty() {
                    "./data/storage".to_string()
                } else {
                    r
                }
            },
            download_concurrency: env_i64("DOWNLOAD_CONCURRENCY", 2)?.max(0) as usize,
            retry_max_attempts: env_i64("RETRY_MAX_ATTEMPTS", 3)?.max(0) as u32,
            min_free_space_gb: minimum as u64,
            resume_free_space_gb: resume as u64,
            disk_space_check_enabled: env_bool("DISK_SPACE_CHECK_ENABLED", false)?,
            provider_command: env_str("PROVIDER_COMMAND"),
            provider_domains: env_str("PROVIDER_DOMAINS")
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
            jm_api_domains: env_str("JM_API_DOMAINS")
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
            update_command: env_str("UPDATE_COMMAND"),
            exhentai_cookie: env_str("EXHENTAI_COOKIE"),
            nhentai_api_key: env_str("NHENTAI_API_KEY"),
            operation_timeout: env_i64("OPERATION_TIMEOUT", 300)?.max(0) as u64,
            max_page_bytes: env_i64("MAX_PAGE_BYTES", 30 * 1024 * 1024)?.max(0) as u64,
            max_pixels: env_i64("MAX_PIXELS", 50_000_000)?.max(0) as u64,
            max_chapter_pages: env_i64("MAX_CHAPTER_PAGES", 2000)?.max(0) as usize,
            max_task_bytes: env_i64("MAX_TASK_BYTES", 10 * 1024 * 1024 * 1024)?.max(0) as u64,
            telegraph_api_url: {
                let u = env_str("TELEGRAPH_API_URL");
                if u.is_empty() {
                    "https://api.telegra.ph".to_string()
                } else {
                    let clean = u.trim_end_matches('/').to_string();
                    validate_http_url("TELEGRAPH_API_URL", &clean)?;
                    clean
                }
            },
            telegraph_upload_url: upload_url,
            telegraph_access_token: env_str("TELEGRAPH_ACCESS_TOKEN"),
            telegraph_author_name: {
                let n = env_str("TELEGRAPH_AUTHOR_NAME");
                if n.is_empty() {
                    "Hentai-Telegram".to_string()
                } else {
                    n
                }
            },
            telegraph_author_url: {
                let u = env_str("TELEGRAPH_AUTHOR_URL");
                validate_http_url("TELEGRAPH_AUTHOR_URL", &u)?;
                u
            },
            telegraph_max_images_per_page: env_i64("TELEGRAPH_MAX_IMAGES_PER_PAGE", 100)?.max(0)
                as usize,
            telegraph_cover_jpeg: env_bool("TELEGRAPH_COVER_JPEG", true)?,
            telegraph_publish_delay: env_f64(
                "TELEGRAPH_PUBLISH_DELAY",
                15.0,
                Some(0.0),
                Some(120.0),
            )?,
            telegram_cache_chat_id: env_opt(&["TELEGRAM_CACHE_CHAT_ID", "TG_CACHE_CHAT_ID"]),
            instant_view_prewarm_delay: env_f64(
                "INSTANT_VIEW_PREWARM_DELAY",
                3.0,
                Some(0.0),
                Some(15.0),
            )?,
            catbox_userhash: env_str("CATBOX_USERHASH"),
            s3_endpoint_url: s3_endpoint,
            s3_bucket_name: s3_bucket,
            s3_access_key_id: s3_key_id,
            s3_secret_access_key: s3_secret,
            s3_public_url: s3_public,
            s3_region_name: s3_region,
            s3_key_prefix: s3_prefix,
            storage_local_enabled,
            storage_cloud_enabled,
            storage_primary,
            storage_backup_enabled,
            storage_backup_media,
            local_storage_public_url,
            image_format: img_format,
            image_optimize_enabled: env_bool("IMAGE_OPTIMIZE_ENABLED", true)?,
            image_jpeg_quality: env_i64("IMAGE_JPEG_QUALITY", 85)?.clamp(50, 95) as u8,
            image_max_width: env_i64("IMAGE_MAX_WIDTH", 1600)?.max(0) as u32,
            image_min_compress_bytes: env_i64("IMAGE_MIN_COMPRESS_BYTES", 100 * 1024)?.max(0)
                as u64,
            max_width_bw: env_i64("MAX_WIDTH_BW", 1280)?.max(0) as u32,
            max_width_color: env_i64("MAX_WIDTH_COLOR", 1440)?.max(0) as u32,
            max_slice_height: env_i64("MAX_SLICE_HEIGHT", 2400)?.max(0) as u32,
            quality_bw: env_i64("QUALITY_BW", 75)?.clamp(50, 95) as u8,
            quality_color: env_i64("QUALITY_COLOR", 80)?.clamp(50, 95) as u8,
            grayscale_threshold: env_f64("GRAYSCALE_THRESHOLD", 3.5, Some(0.0), None)? as f32,
            miniapp_enabled,
            miniapp_host,
            miniapp_port: miniapp_port_i64 as u16,
            miniapp_public_url,
            miniapp_init_data_ttl: env_i64("MINIAPP_INIT_DATA_TTL", 86400)?,
            miniapp_send_bot_notifications: env_bool("MINIAPP_SEND_BOT_NOTIFICATIONS", true)?,
            multi_node_enabled,
            local_worker_enabled,
            worker_api_enabled,
            worker_compress_on_master,
            worker_compress_concurrency,
            experimental_shard_enabled,
            experimental_shard_pages,
            node_lease_seconds,
            node_heartbeat_interval,
            node_dispatch_policy,
        };
        settings.validate()?;
        Ok(settings)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.download_concurrency == 0
            || self.retry_max_attempts == 0
            || self.operation_timeout == 0
            || self.max_page_bytes == 0
            || self.max_pixels == 0
            || self.max_chapter_pages == 0
            || self.max_task_bytes == 0
            || self.telegraph_max_images_per_page == 0
            || self.miniapp_init_data_ttl <= 0
        {
            return Err("核心数值配置项必须为正整数".to_string());
        }
        Ok(())
    }

    pub fn s3_configured(&self) -> bool {
        !self.s3_endpoint_url.is_empty()
            && !self.s3_bucket_name.is_empty()
            && !self.s3_access_key_id.is_empty()
            && !self.s3_secret_access_key.is_empty()
    }

    pub fn effective_local_public_url(&self) -> String {
        if !self.local_storage_public_url.is_empty() {
            self.local_storage_public_url.clone()
        } else if self.miniapp_enabled && !self.miniapp_public_url.is_empty() {
            format!("{}/media", self.miniapp_public_url.trim_end_matches('/'))
        } else {
            String::new()
        }
    }

    pub fn image_policy(&self) -> ImagePolicy {
        ImagePolicy {
            download_concurrency: self.download_concurrency.max(1),
            max_page_bytes: self.max_page_bytes,
            max_pixels: self.max_pixels,
            max_chapter_pages: self.max_chapter_pages,
            max_task_bytes: self.max_task_bytes,
            image_format: self.image_format.clone(),
            image_optimize_enabled: self.image_optimize_enabled,
            max_width_bw: self.max_width_bw,
            max_width_color: self.max_width_color,
            max_slice_height: self.max_slice_height,
            quality_bw: self.quality_bw,
            quality_color: self.quality_color,
            grayscale_threshold: self.grayscale_threshold,
            image_min_compress_bytes: self.image_min_compress_bytes,
            telegraph_cover_jpeg: self.telegraph_cover_jpeg,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_default_tags;

    #[test]
    fn parse_default_tags_handles_common_separators() {
        assert_eq!(
            parse_default_tags("#原创, 汉化，全彩; 搬运\n#原创"),
            vec!["原创", "汉化", "全彩", "搬运"]
        );
        assert_eq!(parse_default_tags("#a #b  #c"), vec!["a", "b", "c"]);
        assert_eq!(parse_default_tags("  blue archive ,  c104 "), vec!["blue archive", "c104"]);
        assert!(parse_default_tags(" , ; # ").is_empty());
    }
}
