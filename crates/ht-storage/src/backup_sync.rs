use crate::s3::S3Client;
use ht_db::{Db, ImportStats};
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{info, warn};

#[derive(Clone)]
pub struct LibrarySyncer {
    s3: Option<S3Client>,
    lock: Arc<Mutex<()>>,
}

impl LibrarySyncer {
    pub fn new(s3: Option<S3Client>) -> Self {
        Self {
            s3,
            lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn s3(&self) -> Option<&S3Client> {
        self.s3.as_ref()
    }

    pub async fn sync_to_r2(&self, db: &Db) -> bool {
        let Some(s3) = &self.s3 else { return false };
        if !s3.is_configured() {
            return false;
        }
        let _guard = self.lock.lock().await;
        let payload = match db.export_library() {
            Ok(p) => p,
            Err(e) => {
                warn!(error = %e, "r2_library_export_failed");
                return false;
            }
        };
        let key = s3.library_backup_key();
        match s3.upload_json(&key, &payload).await {
            Ok(_) => true,
            Err(e) => {
                warn!(error = %e, "r2_library_sync_failed");
                false
            }
        }
    }

    pub async fn restore_if_empty(&self, db: &Db) -> Option<ImportStats> {
        let s3 = self.s3.as_ref()?;
        if !s3.is_configured() {
            return None;
        }
        if db.count_manga().unwrap_or(0) > 0 {
            return None;
        }
        let payload = match s3.download_json(&s3.library_backup_key()).await {
            Ok(Some(p)) => p,
            Ok(None) => return None,
            Err(e) => {
                warn!(error = %e, "r2_library_auto_restore_failed");
                return None;
            }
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
                info!(?stats, "library_restored_from_r2");
                Some(stats)
            }
            Err(e) => {
                warn!(error = %e, "r2_library_auto_restore_import_failed");
                None
            }
        }
    }
}
