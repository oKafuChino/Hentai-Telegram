use crate::multi::{
    BackupSyncResult, FullLibrarySyncResult, MultiStorage, PullFromCloudResult,
    RestoreLibraryResult, StorageTarget, SyncDirection,
};
use crate::s3::S3Client;
use ht_db::{Db, ImportStats};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::Mutex;
use tracing::{info, warn};

#[derive(Clone)]
pub struct LibrarySyncer {
    storage: MultiStorage,
    metadata_lock: Arc<Mutex<()>>,
    media_lock: Arc<Mutex<()>>,
}

impl LibrarySyncer {
    pub fn new(s3: Option<S3Client>) -> Self {
        Self::with_multi(MultiStorage::cloud_only(s3))
    }

    pub fn with_multi(storage: MultiStorage) -> Self {
        Self {
            storage,
            metadata_lock: Arc::new(Mutex::new(())),
            media_lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn storage(&self) -> &MultiStorage {
        &self.storage
    }

    pub fn s3(&self) -> Option<&S3Client> {
        self.storage.s3()
    }

    pub async fn sync_library(&self, db: &Db) -> Option<BackupSyncResult> {
        if !self.storage.is_any_enabled() {
            return None;
        }
        let _guard = self.metadata_lock.lock().await;
        let db_clone = db.clone();
        let (encoded, manga_count, exported_at) =
            match tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, u64, f64), String> {
                let payload = db_clone.export_library().map_err(|e| e.to_string())?;
                let manga_count = payload
                    .get("manga_count")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let exported_at = payload
                    .get("exported_at")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                let encoded = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
                Ok((encoded, manga_count, exported_at))
            })
            .await
            {
                Ok(Ok(res)) => res,
                Ok(Err(e)) => {
                    warn!(error = %e, "library_export_failed");
                    return None;
                }
                Err(e) => {
                    warn!(error = %e, "library_export_join_failed");
                    return None;
                }
            };
        if encoded.len() > crate::multi::MAX_BACKUP_BYTES {
            warn!(size = encoded.len(), "library_backup_exceeds_max_bytes");
            return None;
        }
        Some(
            self.storage
                .backup_encoded_payload(encoded, manga_count, exported_at)
                .await,
        )
    }

    pub async fn sync_to_r2(&self, db: &Db) -> bool {
        self.sync_library(db).await.map(|r| r.ok).unwrap_or(false)
    }

    pub async fn sync_library_full<F>(
        &self,
        db: &Db,
        include_media: bool,
        direction: SyncDirection,
        on_progress: F,
    ) -> Result<FullLibrarySyncResult, ht_core::JobError>
    where
        F: Fn(&str),
    {
        if !self.storage.is_any_enabled() {
            return Err(ht_core::JobError::validation(
                "未启用任何可用存储库（本地或 S3/R2），无法同步漫画库",
            ));
        }
        let Ok(_media_guard) = self.media_lock.try_lock() else {
            return Err(ht_core::JobError::validation(
                "已有同步或拉取任务正在进行中，请稍后再试",
            ));
        };
        let t0 = Instant::now();
        on_progress("正在导出数据库并同步漫画库元数据...");
        let metadata = {
            let _meta_guard = self.metadata_lock.lock().await;
            let db_clone = db.clone();
            let (encoded, manga_count, exported_at) = tokio::task::spawn_blocking(
                move || -> Result<(Vec<u8>, u64, f64), ht_core::JobError> {
                    let payload = db_clone.export_library()?;
                    let encoded = serde_json::to_vec(&payload).map_err(|e| {
                        ht_core::JobError::job(
                            "SYNC_FAILED",
                            format!("序列化漫画库元数据失败: {e}"),
                            false,
                        )
                    })?;
                    if encoded.len() > crate::multi::MAX_BACKUP_BYTES {
                        return Err(ht_core::JobError::job(
                            "SIZE_LIMIT",
                            "漫画库备份体积超出上限 (64 MiB)",
                            false,
                        ));
                    }
                    let manga_count = payload
                        .get("manga_count")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let exported_at = payload
                        .get("exported_at")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    Ok((encoded, manga_count, exported_at))
                },
            )
            .await
            .map_err(|e| {
                ht_core::JobError::job("SYNC_FAILED", format!("导出漫画库线程异常: {e}"), false)
            })??;
            self.storage
                .backup_encoded_payload(encoded, manga_count, exported_at)
                .await
        };
        let media = if include_media {
            Some(self.storage.sync_media(direction, &on_progress).await)
        } else {
            None
        };
        let media_ok = media.as_ref().map(|m| m.failed_count == 0).unwrap_or(true);
        Ok(FullLibrarySyncResult {
            ok: metadata.ok && media_ok,
            metadata,
            media,
            elapsed_ms: t0.elapsed().as_millis() as u64,
        })
    }

    pub async fn pull_all_from_cloud<F>(
        &self,
        db: &Db,
        overwrite: bool,
        include_backup: bool,
        restore_db: bool,
        on_progress: F,
    ) -> Result<PullFromCloudResult, ht_core::JobError>
    where
        F: Fn(&str),
    {
        let Ok(_media_guard) = self.media_lock.try_lock() else {
            return Err(ht_core::JobError::validation(
                "已有同步或拉取任务正在进行中，请稍后再试",
            ));
        };
        let (mut res, backup_payload) = self
            .storage
            .pull_all_from_cloud(overwrite, include_backup || restore_db, &on_progress)
            .await?;

        if restore_db {
            if let Some(payload) = backup_payload {
                let _meta_guard = self.metadata_lock.lock().await;
                on_progress("正在将云端元数据导入本地数据库...");
                let db_clone = db.clone();
                match tokio::task::spawn_blocking(move || {
                    db_clone.import_library(&payload, overwrite)
                })
                .await
                {
                    Ok(Ok(stats)) => {
                        res.db_imported_manga = Some(stats.imported_manga);
                        res.db_skipped_manga = Some(stats.skipped_manga);
                    }
                    Ok(Err(e)) => {
                        res.failed_count += 1;
                        res.ok = false;
                        res.errors.push(format!("导入本地数据库失败: {e}"));
                    }
                    Err(e) => {
                        res.failed_count += 1;
                        res.ok = false;
                        res.errors.push(format!("导入本地数据库线程异常: {e}"));
                    }
                }
            }
        }
        Ok(res)
    }

    pub async fn restore_library(
        &self,
        db: &Db,
        overwrite: bool,
        preferred: Option<StorageTarget>,
    ) -> Result<RestoreLibraryResult, ht_core::JobError> {
        let _guard = self.metadata_lock.lock().await;
        let (source_target, key, payload, fallback_used) =
            self.storage.download_library_backup(preferred).await?;
        let manga_count = payload
            .get("mangas")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        let db_clone = db.clone();
        let stats =
            tokio::task::spawn_blocking(move || db_clone.import_library(&payload, overwrite))
                .await
                .map_err(|e| {
                    ht_core::JobError::job("DB_ERROR", format!("导入备份任务异常: {e}"), true)
                })??;
        Ok(RestoreLibraryResult {
            source_target,
            fallback_used,
            key,
            manga_count,
            imported_manga: stats.imported_manga,
            skipped_manga: stats.skipped_manga,
            imported_chapters: stats.imported_chapters,
            imported_tasks: stats.imported_tasks,
        })
    }

    pub async fn restore_if_empty(&self, db: &Db) -> Option<ImportStats> {
        if !self.storage.is_any_enabled() {
            return None;
        }
        let _guard = self.metadata_lock.lock().await;
        let db_count = db.clone();
        match tokio::task::spawn_blocking(move || db_count.count_manga()).await {
            Ok(Ok(0)) => {}
            Ok(Ok(_)) => return None,
            Ok(Err(e)) => {
                warn!(error = %e, "library_count_failed_skip_auto_restore");
                return None;
            }
            Err(e) => {
                warn!(error = %e, "library_count_join_failed_skip_auto_restore");
                return None;
            }
        }
        let (source_target, _key, payload, fallback_used) =
            match self.storage.download_library_backup(None).await {
                Ok(r) => r,
                Err(_) => return None,
            };
        let has_mangas = payload
            .get("mangas")
            .and_then(|v| v.as_array())
            .map(|a| !a.is_empty())
            .unwrap_or(false);
        if !has_mangas {
            return None;
        }
        let db_import = db.clone();
        match tokio::task::spawn_blocking(move || db_import.import_library(&payload, false)).await {
            Ok(Ok(stats)) => {
                info!(
                    ?stats,
                    source = %source_target.as_str(),
                    fallback_used,
                    "library_restored_from_storage"
                );
                Some(stats)
            }
            Ok(Err(e)) => {
                warn!(error = %e, source = %source_target.as_str(), "library_auto_restore_import_failed");
                None
            }
            Err(e) => {
                warn!(error = %e, source = %source_target.as_str(), "library_auto_restore_join_failed");
                None
            }
        }
    }
}
