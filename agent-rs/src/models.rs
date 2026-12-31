pub use ht_core::{ImagePolicy, Page};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct ChapterSnapshot {
    pub source_id: String,
    pub ordinal: i64,
    pub title: String,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct MangaSnapshot {
    pub source: String,
    pub source_id: String,
    pub title: String,
    #[serde(default)]
    pub chapters: Vec<ChapterSnapshot>,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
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
#[allow(dead_code)]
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
#[allow(dead_code)]
pub struct ClaimedShard {
    pub id: String,
    pub chapter_id: i64,
    pub chapter_ordinal: i64,
    pub shard_index: i64,
    pub total_shards: i64,
    pub start_page: i64,
    pub end_page: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ClaimResponse {
    pub task: ClaimedTask,
    #[serde(default)]
    pub shard: Option<ClaimedShard>,
    pub chapters: Vec<ClaimedChapter>,
    pub policy: ImagePolicy,
    #[serde(default = "default_storage")]
    pub storage: StorageConfig,
    #[serde(default)]
    pub compress_on_master: bool,
    #[serde(default = "default_one")]
    pub compress_threads: usize,
    #[serde(default)]
    pub upload_to_master: bool,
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

fn default_one() -> usize {
    1
}

fn default_none<T>() -> Option<T> {
    None
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct ApiEnvelope<T> {
    pub ok: bool,
    #[serde(default = "default_none")]
    pub data: Option<T>,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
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

#[derive(Debug, Clone, Deserialize)]
pub struct RawUploadResponse {
    #[serde(default)]
    pub image_urls: Vec<String>,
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
