use crate::local::{LocalStorageInfo, LocalStore};
use crate::s3::S3Client;
use ht_core::{normalize_storage_target, JobError, Settings};
use ht_db::Db;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use tracing::{info, warn};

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
    pub bucket: String,
    pub region: String,
    pub public_url: String,
    pub backup_key: String,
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
}

impl MultiStorage {
    pub fn new(local: Option<LocalStore>, s3: Option<S3Client>, config: StorageConfig) -> Self {
        Self {
            local,
            s3,
            config: Arc::new(RwLock::new(config)),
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

    pub fn effective_primary(&self) -> StorageTarget {
        let cfg = self.config();
        let cloud_ok = self.is_cloud_available();
        if !self.is_local_available() && cloud_ok {
            return StorageTarget::Cloud;
        }
        cfg.effective_primary(cloud_ok)
    }

    pub fn effective_backup(&self) -> Option<StorageTarget> {
        let cfg = self.config();
        if !cfg.backup_enabled {
            return None;
        }
        let primary = self.effective_primary();
        match primary {
            StorageTarget::Local if cfg.cloud_enabled && self.is_cloud_available() => {
                Some(StorageTarget::Cloud)
            }
            StorageTarget::Cloud if cfg.local_enabled && self.is_local_available() => {
                Some(StorageTarget::Local)
            }
            _ => None,
        }
    }

    pub fn effective_order(&self) -> Vec<StorageTarget> {
        let mut out = Vec::new();
        let primary = self.effective_primary();
        if self.target_usable(primary) {
            out.push(primary);
        }
        if let Some(backup) = self.effective_backup() {
            if self.target_usable(backup) {
                out.push(backup);
            }
        }
        out
    }

    fn target_usable(&self, target: StorageTarget) -> bool {
        match target {
            StorageTarget::Local => self.is_local_available(),
            StorageTarget::Cloud => self.is_cloud_available(),
        }
    }

    pub fn update_config(
        &self,
        patch: StorageConfigPatch,
        db: Option<&Db>,
    ) -> Result<StorageConfig, JobError> {
        let mut guard = self.config.write().unwrap_or_else(|e| e.into_inner());
        let mut next = guard.clone();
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
        *guard = next.clone();
        Ok(next)
    }

    pub fn status(&self) -> MultiStorageStatus {
        let cfg = self.config();
        let primary = self.effective_primary();
        let backup = self.effective_backup();
        let mode = match (primary, backup) {
            (_, Some(_)) => "dual",
            (StorageTarget::Cloud, None) => "cloud",
            (StorageTarget::Local, None) => "local",
        }
        .to_string();
        let local_info = self.local.as_ref().map(|l| l.info());
        let cloud_info = self
            .s3
            .as_ref()
            .filter(|s| s.is_configured())
            .map(|s| CloudStorageInfo {
                configured: true,
                bucket: s.bucket_name().to_string(),
                region: s.region_name().to_string(),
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
            cloud: cloud_info,
        }
    }

    pub async fn backup_payload(&self, payload: &Value) -> BackupSyncResult {
        let order = self.effective_order();
        let primary = self.effective_primary();
        let backup = self.effective_backup();
        let manga_count = payload
            .get("manga_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let exported_at = payload
            .get("exported_at")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);

        let mut results = Vec::with_capacity(order.len());
        let mut primary_ok = false;
        let mut backup_ok: Option<bool> = None;
        let mut primary_key = String::new();

        for (idx, target) in order.iter().copied().enumerate() {
            let role = if idx == 0 { "primary" } else { "backup" };
            let outcome = match target {
                StorageTarget::Local => match &self.local {
                    Some(local) => match local.upload_json(payload).await {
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
                        match s3.upload_json(&key, payload).await {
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
        let cfg = self.config();
        let primary = self.effective_primary();
        let backup = self.effective_backup();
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
}
