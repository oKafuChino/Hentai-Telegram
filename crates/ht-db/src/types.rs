use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub const TERMINAL_STATUSES: &[&str] = &["COMPLETED", "FAILED", "CANCELLED"];
pub const ACTIVE_LEASE_STATUSES: &[&str] = &["DOWNLOADING", "UPLOADING", "CANCEL_REQUESTED"];
pub const WORKER_COMPRESS_DB_KEY: &str = "worker_compress_on_master";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRow {
    pub id: String,
    pub manga_id: i64,
    pub snapshot: String,
    pub user_id: i64,
    pub chat_id: i64,
    pub message_id: Option<i64>,
    pub channel_message_id: Option<i64>,
    pub status: String,
    pub phase: String,
    pub attempts: i64,
    pub next_at: f64,
    pub cancel_requested: bool,
    pub error_code: Option<String>,
    pub error: Option<String>,
    pub progress: String,
    pub assigned_node_id: Option<String>,
    pub assigned_node_name: Option<String>,
    pub lease_token: Option<String>,
    pub lease_expires_at: Option<f64>,
    pub started_at: Option<f64>,
    pub uploaded_at: Option<f64>,
    #[serde(default)]
    pub is_sharded: bool,
    pub created_at: f64,
    pub updated_at: f64,
    // Optional joined manga columns
    pub title: Option<String>,
    pub source: Option<String>,
    pub jm_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChapterRow {
    pub id: i64,
    pub manga_id: i64,
    pub source_id: String,
    pub ordinal: i64,
    pub title: String,
    pub pages: Option<String>,
    pub image_urls: Option<String>,
    pub telegraph_url: Option<String>,
    pub telegraph_urls: Option<String>,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MangaRow {
    pub id: i64,
    pub source: String,
    pub source_id: String,
    pub title: String,
    pub authors: String,
    pub tags: String,
    pub cover_url: Option<String>,
    pub index_url: Option<String>,
    pub created_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MangaWithDetails {
    #[serde(flatten)]
    pub manga: MangaRow,
    pub chapters: Vec<ChapterRow>,
    pub tasks: Vec<TaskRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchRow {
    pub id: String,
    pub user_id: i64,
    pub chat_id: i64,
    pub message_id: Option<i64>,
    pub items: String,
    pub completed: bool,
    pub submit_state: String,
    pub submit_progress: String,
    pub created_at: f64,
    pub updated_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeRow {
    pub id: String,
    pub name: String,
    pub role: String,
    pub endpoint_url: Option<String>,
    pub token_hash: Option<String>,
    pub token_prefix: Option<String>,
    pub status: String,
    pub capabilities: String,
    pub concurrency_limit: i64,
    pub active_tasks: i64,
    pub last_heartbeat_at: f64,
    pub drain_requested: bool,
    pub enabled: bool,
    pub last_error: Option<String>,
    pub affinity_mode: String,
    pub priority: i64,
    #[serde(default)]
    pub compress_enabled: Option<bool>,
    #[serde(default)]
    pub compress_threads: Option<i64>,
    pub meta: String,
    pub created_at: f64,
    pub updated_at: f64,
    #[serde(default)]
    pub cancel_requested: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimedTaskBundle {
    pub task: TaskRow,
    pub chapters: Vec<ChapterRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskShardRow {
    pub id: String,
    pub task_id: String,
    pub manga_id: i64,
    pub chapter_id: i64,
    pub chapter_ordinal: i64,
    pub shard_index: i64,
    pub start_page: i64,
    pub end_page: i64,
    pub pages: String,
    pub result_urls: Option<String>,
    pub status: String,
    pub assigned_node_id: Option<String>,
    pub lease_token: Option<String>,
    pub lease_expires_at: Option<f64>,
    pub attempts: i64,
    pub next_at: f64,
    pub error_code: Option<String>,
    pub error: Option<String>,
    pub created_at: f64,
    pub updated_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimedShardBundle {
    pub shard: TaskShardRow,
    pub total_shards: i64,
    pub task: TaskRow,
    pub chapter: ChapterRow,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShardPlanChapter {
    pub chapter_id: i64,
    pub chapter_ordinal: i64,
    pub pages: Vec<ht_core::Page>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShardingConfig {
    pub enabled: bool,
    pub shard_pages: usize,
}

pub const SHARDING_CONFIG_DB_KEY: &str = "experimental_shard_config";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseRenewalResult {
    pub lease_expires_at: f64,
    pub cancel_requested: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverviewStats {
    pub manga_total: i64,
    pub chapter_total: i64,
    pub manga_by_source: BTreeMap<String, i64>,
    pub task_counts: BTreeMap<String, i64>,
    pub active_tasks: i64,
    pub queued_tasks: i64,
    pub running_tasks: i64,
    pub completed_today: i64,
    pub failed_tasks: i64,
    pub cancelled_tasks: i64,
    pub completed_tasks: i64,
    pub active_batches: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeActiveTask {
    pub id: String,
    pub status: String,
    pub progress: String,
    pub title: String,
    pub source: String,
    pub source_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompleteChapterInput {
    pub chapter_id: i64,
    pub pages: Option<Value>,
    pub image_urls: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TaskPatch {
    pub status: Option<String>,
    pub phase: Option<String>,
    pub attempts: Option<i64>,
    pub next_at: Option<f64>,
    pub cancel_requested: Option<bool>,
    pub error_code: Option<Option<String>>,
    pub error: Option<Option<String>>,
    pub progress: Option<String>,
    pub channel_message_id: Option<Option<i64>>,
    pub message_id: Option<Option<i64>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ChapterPatch {
    pub ordinal: Option<i64>,
    pub title: Option<String>,
    pub pages: Option<Option<String>>,
    pub image_urls: Option<Option<String>>,
    pub telegraph_url: Option<Option<String>>,
    pub telegraph_urls: Option<Option<String>>,
    pub status: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MangaPatch {
    pub title: Option<String>,
    pub authors: Option<String>,
    pub tags: Option<String>,
    pub cover_url: Option<Option<String>>,
    pub index_url: Option<Option<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NodeConfigPatch {
    pub name: Option<String>,
    pub capabilities: Option<Vec<String>>,
    pub drain_requested: Option<bool>,
    pub enabled: Option<bool>,
    pub affinity_mode: Option<String>,
    pub priority: Option<i64>,
    /// `None` = unchanged, `Some(None)` = follow global, `Some(Some(v))` = explicit override.
    pub compress_enabled: Option<Option<bool>>,
    /// `None` = unchanged, `Some(None)` = default, `Some(Some(n))` = 1..=16 threads.
    pub compress_threads: Option<Option<i64>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportStats {
    pub imported_manga: i64,
    pub skipped_manga: i64,
    pub imported_chapters: i64,
    pub imported_tasks: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchMangaResult {
    pub items: Vec<Value>,
    pub total: i64,
    pub page: i64,
    pub page_size: i64,
    pub total_pages: i64,
}
