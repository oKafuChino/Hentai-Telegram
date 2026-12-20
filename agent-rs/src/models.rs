use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Page {
    pub number: u32,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChapterSnapshot {
    pub source_id: String,
    pub ordinal: i64,
    pub title: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MangaSnapshot {
    pub source: String,
    pub source_id: String,
    pub title: String,
    #[serde(default)]
    pub chapters: Vec<ChapterSnapshot>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ClaimedTask {
    pub id: String,
    pub source: String,
    pub source_id: String,
    pub snapshot: MangaSnapshot,
    #[serde(default)]
    pub attempts: u32,
    pub lease_token: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ClaimedChapter {
    pub id: i64,
    pub source_id: String,
    pub ordinal: i64,
    pub title: String,
    #[serde(default)]
    pub pages: Option<Vec<Page>>,
    #[serde(default)]
    pub image_urls: Option<Vec<String>>,
    #[serde(default)]
    pub telegraph_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ImagePolicy {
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
    "JPEG".to_string()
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

#[derive(Debug, Clone, Deserialize)]
pub struct StorageConfig {
    #[serde(default = "default_http_mode")]
    pub mode: String,
    #[serde(default)]
    pub upload_url: Option<String>,
}

fn default_http_mode() -> String {
    "http".to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub struct ClaimResponse {
    pub task: ClaimedTask,
    pub chapters: Vec<ClaimedChapter>,
    pub policy: ImagePolicy,
    #[serde(default = "default_storage")]
    pub storage: StorageConfig,
    #[serde(default = "default_hb_interval")]
    pub heartbeat_interval: u64,
}

fn default_storage() -> StorageConfig {
    StorageConfig {
        mode: "http".to_string(),
        upload_url: None,
    }
}

fn default_hb_interval() -> u64 {
    20
}

fn default_none<T>() -> Option<T> {
    None
}

#[derive(Debug, Clone, Deserialize)]
pub struct ApiEnvelope<T> {
    pub ok: bool,
    #[serde(default = "default_none")]
    pub data: Option<T>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HeartbeatResponse {
    #[serde(default)]
    pub drain_requested: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub cancel_requested: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProgressResponse {
    #[serde(default)]
    pub cancel_requested: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PresignResponse {
    pub upload_url: String,
    pub public_url: String,
    #[serde(default)]
    pub headers: std::collections::HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CompleteChapterPayload {
    pub chapter_id: i64,
    pub pages: Vec<Page>,
    pub image_urls: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HeartbeatRequest {
    pub status: String,
    pub capabilities: Vec<String>,
    pub meta: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_task_id: Option<String>,
}
