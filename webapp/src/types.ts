export type TabKey = "overview" | "batch" | "nodes" | "storage" | "library";

export type StorageTarget = "local" | "cloud";

export interface StorageConfig {
  local_enabled: boolean;
  cloud_enabled: boolean;
  primary: StorageTarget;
  backup_enabled: boolean;
  backup_media: boolean;
}

export interface LocalStorageInfo {
  root: string;
  library_dir: string;
  backup_path: string;
  public_url: string;
  backup_exists: boolean;
  backup_size_bytes: number | null;
  backup_updated_at: number | null;
}

export interface LocalInventoryStats {
  file_count: number;
  total_bytes: number;
  manga_dir_count: number;
  staging_file_count: number;
  staging_bytes: number;
}

export interface CloudStorageInfo {
  configured: boolean;
  endpoint?: string;
  bucket: string;
  region: string;
  key_prefix?: string;
  public_url: string;
  backup_key: string;
}

export type SyncDirection =
  | "primary_to_backup"
  | "local_to_cloud"
  | "cloud_to_local"
  | "bidirectional";

export interface StorageScanReport {
  scanned_at: number;
  local_file_count: number;
  local_total_bytes: number;
  local_manga_dirs: number;
  cloud_scanned: boolean;
  cloud_file_count: number;
  cloud_total_bytes: number;
  cloud_backup_exists: boolean | null;
  cloud_backup_size_bytes: number | null;
  cloud_error: string | null;
  in_sync_count: number;
  local_only_count: number;
  cloud_only_count: number;
  local_only_bytes: number;
  cloud_only_bytes: number;
  truncated: boolean;
}

export interface MediaSyncResult {
  direction: string;
  skipped_reason: string | null;
  scanned_local: number;
  scanned_cloud: number;
  copied_to_cloud: number;
  copied_to_local: number;
  bytes_transferred: number;
  skipped_existing: number;
  failed_count: number;
  errors: string[];
}

export interface FullLibrarySyncResult {
  ok: boolean;
  metadata: BackupSyncResult;
  media: MediaSyncResult | null;
  elapsed_ms: number;
}

export interface PullFromCloudResult {
  ok: boolean;
  scanned_cloud: number;
  downloaded_files: number;
  skipped_existing: number;
  overwritten_files: number;
  bytes_transferred: number;
  backup_pulled: boolean;
  backup_size_bytes: number | null;
  db_imported_manga: number | null;
  db_skipped_manga: number | null;
  failed_count: number;
  truncated: boolean;
  errors: string[];
  elapsed_ms: number;
}

export interface MultiStorageStatus {
  config: StorageConfig;
  effective_primary: StorageTarget;
  effective_backup: StorageTarget | null;
  mode: "dual" | "local" | "cloud" | string;
  local_available: boolean;
  cloud_available: boolean;
  local: LocalStorageInfo | null;
  local_inventory?: LocalInventoryStats | null;
  cloud: CloudStorageInfo | null;
  disk?: DiskMetrics | null;
}

export interface BackupSyncResult {
  ok: boolean;
  primary_ok: boolean;
  backup_ok: boolean | null;
  fallback_used: boolean;
  primary: StorageTarget;
  backup: StorageTarget | null;
  key: string;
  manga_count: number;
  exported_at: number;
  results: Array<{
    target: StorageTarget;
    role: string;
    ok: boolean;
    location: string | null;
    error: string | null;
  }>;
}

export interface RestoreLibraryResult {
  source_target: StorageTarget;
  fallback_used: boolean;
  key: string;
  manga_count: number;
  imported_manga: number;
  skipped_manga: number;
  imported_chapters: number;
  imported_tasks: number;
}

export interface MePayload {
  user: {
    id: number;
    first_name?: string;
    last_name?: string;
    username?: string;
  };
  channel_id: string;
  channel_url: string | null;
  send_bot_notifications: boolean;
  r2_configured: boolean;
  storage_mode?: "dual" | "local" | "cloud" | string;
  storage_primary?: StorageTarget;
  storage_backup?: StorageTarget | null;
  local_storage_enabled?: boolean;
  cloud_storage_enabled?: boolean;
  updater_configured: boolean;
  git_revision: string;
  max_batch_items: number;
  features: {
    multi_node: boolean;
    multi_storage?: boolean;
    metadata_edit: boolean;
  };
}

export interface TaskSummary {
  id: string;
  manga_id: number | null;
  source: string;
  source_id: string;
  display_id: string;
  title: string;
  status: string;
  phase: string;
  progress: string;
  error_code: string | null;
  error: string | null;
  channel_message_id: number | null;
  channel_link: string | null;
  assigned_node_id: string | null;
  assigned_node_name?: string | null;
  created_at: number;
  updated_at: number;
}

export interface DiskMetrics {
  free_bytes: number | null;
  total_bytes: number | null;
  used_bytes: number | null;
  free_gb: number | null;
  total_gb: number | null;
  used_percent: number | null;
}

export interface NodeItem {
  id: string;
  name: string;
  role: string;
  status: "ONLINE" | "DEGRADED" | "OFFLINE" | "DRAINING" | "DISABLED" | string;
  capabilities: string[];
  worker_capabilities?: string[];
  concurrency_limit: number;
  download_concurrency?: number;
  active_tasks: number;
  drain_requested?: boolean;
  enabled?: boolean;
  priority?: number;
  compress_enabled?: boolean | null;
  compress_threads?: number | null;
  effective_compress_enabled?: boolean;
  effective_compress_threads?: number;
  token_prefix?: string | null;
  last_error?: string | null;
  last_heartbeat_at: number;
  heartbeat_age_seconds: number | null;
  meta: {
    uptime_seconds?: number;
    heartbeat_age_seconds?: number;
    disk?: DiskMetrics;
    memory?: {
      rss_mb: number | null;
      limit_mb: number | null;
    };
    python_version?: string;
    platform?: string;
    git_revision?: string;
    current_task?: {
      id: string;
      status: string;
      progress: string;
      title: string;
      source: string;
      source_id: string;
    } | null;
    pid?: number;
    image_format?: string;
    image_optimize_enabled?: boolean;
  };
}

export interface OverviewPayload {
  stats: {
    manga_total: number;
    chapter_total: number;
    manga_by_source: Record<string, number>;
    task_counts: Record<string, number>;
    active_tasks: number;
    queued_tasks: number;
    running_tasks: number;
    completed_today: number;
    failed_tasks: number;
    cancelled_tasks: number;
    completed_tasks: number;
    active_batches: number;
  };
  local_node: NodeItem;
  recent_tasks: TaskSummary[];
}

export interface BatchPreviewItem {
  index: number;
  raw: string;
  valid: boolean;
  duplicate: boolean;
  force: boolean;
  source: string;
  source_id: string;
  display_id: string;
  canonical_ref?: string;
  existing_status: string | null;
  reason: string;
}

export interface BatchPreviewPayload {
  total: number;
  exceeds_limit: boolean;
  max_items: number;
  global_force: boolean;
  valid_count: number;
  duplicate_count: number;
  invalid_count: number;
  items: BatchPreviewItem[];
}

export interface BatchItemEntry {
  index: number;
  raw: string;
  source: string;
  source_id: string;
  display_id: string;
  title: string;
  state: "pending" | "queued" | "skipped" | "failed" | string;
  reason: string;
  task_id: string | null;
  task_status: string | null;
  assigned_node_id?: string | null;
  assigned_node_name?: string | null;
  progress: string;
  error: string;
  channel_link: string | null;
}

export interface BatchRecord {
  id: string;
  user_id: number;
  completed: boolean;
  submit_state: "SUBMITTING" | "READY" | string;
  submit_progress: string;
  has_active: boolean;
  stats: {
    total: number;
    pending: number;
    queued: number;
    skipped: number;
    submit_failed: number;
    completed: number;
    active: number;
    failed: number;
    cancelled: number;
  };
  items: BatchItemEntry[];
  created_at: number;
  updated_at: number;
}

export interface BatchesListPayload {
  items: BatchRecord[];
  total: number;
  page: number;
  page_size: number;
  total_pages: number;
}

export interface NodesPayload {
  summary: {
    total_nodes: number;
    online_nodes: number;
    total_concurrency: number;
    running_tasks: number;
    queued_tasks: number;
    multi_node_enabled: boolean;
    worker_api_enabled?: boolean;
    local_worker_enabled?: boolean;
    dispatch_policy?: string;
    public_url?: string;
    sharding?: {
      enabled: boolean;
      shard_pages: number;
    };
    worker_compression?: {
      compress_on_master: boolean;
      worker_compress_enabled: boolean;
    };
  };
  nodes: NodeItem[];
  sources_config: Record<
    string,
    {
      label: string;
      configured: boolean;
      custom_domains?: number;
      api_key_configured?: boolean;
    }
  >;
}

export interface ProbesPayload {
  checked_at: number;
  cached: boolean;
  channel: {
    configured: boolean;
    ok: boolean;
    latency_ms?: number;
    title?: string;
    id?: number | string;
    username?: string;
    can_delete_messages?: boolean;
    error?: string;
  };
  storage: {
    configured: boolean;
    ok: boolean;
    mode: string;
    primary?: StorageTarget;
    backup?: StorageTarget | null;
    backup_media?: boolean;
    latency_ms?: number;
    bucket?: string;
    region?: string;
    public_url?: string;
    upload_url?: string;
    error?: string;
    local?: {
      configured: boolean;
      ok: boolean;
      latency_ms?: number;
      root?: string;
      backup_exists?: boolean;
      backup_size_bytes?: number | null;
      backup_updated_at?: number | null;
      public_url?: string;
      error?: string;
    } | null;
    cloud?: {
      configured: boolean;
      ok: boolean;
      latency_ms?: number;
      bucket?: string;
      region?: string;
      public_url?: string;
      error?: string;
    } | null;
  };
  telegraph: {
    ok: boolean;
    api_url: string;
    token_ready: boolean;
    http_status?: number;
    latency_ms?: number;
    error?: string;
  };
}

export interface MangaListItem {
  id: number;
  source: string;
  source_id: string;
  display_id: string;
  title: string;
  authors: string[];
  tags: string[];
  cover_url: string | null;
  index_url: string | null;
  telegraph_preview_url: string | null;
  source_url: string | null;
  created_at: number;
  chapter_count: number;
  uploaded_chapter_count: number;
  total_pages: number;
  channel_message_id: number | null;
  channel_link: string | null;
  latest_task: {
    id: string;
    status: string;
    phase: string;
    progress: string;
    error_code: string | null;
    error: string | null;
    channel_message_id: number | null;
    updated_at: number;
  } | null;
}

export interface MangaListPayload {
  items: MangaListItem[];
  total: number;
  page: number;
  page_size: number;
  total_pages: number;
}

export interface MangaChapterDetail {
  id: number;
  source_id: string;
  ordinal: number;
  title: string;
  page_count: number;
  status: string;
  telegraph_url: string | null;
  telegraph_urls: string[];
}

export interface MangaDetailPayload {
  id: number;
  source: string;
  source_id: string;
  display_id: string;
  title: string;
  authors: string[];
  tags: string[];
  cover_url: string | null;
  index_url: string | null;
  telegraph_preview_url: string | null;
  source_url: string | null;
  channel_message_id: number | null;
  channel_link: string | null;
  created_at: number;
  chapters: MangaChapterDetail[];
  tasks: TaskSummary[];
}

export interface AdminJob {
  id: string;
  kind: string;
  user_id: number;
  status: "RUNNING" | "COMPLETED" | "FAILED";
  progress: string;
  result: Record<string, unknown> | null;
  error: string | null;
  created_at: number;
  updated_at: number;
}

export interface ChannelTagsSetting {
  default_tags: string[];
  env_default: string[];
}
