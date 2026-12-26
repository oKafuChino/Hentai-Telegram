use crate::multi::{BackupSyncResult, MultiStorage, RestoreLibraryResult, StorageTarget};
use crate::s3::S3Client;
use ht_db::{Db, ImportStats};
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{info, warn};

#[derive(Clone)]
pub struct LibrarySyncer {
    storage: MultiStorage,
    lock: Arc<Mutex<()>>,
}

impl LibrarySyncer {
    pub fn new(s3: Option<S3Client>) -> Self {
        Self::with_multi(MultiStorage::cloud_only(s3))
    }

    pub fn with_multi(storage: MultiStorage) -> Self {
        Self {
            storage,
            lock: Arc::new(Mutex::new(())),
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
        let _guard = self.lock.lock().await;
        let payload = match db.export_library() {
            Ok(p) => p,
            Err(e) => {
                warn!(error = %e, "library_export_failed");
                return None;
            }
        };
        const MAX_BACKUP_BYTES: usize = 64 * 1024 * 1024;
        if let Ok(encoded) = serde_json::to_vec(&payload) {
            if encoded.len() > MAX_BACKUP_BYTES {
                warn!(size = encoded.len(), "library_backup_exceeds_max_bytes");
                return None;
            }
        }
        Some(self.storage.backup_payload(&payload).await)
    }

    pub async fn sync_to_r2(&self, db: &Db) -> bool {
        self.sync_library(db).await.map(|r| r.ok).unwrap_or(false)
    }

    pub async fn restore_library(
        &self,
        db: &Db,
        overwrite: bool,
        preferred: Option<StorageTarget>,
    ) -> Result<RestoreLibraryResult, ht_core::JobError> {
        let _guard = self.lock.lock().await;
        let (source_target, key, payload, fallback_used) =
            self.storage.download_library_backup(preferred).await?;
        let manga_count = payload
            .get("mangas")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        let stats = db.import_library(&payload, overwrite)?;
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
        let _guard = self.lock.lock().await;
        match db.count_manga() {
            Ok(0) => {}
            Ok(_) => return None,
            Err(e) => {
                warn!(error = %e, "library_count_failed_skip_auto_restore");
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
        match db.import_library(&payload, false) {
            Ok(stats) => {
                info!(
                    ?stats,
                    source = %source_target.as_str(),
                    fallback_used,
                    "library_restored_from_storage"
                );
                Some(stats)
            }
            Err(e) => {
                warn!(error = %e, source = %source_target.as_str(), "library_auto_restore_import_failed");
                None
            }
        }
    }
}
