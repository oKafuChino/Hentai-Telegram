pub mod backup_sync;
pub mod http_upload;
pub mod local;
pub mod multi;
pub mod s3;

pub use backup_sync::LibrarySyncer;
pub use http_upload::{upload_catbox, upload_presigned_s3, upload_telegraph_proxy, PresignedPut};
pub use local::{
    validate_storage_id, LocalInventoryStats, LocalObjectEntry, LocalStorageInfo, LocalStore,
};
pub use multi::{
    BackupSyncResult, CloudStorageInfo, FullLibrarySyncResult, MediaSyncResult, MediaUploadOutcome,
    MultiStorage, MultiStorageStatus, PullFromCloudResult, RestoreLibraryResult, StorageConfig,
    StorageConfigPatch, StorageScanReport, StorageTarget, SyncDirection, TargetSyncOutcome,
    STORAGE_CONFIG_DB_KEY,
};
pub use s3::{BucketInfo, S3Client, S3ObjectEntry};
