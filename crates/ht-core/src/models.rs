use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::str::FromStr;

pub const ALL_SOURCES: &[&str] = &["jmcomic", "exhentai", "ehentai", "nhentai"];
pub const GALLERY_SOURCES: &[&str] = &["ehentai", "exhentai", "nhentai"];

pub fn is_gallery_source(source: &str) -> bool {
    GALLERY_SOURCES.contains(&source.to_ascii_lowercase().as_str())
}

pub fn normalize_source_alias(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "jm" | "jmcomic" => Some("jmcomic"),
        "ex" | "exhentai" => Some("exhentai"),
        "eh" | "ehentai" => Some("ehentai"),
        "nh" | "nhentai" => Some("nhentai"),
        _ => None,
    }
}

pub fn source_display_name(source: &str) -> &str {
    match source.to_ascii_lowercase().as_str() {
        "jm" | "jmcomic" => "JMComic",
        "ehentai" => "E-Hentai",
        "exhentai" => "ExHentai",
        "nhentai" => "nHentai",
        _ => source,
    }
}

pub fn source_prefix(source: &str) -> Option<&'static str> {
    match source.to_ascii_lowercase().as_str() {
        "ehentai" => Some("EH"),
        "exhentai" => Some("EX"),
        "nhentai" => Some("NH"),
        "jm" | "jmcomic" => Some("JM"),
        _ => None,
    }
}

pub fn manga_display_id(source: &str, source_id: &str) -> String {
    let lower = source.to_ascii_lowercase();
    match lower.as_str() {
        "ehentai" => format!("EH{source_id}"),
        "exhentai" => format!("EX{source_id}"),
        "nhentai" => format!("NH{source_id}"),
        _ => {
            if source_id.to_ascii_uppercase().starts_with("JM") {
                source_id.to_string()
            } else {
                format!("JM{source_id}")
            }
        }
    }
}

pub fn manga_storage_id(source: &str, source_id: &str) -> String {
    let lower = source.to_ascii_lowercase();
    if is_gallery_source(&lower) {
        format!("{lower}-{source_id}")
    } else {
        source_id.to_string()
    }
}

pub fn normalize_tags<S: AsRef<str>>(values: impl IntoIterator<Item = S>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut result = Vec::new();
    for raw in values {
        let filtered: String = raw
            .as_ref()
            .chars()
            .filter(|&c| {
                let code = c as u32;
                c == '\t'
                    || c == '\n'
                    || c == '\r'
                    || (0x20..=0xD7FF).contains(&code)
                    || (0xE000..=0xFFFD).contains(&code)
                    || (0x10000..=0x10FFFF).contains(&code)
            })
            .collect();
        let collapsed: String = filtered
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(100)
            .collect();
        if !collapsed.is_empty() && seen.insert(collapsed.clone()) {
            result.push(collapsed);
            if result.len() >= 100 {
                break;
            }
        }
    }
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TaskStatus {
    Queued,
    Downloading,
    Uploading,
    ReadyToPublish,
    Publishing,
    Completed,
    RetryWait,
    PausedDisk,
    Failed,
    CancelRequested,
    Cancelled,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "QUEUED",
            Self::Downloading => "DOWNLOADING",
            Self::Uploading => "UPLOADING",
            Self::ReadyToPublish => "READY_TO_PUBLISH",
            Self::Publishing => "PUBLISHING",
            Self::Completed => "COMPLETED",
            Self::RetryWait => "RETRY_WAIT",
            Self::PausedDisk => "PAUSED_DISK",
            Self::Failed => "FAILED",
            Self::CancelRequested => "CANCEL_REQUESTED",
            Self::Cancelled => "CANCELLED",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    pub fn status_label(code: &str) -> &'static str {
        match code {
            "QUEUED" => "⏳ 排队中",
            "DOWNLOADING" => "📥 正在下载图片",
            "UPLOADING" => "☁️ 正在转存至 Telegraph",
            "READY_TO_PUBLISH" => "📦 图片已传完，等待发布",
            "PUBLISHING" => "📢 正在发布到 Telegram 频道",
            "COMPLETED" => "✅ 已成功发布到频道",
            "FAILED" => "❌ 任务失败",
            "RETRY_WAIT" => "🔄 等待自动重试",
            "PAUSED_DISK" => "⏸ 磁盘空间不足已暂停",
            "CANCEL_REQUESTED" => "⏳ 正在取消任务",
            "CANCELLED" => "🚫 任务已取消",
            _ => "未知状态",
        }
    }
}

impl fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TaskStatus {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "QUEUED" => Ok(Self::Queued),
            "DOWNLOADING" => Ok(Self::Downloading),
            "UPLOADING" => Ok(Self::Uploading),
            "READY_TO_PUBLISH" => Ok(Self::ReadyToPublish),
            "PUBLISHING" => Ok(Self::Publishing),
            "COMPLETED" => Ok(Self::Completed),
            "RETRY_WAIT" => Ok(Self::RetryWait),
            "PAUSED_DISK" => Ok(Self::PausedDisk),
            "FAILED" => Ok(Self::Failed),
            "CANCEL_REQUESTED" => Ok(Self::CancelRequested),
            "CANCELLED" => Ok(Self::Cancelled),
            other => Err(format!("unknown task status: {other}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    pub number: u32,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chapter {
    pub source_id: String,
    pub ordinal: i64,
    pub title: String,
    #[serde(default)]
    pub pages: Vec<Page>,
    #[serde(default)]
    pub telegraph_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manga {
    pub source: String,
    pub source_id: String,
    pub title: String,
    #[serde(default)]
    pub authors: Vec<String>,
    #[serde(default)]
    pub chapters: Vec<Chapter>,
    #[serde(default)]
    pub cover_url: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub index_url: Option<String>,
}

pub fn encode_manga(manga: &Manga) -> String {
    serde_json::to_string(manga).unwrap_or_else(|_| "{}".to_string())
}

pub fn decode_manga(raw: &str) -> Result<Manga, serde_json::Error> {
    let mut manga: Manga = serde_json::from_str(raw)?;
    manga.tags = normalize_tags(manga.tags);
    Ok(manga)
}

pub fn decode_manga_value(val: &Value) -> Result<Manga, serde_json::Error> {
    let mut manga: Manga = serde_json::from_value(val.clone())?;
    manga.tags = normalize_tags(manga.tags);
    Ok(manga)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImagePolicy {
    #[serde(default = "default_download_concurrency")]
    pub download_concurrency: usize,
    #[serde(default = "default_page_bytes")]
    pub max_page_bytes: u64,
    #[serde(default = "default_max_pixels")]
    pub max_pixels: u64,
    #[serde(default = "default_max_chapter_pages")]
    pub max_chapter_pages: usize,
    #[serde(default = "default_max_task_bytes")]
    pub max_task_bytes: u64,
    #[serde(default = "default_image_format")]
    pub image_format: String,
    #[serde(default = "default_true")]
    pub image_optimize_enabled: bool,
    #[serde(default = "default_max_width_bw")]
    pub max_width_bw: u32,
    #[serde(default = "default_max_width_color")]
    pub max_width_color: u32,
    #[serde(default = "default_max_slice_height")]
    pub max_slice_height: u32,
    #[serde(default = "default_quality_bw")]
    pub quality_bw: u8,
    #[serde(default = "default_quality_color")]
    pub quality_color: u8,
    #[serde(default = "default_gray_threshold")]
    pub grayscale_threshold: f32,
    #[serde(default = "default_min_compress_bytes")]
    pub image_min_compress_bytes: u64,
    #[serde(default = "default_true")]
    pub telegraph_cover_jpeg: bool,
}

fn default_download_concurrency() -> usize {
    2
}
fn default_page_bytes() -> u64 {
    30 * 1024 * 1024
}
fn default_max_pixels() -> u64 {
    50_000_000
}
fn default_max_chapter_pages() -> usize {
    2000
}
fn default_max_task_bytes() -> u64 {
    10 * 1024 * 1024 * 1024
}
fn default_image_format() -> String {
    "WEBP".to_string()
}
fn default_true() -> bool {
    true
}
fn default_max_width_bw() -> u32 {
    1280
}
fn default_max_width_color() -> u32 {
    1440
}
fn default_max_slice_height() -> u32 {
    2400
}
fn default_quality_bw() -> u8 {
    75
}
fn default_quality_color() -> u8 {
    80
}
fn default_gray_threshold() -> f32 {
    3.5
}
fn default_min_compress_bytes() -> u64 {
    100 * 1024
}

impl Default for ImagePolicy {
    fn default() -> Self {
        Self {
            download_concurrency: default_download_concurrency(),
            max_page_bytes: default_page_bytes(),
            max_pixels: default_max_pixels(),
            max_chapter_pages: default_max_chapter_pages(),
            max_task_bytes: default_max_task_bytes(),
            image_format: default_image_format(),
            image_optimize_enabled: true,
            max_width_bw: default_max_width_bw(),
            max_width_color: default_max_width_color(),
            max_slice_height: default_max_slice_height(),
            quality_bw: default_quality_bw(),
            quality_color: default_quality_color(),
            grayscale_threshold: default_gray_threshold(),
            image_min_compress_bytes: default_min_compress_bytes(),
            telegraph_cover_jpeg: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_and_storage_ids() {
        assert_eq!(manga_display_id("jmcomic", "123"), "JM123");
        assert_eq!(manga_display_id("jmcomic", "JM123"), "JM123");
        assert_eq!(manga_display_id("ehentai", "99"), "EH99");
        assert_eq!(manga_display_id("exhentai", "99"), "EX99");
        assert_eq!(manga_display_id("nhentai", "99"), "NH99");
        assert_eq!(manga_storage_id("jmcomic", "123"), "123");
        assert_eq!(manga_storage_id("nhentai", "99"), "nhentai-99");
    }

    #[test]
    fn tags_normalize_and_dedup() {
        let tags = normalize_tags(["  a   b ", "a b", "\0", "c"]);
        assert_eq!(tags, vec!["a b", "c"]);
    }
}
