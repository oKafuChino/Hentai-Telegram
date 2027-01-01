use crate::local::{LocalInventoryStats, LocalStorageInfo, LocalStore};
use crate::s3::S3Client;
use ht_core::security::unix_now;
use ht_core::{normalize_storage_target, JobError, Settings};
use ht_db::Db;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use tracing::{info, warn};

const MAX_SYNC_OBJECTS: usize = 50_000;
const MAX_SYNC_OBJECT_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_BACKUP_BYTES: usize = 64 * 1024 * 1024;
const MAX_SYNC_ERROR_SAMPLES: usize = 20;
const ALLOWED_SYNC_EXTS: &[&str] = &["jpg", "jpeg", "png", "webp", "gif"];

pub const STORAGE_CONFIG_DB_KEY: &str = "storage_config";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum StorageTarget {
    Local,
    Cloud,
}

impl StorageTarget {
    pub fn as_str(&self) -> &'static str {
        match self {
            StorageTarget::Local => "local",
            StorageTarget::Cloud => "cloud",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            StorageTarget::Local => "本地存储",
            StorageTarget::Cloud => "云端对象存储 (S3/R2)",
        }
    }

    pub fn parse_alias(raw: &str) -> Result<Self, String> {
        match normalize_storage_target(raw)?.as_str() {
            "cloud" => Ok(StorageTarget::Cloud),
            _ => Ok(StorageTarget::Local),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StorageConfig {
    pub local_enabled: bool,
    pub cloud_enabled: bool,
    pub primary: StorageTarget,
    pub backup_enabled: bool,
    #[serde(default)]
    pub backup_media: bool,
}

impl StorageConfig {
    pub fn from_settings(s: &Settings, s3_available: bool) -> Self {
        let cloud_enabled = s.storage_cloud_enabled && s3_available;
        let local_enabled = s.storage_local_enabled || !cloud_enabled;
        let requested_primary =
            StorageTarget::parse_alias(&s.storage_primary).unwrap_or(if cloud_enabled {
                StorageTarget::Cloud
            } else {
                StorageTarget::Local
            });
        let primary = match requested_primary {
            StorageTarget::Cloud if cloud_enabled => StorageTarget::Cloud,
            StorageTarget::Local if local_enabled => StorageTarget::Local,
            StorageTarget::Cloud => StorageTarget::Local,
            StorageTarget::Local => StorageTarget::Cloud,
        };
        Self {
            local_enabled,
            cloud_enabled,
            primary,
            backup_enabled: s.storage_backup_enabled,
            backup_media: s.storage_backup_media,
        }
    }

    pub fn load_from_db(db: &Db, defaults: &Settings, s3_available: bool) -> Self {
        let fallback = Self::from_settings(defaults, s3_available);
        let raw = match db.get_setting(STORAGE_CONFIG_DB_KEY) {
            Ok(s) if !s.trim().is_empty() => s,
            _ => return fallback,
        };
        let Ok(mut cfg) = serde_json::from_str::<StorageConfig>(&raw) else {
            return fallback;
        };
        if !s3_available {
            cfg.cloud_enabled = false;
            if cfg.primary == StorageTarget::Cloud {
                cfg.primary = StorageTarget::Local;
            }
        }
        if !cfg.local_enabled && !cfg.cloud_enabled {
            return fallback;
        }
        if cfg.primary == StorageTarget::Cloud && !cfg.cloud_enabled {
            cfg.primary = StorageTarget::Local;
        } else if cfg.primary == StorageTarget::Local && !cfg.local_enabled {
            cfg.primary = StorageTarget::Cloud;
        }
        cfg
    }

    pub fn save_to_db(&self, db: &Db) -> Result<(), JobError> {
        let json_str = serde_json::to_string(self).map_err(|e| {
            JobError::job("STORAGE_CONFIG", format!("序列化存储配置失败: {e}"), false)
        })?;
        db.set_setting(STORAGE_CONFIG_DB_KEY, &json_str)
    }

    pub fn validate(&self, s3_available: bool) -> Result<(), JobError> {
        if !self.local_enabled && !self.cloud_enabled {
            return Err(JobError::validation("本地存储和云端对象存储不能同时禁用"));
        }
        if self.cloud_enabled && !s3_available {
            return Err(JobError::validation(
                "未配置 S3/R2/B2 对象存储环境变量，无法启用云端存储",
            ));
        }
        match self.primary {
            StorageTarget::Local if !self.local_enabled => {
                Err(JobError::validation("本地存储未启用，无法设为主要使用对象"))
            }
            StorageTarget::Cloud if !self.cloud_enabled || !s3_available => Err(
                JobError::validation("云端对象存储未启用或未配置，无法设为主要使用对象"),
            ),
            _ => Ok(()),
        }
    }

    pub fn effective_primary(&self, s3_available: bool) -> StorageTarget {
        let cloud_ok = self.cloud_enabled && s3_available;
        match self.primary {
            StorageTarget::Cloud if cloud_ok => StorageTarget::Cloud,
            StorageTarget::Local if self.local_enabled => StorageTarget::Local,
            StorageTarget::Cloud => StorageTarget::Local,
            StorageTarget::Local if cloud_ok => StorageTarget::Cloud,
            StorageTarget::Local => StorageTarget::Local,
        }
    }

    pub fn effective_backup(&self, s3_available: bool) -> Option<StorageTarget> {
        if !self.backup_enabled {
            return None;
        }
        let cloud_ok = self.cloud_enabled && s3_available;
        let primary = self.effective_primary(s3_available);
        match primary {
            StorageTarget::Local if cloud_ok => Some(StorageTarget::Cloud),
            StorageTarget::Cloud if self.local_enabled => Some(StorageTarget::Local),
            _ => None,
        }
    }

    pub fn effective_order(&self, s3_available: bool) -> Vec<StorageTarget> {
        let primary = self.effective_primary(s3_available);
        let mut order = vec![primary];
        if let Some(backup) = self.effective_backup(s3_available) {
            order.push(backup);
        }
        order
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct StorageConfigPatch {
    pub local_enabled: Option<bool>,
    pub cloud_enabled: Option<bool>,
    pub primary: Option<String>,
    pub backup_enabled: Option<bool>,
    pub backup_media: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetSyncOutcome {
    pub target: StorageTarget,
    pub role: String,
    pub ok: bool,
    pub location: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupSyncResult {
    pub ok: bool,
    pub primary_ok: bool,
    pub backup_ok: Option<bool>,
    pub fallback_used: bool,
    pub primary: StorageTarget,
    pub backup: Option<StorageTarget>,
    pub key: String,
    pub manga_count: u64,
    pub exported_at: f64,
    pub results: Vec<TargetSyncOutcome>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreLibraryResult {
    pub source_target: StorageTarget,
    pub fallback_used: bool,
    pub key: String,
    pub manga_count: usize,
    pub imported_manga: i64,
    pub skipped_manga: i64,
    pub imported_chapters: i64,
    pub imported_tasks: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudStorageInfo {
    pub configured: bool,
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub key_prefix: String,
    pub public_url: String,
    pub backup_key: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SyncDirection {
    #[default]
    PrimaryToBackup,
    LocalToCloud,
    CloudToLocal,
    Bidirectional,
}

impl SyncDirection {
    pub fn as_str(&self) -> &'static str {
        match self {
            SyncDirection::PrimaryToBackup => "primary_to_backup",
            SyncDirection::LocalToCloud => "local_to_cloud",
            SyncDirection::CloudToLocal => "cloud_to_local",
            SyncDirection::Bidirectional => "bidirectional",
        }
    }

    pub fn parse_alias(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" | "primary_to_backup" | "p2b" | "primary" => {
                Ok(SyncDirection::PrimaryToBackup)
            }
            "local_to_cloud" | "l2c" | "push" | "upload" => Ok(SyncDirection::LocalToCloud),
            "cloud_to_local" | "c2l" | "pull" | "download" => Ok(SyncDirection::CloudToLocal),
            "bidirectional" | "both" | "bi" | "2way" | "all" => Ok(SyncDirection::Bidirectional),
            other => Err(format!(
                "不支持的同步方向: {other}（可选: primary_to_backup、local_to_cloud、cloud_to_local、bidirectional）"
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageScanReport {
    pub scanned_at: f64,
    pub local_file_count: usize,
    pub local_total_bytes: u64,
    pub local_manga_dirs: usize,
    pub cloud_scanned: bool,
    pub cloud_file_count: usize,
    pub cloud_total_bytes: u64,
    pub cloud_backup_exists: Option<bool>,
    pub cloud_backup_size_bytes: Option<u64>,
    pub cloud_error: Option<String>,
    pub in_sync_count: usize,
    pub local_only_count: usize,
    pub cloud_only_count: usize,
    pub local_only_bytes: u64,
    pub cloud_only_bytes: u64,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaSyncResult {
    pub direction: String,
    pub skipped_reason: Option<String>,
    pub scanned_local: usize,
    pub scanned_cloud: usize,
    pub copied_to_cloud: usize,
    pub copied_to_local: usize,
    pub bytes_transferred: u64,
    pub skipped_existing: usize,
    pub failed_count: usize,
    pub truncated: bool,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FullLibrarySyncResult {
    pub ok: bool,
    pub metadata: BackupSyncResult,
    pub media: Option<MediaSyncResult>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PullFromCloudResult {
    pub ok: bool,
    pub scanned_cloud: usize,
    pub downloaded_files: usize,
    pub skipped_existing: usize,
    pub overwritten_files: usize,
    pub bytes_transferred: u64,
    pub backup_pulled: bool,
    pub backup_size_bytes: Option<u64>,
    pub db_imported_manga: Option<i64>,
    pub db_skipped_manga: Option<i64>,
    pub failed_count: usize,
    pub truncated: bool,
    pub errors: Vec<String>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MultiStorageStatus {
    pub config: StorageConfig,
    pub effective_primary: StorageTarget,
    pub effective_backup: Option<StorageTarget>,
    pub mode: String,
    pub local_available: bool,
    pub cloud_available: bool,
    pub local: Option<LocalStorageInfo>,
    pub local_inventory: Option<LocalInventoryStats>,
    pub cloud: Option<CloudStorageInfo>,
}

#[derive(Debug, Clone)]
pub struct MediaUploadOutcome {
    pub public_url: Option<String>,
    pub used_target: Option<StorageTarget>,
    pub local_path: Option<PathBuf>,
    pub backup_saved: bool,
    pub fallback_used: bool,
}

#[derive(Clone)]
pub struct MultiStorage {
    local: Option<LocalStore>,
    s3: Option<S3Client>,
    config: Arc<RwLock<StorageConfig>>,
    update_lock: Arc<std::sync::Mutex<()>>,
}

impl MultiStorage {
    pub fn new(local: Option<LocalStore>, s3: Option<S3Client>, config: StorageConfig) -> Self {
        Self {
            local,
            s3,
            config: Arc::new(RwLock::new(config)),
            update_lock: Arc::new(std::sync::Mutex::new(())),
        }
    }

    pub fn cloud_only(s3: Option<S3Client>) -> Self {
        let s3_ok = s3.as_ref().map(|c| c.is_configured()).unwrap_or(false);
        Self::new(
            None,
            s3,
            StorageConfig {
                local_enabled: false,
                cloud_enabled: s3_ok,
                primary: StorageTarget::Cloud,
                backup_enabled: false,
                backup_media: false,
            },
        )
    }

    pub fn from_settings_and_db(s: &Settings, db: &Db, s3: Option<S3Client>) -> Self {
        let s3_ok = s3.as_ref().map(|c| c.is_configured()).unwrap_or(false);
        let local = Some(LocalStore::from_settings(s));
        let config = StorageConfig::load_from_db(db, s, s3_ok);
        Self::new(local, s3, config)
    }

    pub fn local(&self) -> Option<&LocalStore> {
        self.local.as_ref()
    }

    pub fn s3(&self) -> Option<&S3Client> {
        self.s3.as_ref()
    }

    pub fn is_cloud_available(&self) -> bool {
        self.s3.as_ref().map(|c| c.is_configured()).unwrap_or(false)
    }

    pub fn is_local_available(&self) -> bool {
        self.local.is_some()
    }

    pub fn is_any_enabled(&self) -> bool {
        let cfg = self.config();
        (cfg.local_enabled && self.is_local_available())
            || (cfg.cloud_enabled && self.is_cloud_available())
    }

    pub fn is_cloud_enabled(&self) -> bool {
        self.config().cloud_enabled && self.is_cloud_available()
    }

    pub fn is_local_enabled(&self) -> bool {
        self.config().local_enabled && self.is_local_available()
    }

    pub fn config(&self) -> StorageConfig {
        self.config
            .read()
            .map(|g| g.clone())
            .unwrap_or(StorageConfig {
                local_enabled: self.is_local_available(),
                cloud_enabled: self.is_cloud_available(),
                primary: if self.is_cloud_available() {
                    StorageTarget::Cloud
                } else {
                    StorageTarget::Local
                },
                backup_enabled: true,
                backup_media: false,
            })
    }

    pub fn snapshot_config(&self) -> (StorageConfig, StorageTarget, Option<StorageTarget>) {
        let cfg = self.config();
        let cloud_ok = self.is_cloud_available();
        let local_ok = self.is_local_available();
        let primary = if !local_ok && cloud_ok {
            StorageTarget::Cloud
        } else {
            cfg.effective_primary(cloud_ok)
        };
        let backup = if !cfg.backup_enabled {
            None
        } else {
            match primary {
                StorageTarget::Local if cfg.cloud_enabled && cloud_ok => {
                    Some(StorageTarget::Cloud)
                }
                StorageTarget::Cloud if cfg.local_enabled && local_ok => Some(StorageTarget::Local),
                _ => None,
            }
        };
        (cfg, primary, backup)
    }

    pub fn effective_primary(&self) -> StorageTarget {
        self.snapshot_config().1
    }

    pub fn effective_backup(&self) -> Option<StorageTarget> {
        self.snapshot_config().2
    }

    pub fn effective_order(&self) -> Vec<StorageTarget> {
        let (cfg, primary, backup) = self.snapshot_config();
        let local_ok = self.is_local_available();
        let cloud_ok = self.is_cloud_available();
        let usable = |target| match target {
            StorageTarget::Local => cfg.local_enabled && local_ok,
            StorageTarget::Cloud => cfg.cloud_enabled && cloud_ok,
        };
        let mut out = Vec::new();
        if usable(primary) {
            out.push(primary);
        }
        if let Some(b) = backup {
            if usable(b) {
                out.push(b);
            }
        }
        out
    }

    pub fn update_config(
        &self,
        patch: StorageConfigPatch,
        db: Option<&Db>,
    ) -> Result<StorageConfig, JobError> {
        let _update_guard = self.update_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut next = self.config();
        if let Some(v) = patch.local_enabled {
            if v && !self.is_local_available() {
                return Err(JobError::validation("当前运行模式未初始化本地存储"));
            }
            next.local_enabled = v;
        }
        if let Some(v) = patch.cloud_enabled {
            next.cloud_enabled = v;
        }
        if let Some(v) = patch.backup_enabled {
            next.backup_enabled = v;
        }
        if let Some(v) = patch.backup_media {
            next.backup_media = v;
        }
        if let Some(ref p) = patch.primary {
            next.primary = StorageTarget::parse_alias(p).map_err(JobError::validation)?;
        } else {
            // Auto-adjust primary if the old primary was explicitly disabled
            if next.primary == StorageTarget::Local && !next.local_enabled && next.cloud_enabled {
                next.primary = StorageTarget::Cloud;
            } else if next.primary == StorageTarget::Cloud
                && !next.cloud_enabled
                && next.local_enabled
            {
                next.primary = StorageTarget::Local;
            }
        }

        next.validate(self.is_cloud_available())?;
        if let Some(d) = db {
            next.save_to_db(d)?;
        }
        let mut guard = self.config.write().unwrap_or_else(|e| e.into_inner());
        *guard = next.clone();
        Ok(next)
    }

    pub fn status(&self) -> MultiStorageStatus {
        let (cfg, primary, backup) = self.snapshot_config();
        let mode = match (primary, backup) {
            (_, Some(_)) => "dual",
            (StorageTarget::Cloud, None) => "cloud",
            (StorageTarget::Local, None) => "local",
        }
        .to_string();
        let local_info = self.local.as_ref().map(|l| l.info());
        let local_inventory = self.local.as_ref().map(|l| l.inventory_stats());
        let cloud_info = self
            .s3
            .as_ref()
            .filter(|s| s.is_configured())
            .map(|s| CloudStorageInfo {
                configured: true,
                endpoint: s.endpoint_url().to_string(),
                bucket: s.bucket_name().to_string(),
                region: s.region_name().to_string(),
                key_prefix: s.key_prefix().to_string(),
                public_url: s.public_base_url(),
                backup_key: s.library_backup_key(),
            });
        MultiStorageStatus {
            config: cfg,
            effective_primary: primary,
            effective_backup: backup,
            mode,
            local_available: self.is_local_available(),
            cloud_available: self.is_cloud_available(),
            local: local_info,
            local_inventory,
            cloud: cloud_info,
        }
    }

    pub async fn scan_inventory(&self, include_cloud: bool) -> StorageScanReport {
        let local_opt = self.local.clone();
        let (local_file_count, local_total_bytes, local_manga_dirs, local_map, mut truncated) =
            tokio::task::spawn_blocking(move || {
                let Some(local) = local_opt else {
                    return (0usize, 0u64, 0usize, BTreeMap::new(), false);
                };
                let entries = local.list_library_objects(MAX_SYNC_OBJECTS);
                let trunc = entries.len() >= MAX_SYNC_OBJECTS;
                let mut total_bytes = 0u64;
                let mut manga_dirs = BTreeSet::new();
                let mut map = BTreeMap::new();
                for e in entries {
                    total_bytes += e.size;
                    if let Some((top, _)) = e.rel_key.split_once('/') {
                        manga_dirs.insert(top.to_string());
                    }
                    map.insert(e.rel_key, e.size);
                }
                (map.len(), total_bytes, manga_dirs.len(), map, trunc)
            })
            .await
            .unwrap_or_else(|_| (0, 0, 0, BTreeMap::new(), false));

        let mut report = StorageScanReport {
            scanned_at: unix_now(),
            local_file_count,
            local_total_bytes,
            local_manga_dirs,
            cloud_scanned: false,
            cloud_file_count: 0,
            cloud_total_bytes: 0,
            cloud_backup_exists: None,
            cloud_backup_size_bytes: None,
            cloud_error: None,
            in_sync_count: 0,
            local_only_count: local_map.len(),
            cloud_only_count: 0,
            local_only_bytes: local_total_bytes,
            cloud_only_bytes: 0,
            truncated,
        };

        if !include_cloud {
            return report;
        }
        let Some(s3) = self.s3.as_ref().filter(|s| s.is_configured()) else {
            report.cloud_error = Some("未配置 S3/R2 对象存储".to_string());
            return report;
        };

        let bak_key = s3.library_backup_key();
        match s3.head_object_size(&bak_key).await {
            Ok(Some(sz)) => {
                report.cloud_backup_exists = Some(true);
                report.cloud_backup_size_bytes = Some(sz);
            }
            Ok(None) => {
                report.cloud_backup_exists = Some(false);
                report.cloud_backup_size_bytes = None;
            }
            Err(e) => {
                report.cloud_error = Some(e.to_string());
            }
        }

        let prefix = s3.key_prefix();
        match s3.list_objects(prefix, MAX_SYNC_OBJECTS).await {
            Ok((entries, cloud_truncated)) => {
                if cloud_truncated {
                    truncated = true;
                }
                let mut cloud_map: BTreeMap<String, u64> = BTreeMap::new();
                for entry in entries {
                    if let Some(rel) = normalize_cloud_media_key(&entry.key, prefix, &bak_key) {
                        cloud_map.insert(rel, entry.size);
                    }
                }
                report.cloud_scanned = true;
                report.cloud_file_count = cloud_map.len();
                report.cloud_total_bytes = cloud_map.values().sum();
                report.truncated = truncated;

                let mut in_sync = 0usize;
                let mut local_only = 0usize;
                let mut local_only_bytes = 0u64;
                for (k, sz) in &local_map {
                    if cloud_map.contains_key(k) {
                        in_sync += 1;
                    } else {
                        local_only += 1;
                        local_only_bytes += *sz;
                    }
                }
                let mut cloud_only = 0usize;
                let mut cloud_only_bytes = 0u64;
                for (k, sz) in &cloud_map {
                    if !local_map.contains_key(k) {
                        cloud_only += 1;
                        cloud_only_bytes += *sz;
                    }
                }
                report.in_sync_count = in_sync;
                report.local_only_count = local_only;
                report.local_only_bytes = local_only_bytes;
                report.cloud_only_count = cloud_only;
                report.cloud_only_bytes = cloud_only_bytes;
            }
            Err(e) => {
                report.cloud_error = Some(e.to_string());
            }
        }
        report
    }

    pub async fn sync_media<F>(&self, direction: SyncDirection, on_progress: F) -> MediaSyncResult
    where
        F: Fn(&str),
    {
        let resolved_dir = match direction {
            SyncDirection::PrimaryToBackup => match self.effective_primary() {
                StorageTarget::Local => SyncDirection::LocalToCloud,
                StorageTarget::Cloud => SyncDirection::CloudToLocal,
            },
            other => other,
        };
        let mut res = MediaSyncResult {
            direction: resolved_dir.as_str().to_string(),
            skipped_reason: None,
            scanned_local: 0,
            scanned_cloud: 0,
            copied_to_cloud: 0,
            copied_to_local: 0,
            bytes_transferred: 0,
            skipped_existing: 0,
            failed_count: 0,
            truncated: false,
            errors: Vec::new(),
        };

        let (Some(local), Some(s3)) = (
            self.local.as_ref(),
            self.s3.as_ref().filter(|s| s.is_configured()),
        ) else {
            res.skipped_reason =
                Some("需同时配置本地存储与云端对象存储后才可同步图片文件".to_string());
            return res;
        };
        if !self.is_local_enabled() || !self.is_cloud_enabled() {
            res.skipped_reason =
                Some("本地存储或云端对象存储当前处于禁用状态，已跳过图片同步".to_string());
            return res;
        }

        on_progress("正在扫描本地与云端图片清单...");
        let local_clone = local.clone();
        let local_entries =
            tokio::task::spawn_blocking(move || local_clone.list_library_objects(MAX_SYNC_OBJECTS))
                .await
                .unwrap_or_default();
        if local_entries.len() >= MAX_SYNC_OBJECTS {
            res.truncated = true;
        }
        let local_map: BTreeMap<String, u64> = local_entries
            .into_iter()
            .map(|e| (e.rel_key, e.size))
            .collect();
        res.scanned_local = local_map.len();

        let prefix = s3.key_prefix().to_string();
        let bak_key = s3.library_backup_key();
        let (cloud_entries, cloud_truncated) = match s3.list_objects(&prefix, MAX_SYNC_OBJECTS).await
        {
            Ok(res_pair) => res_pair,
            Err(e) => {
                res.failed_count += 1;
                push_error_sample(&mut res.errors, format!("扫描云端对象列表失败: {e}"));
                return res;
            }
        };
        if cloud_truncated {
            res.truncated = true;
        }
        let mut cloud_map: BTreeMap<String, (String, u64)> = BTreeMap::new();
        for entry in cloud_entries {
            if let Some(rel) = normalize_cloud_media_key(&entry.key, &prefix, &bak_key) {
                cloud_map.insert(rel, (entry.key, entry.size));
            }
        }
        res.scanned_cloud = cloud_map.len();

        let push_to_cloud = matches!(
            resolved_dir,
            SyncDirection::LocalToCloud | SyncDirection::Bidirectional
        );
        let pull_to_local = matches!(
            resolved_dir,
            SyncDirection::CloudToLocal | SyncDirection::Bidirectional
        );

        let to_upload: Vec<(String, u64)> = if push_to_cloud {
            local_map
                .iter()
                .filter(|(k, sz)| cloud_map.get(*k).map(|(_, cs)| cs) != Some(*sz))
                .map(|(k, s)| (k.clone(), *s))
                .collect()
        } else {
            vec![]
        };
        let to_download: Vec<(String, String, u64)> = if pull_to_local {
            cloud_map
                .iter()
                .filter(|(k, (_, cs))| local_map.get(*k) != Some(cs))
                .map(|(k, (full_key, s))| (k.clone(), full_key.clone(), *s))
                .collect()
        } else {
            vec![]
        };

        let union_keys: BTreeSet<&String> = local_map.keys().chain(cloud_map.keys()).collect();
        res.skipped_existing = union_keys
            .iter()
            .filter(|k| {
                matches!(
                    (local_map.get(**k), cloud_map.get(**k)),
                    (Some(ls), Some((_, cs))) if ls == cs
                )
            })
            .count();

        let total_ops = to_upload.len() + to_download.len();
        if total_ops == 0 {
            on_progress("图片库已一致，无需传输文件");
            return res;
        }

        let mut done_ops = 0usize;
        for (rel_key, size) in to_upload {
            done_ops += 1;
            on_progress(&format!(
                "正在上传缺失图片至云端 ({done_ops}/{total_ops}): {rel_key}"
            ));
            let local_clone = local.clone();
            let rel_key_check = rel_key.clone();
            let Some(local_path) = tokio::task::spawn_blocking(move || {
                local_clone.resolve_safe_media_path(&rel_key_check)
            })
            .await
            .ok()
            .flatten() else {
                res.failed_count += 1;
                push_error_sample(&mut res.errors, format!("跳过非法本地路径: {rel_key}"));
                continue;
            };
            let cloud_key = format!("{prefix}{rel_key}");
            match s3.upload_file(&local_path, Some(&cloud_key)).await {
                Ok(_) => {
                    res.copied_to_cloud += 1;
                    res.bytes_transferred += size;
                }
                Err(e) => {
                    res.failed_count += 1;
                    push_error_sample(&mut res.errors, format!("上传 {rel_key} 失败: {e}"));
                }
            }
        }

        for (rel_key, cloud_key, _) in to_download {
            done_ops += 1;
            on_progress(&format!(
                "正在拉取缺失图片至本地 ({done_ops}/{total_ops}): {rel_key}"
            ));
            match s3.download_bytes(&cloud_key, MAX_SYNC_OBJECT_BYTES).await {
                Ok(Some(bytes)) => match local.save_bytes(&rel_key, &bytes).await {
                    Ok(_) => {
                        res.copied_to_local += 1;
                        res.bytes_transferred += bytes.len() as u64;
                    }
                    Err(e) => {
                        res.failed_count += 1;
                        push_error_sample(&mut res.errors, format!("写入本地 {rel_key} 失败: {e}"));
                    }
                },
                Ok(None) => {
                    res.failed_count += 1;
                    push_error_sample(&mut res.errors, format!("云端对象不存在: {cloud_key}"));
                }
                Err(e) => {
                    res.failed_count += 1;
                    push_error_sample(&mut res.errors, format!("下载 {cloud_key} 失败: {e}"));
                }
            }
        }

        res
    }

    pub async fn pull_all_from_cloud<F>(
        &self,
        overwrite: bool,
        include_backup: bool,
        on_progress: F,
    ) -> Result<(PullFromCloudResult, Option<Value>), JobError>
    where
        F: Fn(&str),
    {
        let local = self
            .local
            .as_ref()
            .ok_or_else(|| JobError::validation("本地存储不可用，无法拉取文件到本地"))?;
        let s3 = self
            .s3
            .as_ref()
            .filter(|s| s.is_configured())
            .ok_or_else(|| JobError::validation("未配置 S3/R2/B2 云端对象存储，无法拉取"))?;

        let t0 = std::time::Instant::now();
        let mut res = PullFromCloudResult {
            ok: true,
            scanned_cloud: 0,
            downloaded_files: 0,
            skipped_existing: 0,
            overwritten_files: 0,
            bytes_transferred: 0,
            backup_pulled: false,
            backup_size_bytes: None,
            db_imported_manga: None,
            db_skipped_manga: None,
            failed_count: 0,
            truncated: false,
            errors: Vec::new(),
            elapsed_ms: 0,
        };

        let bak_key = s3.library_backup_key();
        let mut backup_payload: Option<Value> = None;
        if include_backup {
            on_progress("正在检查并拉取云端漫画库元数据备份 (library.json)...");
            match s3.download_bytes(&bak_key, MAX_BACKUP_BYTES).await {
                Ok(Some(bytes)) => match serde_json::from_slice::<Value>(&bytes) {
                    Ok(parsed) if parsed.is_object() => {
                        match local.upload_json_bytes(&bytes).await {
                            Ok(_) => {
                                let sz = bytes.len() as u64;
                                res.backup_pulled = true;
                                res.backup_size_bytes = Some(sz);
                                res.bytes_transferred += sz;
                            }
                            Err(e) => {
                                res.failed_count += 1;
                                push_error_sample(
                                    &mut res.errors,
                                    format!("保存云端元数据备份到本地失败: {e}"),
                                );
                            }
                        }
                        backup_payload = Some(parsed);
                    }
                    Ok(_) => {
                        res.failed_count += 1;
                        push_error_sample(
                            &mut res.errors,
                            "云端元数据备份根节点必须是 JSON 对象".to_string(),
                        );
                    }
                    Err(_) => {
                        res.failed_count += 1;
                        push_error_sample(
                            &mut res.errors,
                            "云端元数据备份 JSON 格式无效（已保留原有本地备份）".to_string(),
                        );
                    }
                },
                Ok(None) => {
                    // No cloud backup file present; still proceed to pull media files.
                }
                Err(e) => {
                    res.failed_count += 1;
                    push_error_sample(&mut res.errors, format!("拉取云端元数据备份失败: {e}"));
                }
            }
        }

        on_progress("正在扫描云端对象存储中的全部漫画文件...");
        let prefix = s3.key_prefix().to_string();
        let (cloud_entries, cloud_truncated) = s3.list_objects(&prefix, MAX_SYNC_OBJECTS).await?;
        res.truncated = cloud_truncated;

        let mut cloud_map: BTreeMap<String, (String, u64)> = BTreeMap::new();
        for entry in cloud_entries {
            if let Some(rel) = normalize_cloud_media_key(&entry.key, &prefix, &bak_key) {
                cloud_map.insert(rel, (entry.key, entry.size));
            }
        }
        res.scanned_cloud = cloud_map.len();

        if cloud_map.is_empty() {
            on_progress("云端对象存储中未发现可拉取的漫画图片文件");
            res.ok = res.failed_count == 0;
            res.elapsed_ms = t0.elapsed().as_millis() as u64;
            return Ok((res, backup_payload));
        }

        let local_clone = local.clone();
        let local_entries =
            tokio::task::spawn_blocking(move || local_clone.list_library_objects(MAX_SYNC_OBJECTS))
                .await
                .unwrap_or_default();
        if local_entries.len() >= MAX_SYNC_OBJECTS {
            res.truncated = true;
        }
        let local_map: BTreeMap<String, u64> = local_entries
            .into_iter()
            .map(|e| (e.rel_key, e.size))
            .collect();

        let mut to_download: Vec<(String, String, u64, bool)> = Vec::new();
        for (rel_key, (cloud_key, cloud_size)) in cloud_map {
            let local_size = local_map.get(&rel_key).copied();
            let exists_locally = local_size.is_some();
            if !overwrite && local_size.is_some() && local_size == Some(cloud_size) {
                res.skipped_existing += 1;
                continue;
            }
            to_download.push((rel_key, cloud_key, cloud_size, exists_locally));
        }

        let total = to_download.len();
        if total == 0 {
            on_progress("本地已包含云端全部漫画文件，无需重复下载");
            res.ok = res.failed_count == 0;
            res.elapsed_ms = t0.elapsed().as_millis() as u64;
            return Ok((res, backup_payload));
        }

        for (idx, (rel_key, cloud_key, _cloud_size, exists_locally)) in
            to_download.into_iter().enumerate()
        {
            on_progress(&format!(
                "正在从云端拉取漫画文件 ({}/{}): {rel_key}",
                idx + 1,
                total
            ));
            match s3.download_bytes(&cloud_key, MAX_SYNC_OBJECT_BYTES).await {
                Ok(Some(bytes)) => match local.save_bytes(&rel_key, &bytes).await {
                    Ok(_) => {
                        res.downloaded_files += 1;
                        if exists_locally {
                            res.overwritten_files += 1;
                        }
                        res.bytes_transferred += bytes.len() as u64;
                    }
                    Err(e) => {
                        res.failed_count += 1;
                        push_error_sample(&mut res.errors, format!("写入本地 {rel_key} 失败: {e}"));
                    }
                },
                Ok(None) => {
                    res.failed_count += 1;
                    push_error_sample(&mut res.errors, format!("云端对象不存在: {cloud_key}"));
                }
                Err(e) => {
                    res.failed_count += 1;
                    push_error_sample(&mut res.errors, format!("下载 {cloud_key} 失败: {e}"));
                }
            }
        }

        res.ok = res.failed_count == 0;
        res.elapsed_ms = t0.elapsed().as_millis() as u64;
        Ok((res, backup_payload))
    }

    pub async fn backup_payload(&self, payload: &Value) -> BackupSyncResult {
        let encoded = match serde_json::to_vec(payload) {
            Ok(bytes) => bytes,
            Err(e) => {
                warn!(error = %e, "library_backup_serialize_failed");
                return BackupSyncResult {
                    ok: false,
                    primary_ok: false,
                    backup_ok: None,
                    fallback_used: false,
                    primary: self.effective_primary(),
                    backup: self.effective_backup(),
                    key: String::new(),
                    manga_count: payload
                        .get("manga_count")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0),
                    exported_at: payload
                        .get("exported_at")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0),
                    results: Vec::new(),
                };
            }
        };
        let manga_count = payload
            .get("manga_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let exported_at = payload
            .get("exported_at")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        self.backup_encoded_payload(encoded, manga_count, exported_at)
            .await
    }

    pub async fn backup_encoded_payload(
        &self,
        encoded: Vec<u8>,
        manga_count: u64,
        exported_at: f64,
    ) -> BackupSyncResult {
        let (cfg, primary, backup) = self.snapshot_config();
        let local_ok = self.is_local_available();
        let cloud_ok = self.is_cloud_available();
        let mut order = Vec::new();
        if match primary {
            StorageTarget::Local => cfg.local_enabled && local_ok,
            StorageTarget::Cloud => cfg.cloud_enabled && cloud_ok,
        } {
            order.push(primary);
        }
        if let Some(b) = backup {
            if match b {
                StorageTarget::Local => cfg.local_enabled && local_ok,
                StorageTarget::Cloud => cfg.cloud_enabled && cloud_ok,
            } {
                order.push(b);
            }
        }
        if encoded.len() > MAX_BACKUP_BYTES {
            warn!(size = encoded.len(), limit = MAX_BACKUP_BYTES, "library_backup_exceeds_limit");
            return BackupSyncResult {
                ok: false,
                primary_ok: false,
                backup_ok: None,
                fallback_used: false,
                primary,
                backup,
                key: String::new(),
                manga_count,
                exported_at,
                results: vec![TargetSyncOutcome {
                    target: primary,
                    role: "primary".to_string(),
                    ok: false,
                    location: None,
                    error: Some("漫画库备份体积超出上限 (64 MiB)".to_string()),
                }],
            };
        }

        let mut results = Vec::with_capacity(order.len());
        let mut primary_ok = false;
        let mut backup_ok: Option<bool> = None;
        let mut primary_key = String::new();
        let mut encoded_opt = Some(encoded);

        for (idx, target) in order.iter().copied().enumerate() {
            let role = if idx == 0 { "primary" } else { "backup" };
            let outcome = match target {
                StorageTarget::Local => match &self.local {
                    Some(local) => match local.upload_json_bytes(encoded_opt.as_deref().unwrap_or(&[])).await {
                        Ok(path) => {
                            if idx == 0 {
                                primary_key = local.library_backup_key();
                            }
                            TargetSyncOutcome {
                                target,
                                role: role.to_string(),
                                ok: true,
                                location: Some(path),
                                error: None,
                            }
                        }
                        Err(e) => {
                            warn!(error = %e, role = role, "local_library_backup_failed");
                            TargetSyncOutcome {
                                target,
                                role: role.to_string(),
                                ok: false,
                                location: None,
                                error: Some(e.to_string()),
                            }
                        }
                    },
                    None => TargetSyncOutcome {
                        target,
                        role: role.to_string(),
                        ok: false,
                        location: None,
                        error: Some("本地存储不可用".to_string()),
                    },
                },
                StorageTarget::Cloud => match &self.s3 {
                    Some(s3) if s3.is_configured() => {
                        let key = s3.library_backup_key();
                        let body = if idx + 1 < order.len() {
                            encoded_opt.as_ref().cloned().unwrap_or_default()
                        } else {
                            encoded_opt.take().unwrap_or_default()
                        };
                        match s3
                            .upload_bytes(
                                &key,
                                body,
                                "application/json; charset=utf-8",
                                "no-store",
                            )
                            .await
                        {
                            Ok(_) => {
                                if idx == 0 {
                                    primary_key = key.clone();
                                }
                                TargetSyncOutcome {
                                    target,
                                    role: role.to_string(),
                                    ok: true,
                                    location: Some(key),
                                    error: None,
                                }
                            }
                            Err(e) => {
                                warn!(error = %e, role = role, "cloud_library_backup_failed");
                                TargetSyncOutcome {
                                    target,
                                    role: role.to_string(),
                                    ok: false,
                                    location: None,
                                    error: Some(e.to_string()),
                                }
                            }
                        }
                    }
                    _ => TargetSyncOutcome {
                        target,
                        role: role.to_string(),
                        ok: false,
                        location: None,
                        error: Some("云端对象存储未配置".to_string()),
                    },
                },
            };

            if idx == 0 {
                primary_ok = outcome.ok;
            } else {
                backup_ok = Some(outcome.ok);
            }
            if primary_key.is_empty() {
                if let Some(ref loc) = outcome.location {
                    primary_key = loc.clone();
                }
            }
            results.push(outcome);
        }

        let any_ok = results.iter().any(|r| r.ok);
        let fallback_used = !primary_ok && backup_ok == Some(true);
        BackupSyncResult {
            ok: any_ok,
            primary_ok,
            backup_ok,
            fallback_used,
            primary,
            backup,
            key: primary_key,
            manga_count,
            exported_at,
            results,
        }
    }

    pub async fn download_library_backup(
        &self,
        preferred: Option<StorageTarget>,
    ) -> Result<(StorageTarget, String, Value, bool), JobError> {
        let candidates = match preferred {
            Some(t) => vec![t],
            None => self.effective_order(),
        };
        if candidates.is_empty() {
            return Err(JobError::validation("未启用任何可用存储库，无法恢复备份"));
        }

        let mut last_err: Option<JobError> = None;
        for (idx, target) in candidates.iter().copied().enumerate() {
            let res = match target {
                StorageTarget::Local => match &self.local {
                    Some(l) => l
                        .download_json()
                        .await
                        .map(|opt| opt.map(|v| (l.library_backup_key(), v))),
                    None => Err(JobError::validation("本地存储不可用")),
                },
                StorageTarget::Cloud => match &self.s3 {
                    Some(s3) if s3.is_configured() => {
                        let key = s3.library_backup_key();
                        s3.download_json(&key)
                            .await
                            .map(|opt| opt.map(|v| (key, v)))
                    }
                    _ => Err(JobError::validation("未配置 S3/R2 对象存储")),
                },
            };

            match res {
                Ok(Some((key, payload))) => {
                    let fallback_used = preferred.is_none() && idx > 0;
                    if fallback_used {
                        info!(source = %target.as_str(), "library_restore_used_backup_target");
                    }
                    return Ok((target, key, payload, fallback_used));
                }
                Ok(None) => {
                    last_err = Some(JobError::validation(format!(
                        "{}中未找到漫画库备份",
                        target.display_name()
                    )));
                }
                Err(e) => {
                    warn!(target = %target.as_str(), error = %e, "library_restore_target_failed");
                    last_err = Some(e);
                }
            }
        }

        Err(last_err.unwrap_or_else(|| JobError::validation("未找到可用的漫画库备份")))
    }

    pub async fn upload_image(
        &self,
        local_src: &Path,
        storage_id: Option<&str>,
        chapter_ordinal: Option<i64>,
        page_token: Option<&str>,
        version: Option<&str>,
        s3_key: Option<&str>,
    ) -> Result<MediaUploadOutcome, JobError> {
        let (cfg, primary, backup) = self.snapshot_config();
        let backup_media = cfg.backup_media && backup.is_some();

        let ext = local_src
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{e}"))
            .unwrap_or_else(|| ".jpg".to_string());
        let local_key = match (&self.local, storage_id, chapter_ordinal, page_token) {
            (Some(local), Some(sid), Some(ord), Some(tok)) => {
                match local.build_key(sid, ord, tok, &ext, version.unwrap_or("")) {
                    Ok(k) => Some(k),
                    Err(e) if primary == StorageTarget::Local => return Err(e),
                    Err(e) => {
                        warn!(error = %e, "local_build_key_failed");
                        None
                    }
                }
            }
            _ => None,
        };

        let mut outcome = MediaUploadOutcome {
            public_url: None,
            used_target: None,
            local_path: None,
            backup_saved: false,
            fallback_used: false,
        };

        match primary {
            StorageTarget::Cloud => {
                if let Some(s3) = self.s3.as_ref().filter(|s| s.is_configured()) {
                    match s3.upload_file(local_src, s3_key).await {
                        Ok(url) => {
                            outcome.public_url = Some(url);
                            outcome.used_target = Some(StorageTarget::Cloud);
                            if backup_media && backup == Some(StorageTarget::Local) {
                                if let (Some(local), Some(ref lk)) = (&self.local, &local_key) {
                                    match local.save_file(local_src, lk).await {
                                        Ok((saved, _)) => {
                                            outcome.local_path = Some(saved);
                                            outcome.backup_saved = true;
                                        }
                                        Err(e) => {
                                            warn!(error = %e, key = %lk, "local_media_backup_failed");
                                        }
                                    }
                                }
                            }
                            return Ok(outcome);
                        }
                        Err(e) => {
                            if let (Some(local), Some(ref lk)) = (
                                self.local.as_ref().filter(|_| cfg.local_enabled),
                                &local_key,
                            ) {
                                warn!(error = %e, "cloud_primary_upload_failed_falling_back_to_local");
                                match local.save_file(local_src, lk).await {
                                    Ok((saved, pub_url)) => {
                                        outcome.local_path = Some(saved);
                                        outcome.public_url = pub_url;
                                        outcome.used_target = Some(StorageTarget::Local);
                                        outcome.fallback_used = true;
                                        return Ok(outcome);
                                    }
                                    Err(le) => {
                                        warn!(error = %le, "local_fallback_save_failed");
                                    }
                                }
                            }
                            return Err(e);
                        }
                    }
                } else {
                    return Err(JobError::job(
                        "STORAGE_UNAVAILABLE",
                        "云端对象存储未配置或不可用",
                        false,
                    ));
                }
            }
            StorageTarget::Local => {
                let mut local_err: Option<JobError> = None;
                if let (Some(local), Some(ref lk)) = (&self.local, &local_key) {
                    match local.save_file(local_src, lk).await {
                        Ok((saved, pub_url)) => {
                            outcome.local_path = Some(saved);
                            outcome.public_url = pub_url;
                            outcome.used_target = Some(StorageTarget::Local);
                        }
                        Err(e) => {
                            warn!(error = %e, key = %lk, "local_primary_save_failed");
                            local_err = Some(e);
                        }
                    }
                }

                let need_cloud_for_url =
                    outcome.public_url.is_none() && cfg.cloud_enabled && self.is_cloud_available();
                let should_upload_cloud =
                    (backup_media && backup == Some(StorageTarget::Cloud)) || need_cloud_for_url;

                if should_upload_cloud {
                    if let Some(s3) = self.s3.as_ref().filter(|s| s.is_configured()) {
                        match s3.upload_file(local_src, s3_key).await {
                            Ok(url) => {
                                if outcome.public_url.is_none() {
                                    outcome.public_url = Some(url);
                                    if outcome.used_target.is_none() {
                                        outcome.used_target = Some(StorageTarget::Cloud);
                                        outcome.fallback_used = true;
                                    } else {
                                        outcome.backup_saved = true;
                                    }
                                } else {
                                    outcome.backup_saved = true;
                                }
                            }
                            Err(e) => {
                                if outcome.used_target.is_none() {
                                    return Err(e);
                                }
                                warn!(error = %e, "cloud_media_backup_failed");
                            }
                        }
                    }
                }

                if outcome.used_target.is_none() {
                    if let Some(e) = local_err {
                        return Err(e);
                    }
                    return Err(JobError::job(
                        "STORAGE_UNAVAILABLE",
                        "没有可用的存储目标可保存图片",
                        false,
                    ));
                }
            }
        }

        Ok(outcome)
    }
}

fn normalize_cloud_media_key(full_key: &str, prefix: &str, backup_key: &str) -> Option<String> {
    if full_key == backup_key || full_key.contains("/_backup/") || full_key.starts_with("_backup/")
    {
        return None;
    }
    let rel = if !prefix.is_empty() {
        full_key.strip_prefix(prefix)?
    } else {
        full_key
    };
    let rel = rel.trim_start_matches('/');
    if rel.is_empty() || rel.contains('\\') || rel.contains('\0') {
        return None;
    }
    if rel
        .split('/')
        .any(|seg| crate::local::validate_storage_id(seg).is_err())
    {
        return None;
    }
    let ext = Path::new(rel)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())?;
    if !ALLOWED_SYNC_EXTS.contains(&ext.as_str()) {
        return None;
    }
    Some(rel.to_string())
}

fn push_error_sample(errors: &mut Vec<String>, msg: String) {
    if errors.len() < MAX_SYNC_ERROR_SAMPLES {
        errors.push(msg.chars().take(240).collect());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ht_db::Db;
    use serde_json::json;
    use uuid::Uuid;

    #[test]
    fn config_roundtrip_and_validation() {
        let db = Db::open_in_memory().unwrap();
        let dir = std::env::temp_dir().join(format!("ht-multi-cfg-{}", Uuid::new_v4().simple()));
        let storage = MultiStorage::new(
            Some(LocalStore::new(&dir, "")),
            None,
            StorageConfig {
                local_enabled: true,
                cloud_enabled: false,
                primary: StorageTarget::Local,
                backup_enabled: true,
                backup_media: false,
            },
        );
        assert!(storage
            .update_config(
                StorageConfigPatch {
                    cloud_enabled: Some(true),
                    ..Default::default()
                },
                Some(&db)
            )
            .is_err());
        assert!(storage
            .update_config(
                StorageConfigPatch {
                    local_enabled: Some(false),
                    ..Default::default()
                },
                Some(&db)
            )
            .is_err());

        let updated = storage
            .update_config(
                StorageConfigPatch {
                    backup_media: Some(true),
                    ..Default::default()
                },
                Some(&db),
            )
            .unwrap();
        assert!(updated.backup_media);
        let loaded = db.get_setting(STORAGE_CONFIG_DB_KEY).unwrap();
        assert!(loaded.contains("\"backup_media\":true"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn backup_and_restore_local_primary() {
        let dir = std::env::temp_dir().join(format!("ht-multi-br-{}", Uuid::new_v4().simple()));
        let storage = MultiStorage::new(
            Some(LocalStore::new(&dir, "")),
            None,
            StorageConfig {
                local_enabled: true,
                cloud_enabled: false,
                primary: StorageTarget::Local,
                backup_enabled: true,
                backup_media: false,
            },
        );
        let payload = json!({
            "version": 1,
            "exported_at": 1000.0,
            "manga_count": 1,
            "mangas": [{ "source": "jmcomic", "source_id": "42", "title": "Dual" }]
        });
        let res = storage.backup_payload(&payload).await;
        assert!(res.ok);
        assert!(res.primary_ok);
        assert_eq!(res.primary, StorageTarget::Local);
        assert_eq!(res.backup, None);

        let (src, key, restored, fallback) = storage.download_library_backup(None).await.unwrap();
        assert_eq!(src, StorageTarget::Local);
        assert_eq!(key, "_backup/library.json");
        assert!(!fallback);
        assert_eq!(restored["manga_count"], 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_direction_and_cloud_key_normalization() {
        assert_eq!(
            SyncDirection::parse_alias("push").unwrap(),
            SyncDirection::LocalToCloud
        );
        assert_eq!(
            SyncDirection::parse_alias("both").unwrap(),
            SyncDirection::Bidirectional
        );
        assert!(SyncDirection::parse_alias("invalid").is_err());

        assert_eq!(
            normalize_cloud_media_key(
                "manga/jm_1/0001/0001.jpg",
                "manga/",
                "manga/_backup/library.json"
            ),
            Some("jm_1/0001/0001.jpg".to_string())
        );
        assert_eq!(
            normalize_cloud_media_key(
                "manga/_backup/library.json",
                "manga/",
                "manga/_backup/library.json"
            ),
            None
        );
        assert_eq!(
            normalize_cloud_media_key(
                "manga/../secret.jpg",
                "manga/",
                "manga/_backup/library.json"
            ),
            None
        );
        assert_eq!(
            normalize_cloud_media_key(
                "manga/jm_1/note.txt",
                "manga/",
                "manga/_backup/library.json"
            ),
            None
        );
    }
}
