use ht_core::fs_safe::{contained, staged_pages};
use ht_core::security::unix_now;
use ht_core::{decode_manga, manga_storage_id, JobError, Manga, Page, Settings, ALL_SOURCES};
use ht_db::{ChapterPatch, ClaimedShardBundle, Db, MangaPatch, ShardPlanChapter, TaskPatch, TaskRow};
use ht_media::{detect_image_ext, optimize_and_slice_page};
use ht_providers::jmcomic::descramble_dynamic_image;
use ht_providers::SourceProvider;
use ht_service::diagnostics::read_disk_usage;
use ht_storage::LibrarySyncer;
use ht_telegraph::{IndexChapterLink, TelegraphClient};
use ht_tg_api::{ChannelPublisher, PublishChapterRef};
use rand::Rng;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Semaphore};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

#[derive(Clone)]
pub struct WorkerContext {
    pub db: Db,
    pub jm_provider: Arc<SourceProvider>,
    pub exhentai_provider: Option<Arc<SourceProvider>>,
    pub ehentai_provider: Option<Arc<SourceProvider>>,
    pub nhentai_provider: Option<Arc<SourceProvider>>,
    pub telegraph: TelegraphClient,
    pub publisher: ChannelPublisher,
    pub syncer: LibrarySyncer,
    pub settings: Settings,
    pub storage_root: PathBuf,
    pub heartbeat_ms: Arc<AtomicI64>,
    pub current_task_id: Arc<Mutex<Option<String>>>,
}

impl WorkerContext {
    fn touch_heartbeat(&self) {
        self.heartbeat_ms
            .store((unix_now() * 1000.0) as i64, Ordering::Relaxed);
    }

    fn has_low_disk(&self) -> bool {
        if !self.settings.disk_space_check_enabled {
            return false;
        }
        match read_disk_usage(&self.storage_root) {
            Some((free, _)) => free < self.settings.min_free_space_gb * 1_073_741_824,
            None => false,
        }
    }

    fn has_resume_disk(&self) -> bool {
        if !self.settings.disk_space_check_enabled {
            return false;
        }
        match read_disk_usage(&self.storage_root) {
            Some((free, _)) => free >= self.settings.resume_free_space_gb * 1_073_741_824,
            None => false,
        }
    }

    fn provider_for(&self, source: &str) -> Result<Arc<SourceProvider>, JobError> {
        match source {
            "exhentai" => self
                .exhentai_provider
                .clone()
                .ok_or_else(|| JobError::job("EXHENTAI_CONFIG", "ExHentai 下载模块未配置", false)),
            "ehentai" => self
                .ehentai_provider
                .clone()
                .ok_or_else(|| JobError::job("EHENTAI_CONFIG", "E-Hentai 下载模块未配置", false)),
            "nhentai" => self
                .nhentai_provider
                .clone()
                .ok_or_else(|| JobError::job("NHENTAI_CONFIG", "nHentai 下载模块未配置", false)),
            _ => Ok(self.jm_provider.clone()),
        }
    }

    fn check_task(&self, task_id: &str, lease_token: Option<&str>) -> Result<(), JobError> {
        self.touch_heartbeat();
        let Some(row) = self.db.get_task(task_id)? else {
            return Err(JobError::cancelled());
        };
        if row.cancel_requested {
            return Err(JobError::cancelled());
        }
        if let Some(tok) = lease_token {
            if row.assigned_node_id.as_deref() != Some("local")
                || row.lease_token.as_deref() != Some(tok)
            {
                return Err(JobError::lease_lost("节点租约已失效，停止当前任务"));
            }
        }
        if self.has_low_disk() {
            return Err(JobError::disk_low());
        }
        Ok(())
    }

    fn cleanup_orphaned_staging(&self) {
        let staging = self.storage_root.join("staging");
        if let Ok(entries) = std::fs::read_dir(&staging) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_symlink() || !p.is_dir() {
                    continue;
                }
                let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if matches!(name, "worker_raw" | "worker_compressed") {
                    // Preserve active raw offload staging; only prune entries older than 1 hour.
                    if let Ok(raw_entries) = std::fs::read_dir(&p) {
                        let now = std::time::SystemTime::now();
                        for sub in raw_entries.flatten() {
                            let sp = sub.path();
                            if let Ok(sm) = std::fs::symlink_metadata(&sp) {
                                if !sm.file_type().is_symlink()
                                    && sm
                                        .modified()
                                        .ok()
                                        .and_then(|m| now.duration_since(m).ok())
                                        .is_some_and(|age| age.as_secs() > 3600)
                                {
                                    if sm.is_dir() {
                                        let _ = std::fs::remove_dir_all(&sp);
                                    } else if sm.is_file() {
                                        let _ = std::fs::remove_file(&sp);
                                    }
                                }
                            }
                        }
                    }
                    continue;
                }
                let keep_alive = if let Some(rest) = name.strip_prefix("sh-") {
                    let _ = rest;
                    matches!(
                        self.db.get_shard_status(name).ok().flatten().as_deref(),
                        Some("PENDING" | "RUNNING")
                    )
                } else {
                    let status = self.db.get_task(name).ok().flatten().map(|t| t.status);
                    status.is_some()
                        && !matches!(
                            status.as_deref(),
                            Some(
                                "COMPLETED"
                                    | "FAILED"
                                    | "CANCELLED"
                                    | "PAUSED_DISK"
                                    | "READY_TO_PUBLISH"
                            )
                        )
                };
                if !keep_alive {
                    let _ = std::fs::remove_dir_all(&p);
                }
            }
        }
    }

    pub async fn run_worker_loop(&self, cancel: CancellationToken) {
        let _ = std::fs::create_dir_all(self.storage_root.join("staging"));
        if let Err(e) = self.db.recover(self.settings.multi_node_enabled) {
            warn!(error = %e, "worker_recover_failed");
        }
        self.cleanup_orphaned_staging();

        while !cancel.is_cancelled() {
            match self.run_once(&cancel).await {
                true => {}
                false => {
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                    }
                }
            }
        }
    }

    async fn run_once(&self, cancel: &CancellationToken) -> bool {
        self.touch_heartbeat();
        if self.has_resume_disk() {
            let _ = self.db.resume_paused_disk();
        }

        if self.settings.multi_node_enabled {
            if !self.settings.local_worker_enabled || self.has_low_disk() {
                return false;
            }
            if self.db.get_node("local").ok().flatten().is_none() {
                let caps: Vec<String> = ALL_SOURCES.iter().map(|s| (*s).to_string()).collect();
                let _ = self.db.upsert_node(
                    "local",
                    "主节点 (Local)",
                    "master",
                    "ONLINE",
                    &caps,
                    1,
                    0,
                    None,
                    &serde_json::json!({ "runtime": "rust", "pid": std::process::id() }),
                    None,
                );
            }
            let caps: Vec<String> = ALL_SOURCES.iter().map(|s| (*s).to_string()).collect();
            if let Ok(Some(sb)) = self.db.claim_shard(
                "local",
                Some(&caps),
                self.settings.node_lease_seconds as f64,
                90.0,
                10.0,
            ) {
                self.execute_local_shard(sb, cancel).await;
                return true;
            }
            let shard_grace = if self
                .db
                .get_sharding_config(
                    self.settings.experimental_shard_enabled,
                    self.settings.experimental_shard_pages,
                )
                .enabled
            {
                ht_db::shards::SHARD_CLAIM_GRACE_SECONDS
            } else {
                0.0
            };
            let bundle = match self.db.claim_task_with_shard_grace(
                "local",
                Some(&caps),
                self.settings.node_lease_seconds as f64,
                &self.settings.node_dispatch_policy,
                90.0,
                10.0,
                shard_grace,
            ) {
                Ok(Some(b)) => b,
                _ => return false,
            };
            self.execute_multi_node_download(bundle.task, cancel).await;
            return true;
        }

        let task = match self.db.next_task() {
            Ok(Some(t)) => t,
            _ => return false,
        };
        let task_id = task.id.clone();
        *self.current_task_id.lock().await = Some(task_id.clone());
        let mut preserve_staging = false;

        match self.execute_single_node(&task, cancel).await {
            Ok(()) => {
                for wait_ms in [0u64, 200, 600, 1500, 3000] {
                    if wait_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                    }
                    match self.db.finish_task(&task_id, "COMPLETED", None, None) {
                        Ok(()) => break,
                        Err(e) if e.retryable() && wait_ms < 3000 => {
                            warn!(task = %task_id, error = %e, "finish_task_completed_retrying");
                        }
                        Err(e) => {
                            warn!(task = %task_id, error = %e, "finish_task_completed_failed");
                            break;
                        }
                    }
                }
                self.syncer.sync_to_r2(&self.db).await;
            }
            Err(JobError::Cancelled) => {
                let _ = self.db.finish_task(
                    &task_id,
                    "CANCELLED",
                    Some("CANCELLED"),
                    Some("任务已取消；已发布的文件保留"),
                );
            }
            Err(JobError::DiskLow) => {
                let _ = self.db.update_task(
                    &task_id,
                    TaskPatch {
                        status: Some("PAUSED_DISK".to_string()),
                        error_code: Some(Some("DISK_LOW".to_string())),
                        error: Some(Some("剩余磁盘空间不足，任务已暂停".to_string())),
                        ..Default::default()
                    },
                );
            }
            Err(err) => {
                let attempts = (task.attempts + 1) as u32;
                let msg = err.to_string();
                warn!(task = %task_id, code = %err.code(), attempts = attempts, "task_error");
                if err.retryable() && attempts < self.settings.retry_max_attempts {
                    preserve_staging = true;
                    let jitter: f64 = rand::thread_rng().gen();
                    let delay = err
                        .delay()
                        .max((2f64.powi(attempts.min(10) as i32) + jitter).min(300.0));
                    let _ = self.db.update_task(
                        &task_id,
                        TaskPatch {
                            status: Some("RETRY_WAIT".to_string()),
                            attempts: Some(attempts as i64),
                            next_at: Some(unix_now() + delay),
                            error_code: Some(Some(err.code().to_string())),
                            error: Some(Some(msg.clone())),
                            progress: Some(format!(
                                "重试等待中 (第 {attempts}/{} 次): {msg}",
                                self.settings.retry_max_attempts
                            )),
                            ..Default::default()
                        },
                    );
                } else {
                    let _ = self
                        .db
                        .finish_task(&task_id, "FAILED", Some(err.code()), Some(&msg));
                }
            }
        }

        *self.current_task_id.lock().await = None;
        if !preserve_staging {
            if let Ok(stage) = contained(&self.storage_root.join("staging"), &task_id) {
                let _ = std::fs::remove_dir_all(stage);
            }
        }
        true
    }

    async fn execute_multi_node_download(&self, task: TaskRow, cancel: &CancellationToken) {
        let task_id = task.id.clone();
        let lease_token = task.lease_token.clone().unwrap_or_default();
        *self.current_task_id.lock().await = Some(task_id.clone());
        let mut preserve_staging = false;

        let hb_cancel = cancel.child_token();
        let hb_ctx = self.clone();
        let hb_tid = task_id.clone();
        let hb_tok = lease_token.clone();
        let hb_stop = hb_cancel.clone();
        let hb_handle = tokio::spawn(async move {
            let interval =
                Duration::from_secs(hb_ctx.settings.node_heartbeat_interval.max(5) as u64);
            let ttl = hb_ctx.settings.node_lease_seconds as f64;
            loop {
                tokio::select! {
                    _ = hb_stop.cancelled() => break,
                    _ = tokio::time::sleep(interval) => {
                        hb_ctx.touch_heartbeat();
                        match hb_ctx.db.renew_task_lease(&hb_tid, "local", &hb_tok, ttl, None, None, None) {
                            Ok(res) if res.cancel_requested => {
                                hb_stop.cancel();
                                break;
                            }
                            Ok(_) => {}
                            Err(_) => {
                                hb_stop.cancel();
                                break;
                            }
                        }
                    }
                }
            }
        });

        let res = self.download_and_upload(&task, Some(&lease_token), &hb_cancel).await;
        match res {
            Ok(()) => {
                for wait_ms in [0u64, 200, 600, 1500, 3000] {
                    if wait_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                    }
                    match self
                        .db
                        .complete_task_download(&task_id, "local", &lease_token, None)
                    {
                        Ok(_) => break,
                        Err(e) if e.retryable() && wait_ms < 3000 => {
                            warn!(task = %task_id, error = %e, "complete_task_download_retrying");
                        }
                        Err(e) => {
                            warn!(task = %task_id, error = %e, "complete_task_download_failed");
                            break;
                        }
                    }
                }
            }
            Err(JobError::LeaseConflict(_)) | Err(JobError::LeaseLost(_)) => {
                warn!(task = %task_id, "local_lease_lost");
            }
            Err(JobError::Cancelled) => {
                let _ = self.db.fail_task_lease(
                    &task_id,
                    "local",
                    &lease_token,
                    "CANCELLED",
                    "任务已取消",
                    false,
                    0.0,
                    true,
                    self.settings.retry_max_attempts,
                    false,
                );
            }
            Err(err) => {
                let attempts = (task.attempts + 1) as u32;
                let jitter: f64 = rand::thread_rng().gen();
                let delay = if err.retryable() {
                    preserve_staging = attempts < self.settings.retry_max_attempts;
                    err.delay()
                        .max((2f64.powi(attempts.min(10) as i32) + jitter).min(300.0))
                } else {
                    0.0
                };
                let _ = self.db.fail_task_lease(
                    &task_id,
                    "local",
                    &lease_token,
                    err.code(),
                    &err.to_string(),
                    err.retryable(),
                    delay,
                    false,
                    self.settings.retry_max_attempts,
                    false,
                );
            }
        }

        hb_cancel.cancel();
        let _ = hb_handle.await;
        *self.current_task_id.lock().await = None;
        if !preserve_staging {
            if let Ok(stage) = contained(&self.storage_root.join("staging"), &task_id) {
                let _ = std::fs::remove_dir_all(stage);
            }
        }
    }

    async fn execute_single_node(
        &self,
        task: &TaskRow,
        cancel: &CancellationToken,
    ) -> Result<(), JobError> {
        self.download_and_upload(task, None, cancel).await?;
        let manga = decode_manga(&task.snapshot)
            .map_err(|e| JobError::job("BAD_SNAPSHOT", format!("解析任务快照失败: {e}"), false))?;
        self.publish_manga_from_chapters(task, &manga, cancel).await
    }

    async fn download_and_upload(
        &self,
        task: &TaskRow,
        lease_token: Option<&str>,
        cancel_tok: &CancellationToken,
    ) -> Result<(), JobError> {
        let task_id = &task.id;
        self.check_task(task_id, lease_token)?;
        let manga = decode_manga(&task.snapshot)
            .map_err(|e| JobError::job("BAD_SNAPSHOT", format!("解析任务快照失败: {e}"), false))?;
        let provider = self.provider_for(&manga.source)?;
        let chapter_records = self.db.chapters(task.manga_id)?;
        let task_stage = contained(&self.storage_root.join("staging"), task_id)?;
        let _ = std::fs::create_dir_all(&task_stage);
        let policy = self.settings.image_policy();
        let version: String = lease_token
            .or(task.lease_token.as_deref())
            .unwrap_or(task_id)
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .take(8)
            .collect();
        let version = if version.is_empty() {
            Uuid::new_v4().simple().to_string()[..8].to_string()
        } else {
            version
        };

        let matched_records: Vec<_> = chapter_records
            .into_iter()
            .filter(|r| manga.chapters.iter().any(|c| c.source_id == r.source_id))
            .collect();
        let total_ch = matched_records.len();

        for (idx, record) in matched_records.iter().enumerate() {
            self.check_task(task_id, lease_token)?;
            let Some(chapter) = manga
                .chapters
                .iter()
                .find(|c| c.source_id == record.source_id)
            else {
                continue;
            };
            if record
                .telegraph_url
                .as_deref()
                .map(|s| !s.is_empty())
                .unwrap_or(false)
            {
                continue;
            }
            if let Some(ref existing_urls_raw) = record.image_urls {
                if let Ok(arr) = serde_json::from_str::<Vec<String>>(existing_urls_raw) {
                    if !arr.is_empty() {
                        continue;
                    }
                }
            }

            let pages: Vec<Page> = if let Some(ref existing_pages_raw) = record.pages {
                serde_json::from_str(existing_pages_raw).unwrap_or_default()
            } else {
                self.report_progress(
                    task_id,
                    lease_token,
                    "DOWNLOADING",
                    "download",
                    &format!("章节 {}/{total_ch}: 正在获取分页信息", chapter.ordinal),
                )?;
                let fetched = provider.get_pages(&chapter.source_id).await?;
                if fetched.is_empty() || fetched.len() > policy.max_chapter_pages {
                    return Err(JobError::job("PAGE_LIMIT", "章节为空或页数超出限制", false));
                }
                let pages_json =
                    serde_json::to_string(&fetched).unwrap_or_else(|_| "[]".to_string());
                self.save_checkpoint(task_id, lease_token, record.id, Some(&pages_json), None)?;
                fetched
            };

            if pages.is_empty()
                || pages
                    .iter()
                    .enumerate()
                    .any(|(i, p)| p.number as usize != i + 1)
            {
                return Err(JobError::job("BAD_PAGES", "章节页清单无效", false));
            }

            let ch_stage = task_stage.join(record.id.to_string());
            let _ = std::fs::create_dir_all(&ch_stage);

            self.report_progress(
                task_id,
                lease_token,
                "DOWNLOADING",
                "download",
                &format!(
                    "章节 {}/{total_ch}: 正在下载图片 (0/{})",
                    chapter.ordinal,
                    pages.len()
                ),
            )?;

            let sem = Arc::new(Semaphore::new(policy.download_concurrency.max(1)));
            let mut join_set = tokio::task::JoinSet::new();
            let mut descramble_map: HashMap<u32, usize> = HashMap::new();
            for page in &pages {
                if !staged_pages(&ch_stage, page.number).is_empty() {
                    let segs_file = ch_stage.join(format!("{:06}.segs", page.number));
                    if let Ok(raw) = std::fs::read_to_string(&segs_file) {
                        if let Ok(s) = raw.trim().parse::<usize>() {
                            descramble_map.insert(page.number, s);
                        }
                    }
                    continue;
                }
                let sem = sem.clone();
                let p_clone = page.clone();
                let prov = provider.clone();
                let stage = ch_stage.clone();
                let max_b = policy.max_page_bytes;
                let max_px = policy.max_pixels;
                join_set.spawn(async move {
                    let _permit = sem.acquire().await.map_err(|_| JobError::cancelled())?;
                    let part = stage.join(format!("{:06}.part", p_clone.number));
                    let segs = match prov.download_page(&p_clone, &part, max_b).await {
                        Ok(s) => s,
                        Err(e) => {
                            let _ = tokio::fs::remove_file(&part).await;
                            return Err(e);
                        }
                    };
                    let part_for_sniff = part.clone();
                    let ext = match tokio::task::spawn_blocking(move || {
                        detect_image_ext(&part_for_sniff, max_b, max_px)
                    })
                    .await
                    .map_err(|e| JobError::job("INTERNAL", format!("图片检测任务异常: {e}"), true))?
                    {
                        Ok(e) => e,
                        Err(e) => {
                            let _ = tokio::fs::remove_file(&part).await;
                            return Err(e);
                        }
                    };
                    // Persist `.segs` BEFORE committing the image filename so a crash or ENOSPC
                    // can never leave a raw scrambled image staged without descramble metadata.
                    let segs_file = stage.join(format!("{:06}.segs", p_clone.number));
                    if segs > 0 {
                        tokio::fs::write(&segs_file, segs.to_string())
                            .await
                            .map_err(|e| {
                                let _ = std::fs::remove_file(&part);
                                JobError::job(
                                    "FILESYSTEM",
                                    format!("写入反混淆元数据失败: {e}"),
                                    true,
                                )
                            })?;
                    }
                    let final_path = stage.join(format!("{:06}{ext}", p_clone.number));
                    tokio::fs::rename(&part, &final_path).await.map_err(|e| {
                        let _ = std::fs::remove_file(&part);
                        if segs > 0 {
                            let _ = std::fs::remove_file(&segs_file);
                        }
                        JobError::job("FILESYSTEM", format!("保存图片失败: {e}"), false)
                    })?;
                    Ok::<(u32, usize), JobError>((p_clone.number, segs))
                });
            }
            loop {
                let next = tokio::select! {
                    _ = cancel_tok.cancelled() => {
                        join_set.abort_all();
                        while join_set.join_next().await.is_some() {}
                        return Err(JobError::cancelled());
                    }
                    joined = join_set.join_next() => joined,
                };
                let Some(joined) = next else {
                    break;
                };
                let res = match joined {
                    Ok(Ok(pair)) => pair,
                    Ok(Err(e)) => {
                        join_set.abort_all();
                        while join_set.join_next().await.is_some() {}
                        return Err(e);
                    }
                    Err(e) => {
                        join_set.abort_all();
                        while join_set.join_next().await.is_some() {}
                        return Err(JobError::job(
                            "INTERNAL",
                            format!("下载任务异常中止: {e}"),
                            true,
                        ));
                    }
                };
                descramble_map.insert(res.0, res.1);
            }

            self.report_progress(
                task_id,
                lease_token,
                "UPLOADING",
                "upload",
                &format!(
                    "章节 {}/{total_ch}: 正在上传图片 (0/{})",
                    chapter.ordinal,
                    pages.len()
                ),
            )?;

            let mut image_urls = Vec::with_capacity(pages.len());
            for page in &pages {
                if cancel_tok.is_cancelled() {
                    return Err(JobError::cancelled());
                }
                self.check_task(task_id, lease_token)?;
                let candidates = staged_pages(&ch_stage, page.number);
                if candidates.len() != 1 {
                    return Err(JobError::job(
                        "BAD_IMAGE",
                        format!("缺少图片 {}", page.number),
                        false,
                    ));
                }
                let img_path = candidates[0].clone();
                let segs = descramble_map.get(&page.number).copied().unwrap_or(0);
                let is_cover = idx == 0 && page.number == 1;
                let stem = format!("{:06}", page.number);
                let pol = policy.clone();
                let stage_dir = ch_stage.clone();
                let upload_files = tokio::task::spawn_blocking(move || {
                    optimize_and_slice_page(
                        &img_path,
                        &stage_dir,
                        &stem,
                        &pol,
                        is_cover,
                        segs,
                        Some(descramble_dynamic_image),
                    )
                })
                .await
                .map_err(|e| {
                    JobError::job("INTERNAL", format!("图片处理线程失败: {e}"), false)
                })??;
                // Remove `.segs` immediately after successful descrambling/optimization so a
                // transient upload failure never double-descrambles the image on retry.
                let segs_file = ch_stage.join(format!("{:06}.segs", page.number));
                let _ = tokio::fs::remove_file(&segs_file).await;

                let total_slices = upload_files.len();
                let storage_id = manga_storage_id(&manga.source, &manga.source_id);
                for (si, ufile) in upload_files.iter().enumerate() {
                    let ext = ufile
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| format!(".{e}"))
                        .unwrap_or_else(|| ".jpg".to_string());
                    let token = if total_slices == 1 {
                        format!("{:04}", page.number)
                    } else {
                        format!("{:04}_{:02}", page.number, si + 1)
                    };
                    let s3_key = self
                        .telegraph
                        .s3
                        .as_ref()
                        .filter(|s| s.is_configured())
                        .and_then(|s3| {
                            s3.build_key(&storage_id, chapter.ordinal, &token, &ext, &version)
                                .ok()
                        });
                    let url = self
                        .telegraph
                        .upload_image_with_meta(
                            ufile,
                            Some(&storage_id),
                            Some(chapter.ordinal),
                            Some(&token),
                            Some(&version),
                            s3_key.as_deref(),
                        )
                        .await?;
                    image_urls.push(url);
                    let _ = std::fs::remove_file(ufile);
                }

                self.report_progress(
                    task_id,
                    lease_token,
                    "UPLOADING",
                    "upload",
                    &format!(
                        "章节 {}/{total_ch}: 正在上传图片 ({}/{})",
                        chapter.ordinal,
                        page.number,
                        pages.len()
                    ),
                )?;
            }

            let pages_json = serde_json::to_string(&pages).unwrap_or_else(|_| "[]".to_string());
            let urls_json = serde_json::to_string(&image_urls).unwrap_or_else(|_| "[]".to_string());
            self.save_checkpoint(
                task_id,
                lease_token,
                record.id,
                Some(&pages_json),
                Some(&urls_json),
            )?;
            let _ = std::fs::remove_dir_all(&ch_stage);
        }

        Ok(())
    }

    fn report_progress(
        &self,
        task_id: &str,
        lease_token: Option<&str>,
        status: &str,
        phase: &str,
        progress: &str,
    ) -> Result<(), JobError> {
        if let Some(tok) = lease_token {
            self.db
                .renew_task_lease(
                    task_id,
                    "local",
                    tok,
                    self.settings.node_lease_seconds as f64,
                    Some(status),
                    Some(phase),
                    Some(progress),
                )
                .map(|_| ())
                .map_err(|e| JobError::lease_lost(e.to_string()))
        } else {
            self.db.update_task(
                task_id,
                TaskPatch {
                    status: Some(status.to_string()),
                    phase: Some(phase.to_string()),
                    progress: Some(progress.to_string()),
                    ..Default::default()
                },
            )
        }
    }

    fn save_checkpoint(
        &self,
        task_id: &str,
        lease_token: Option<&str>,
        chapter_id: i64,
        pages_json: Option<&str>,
        image_urls_json: Option<&str>,
    ) -> Result<(), JobError> {
        if let Some(tok) = lease_token {
            self.db
                .save_chapter_checkpoint(
                    task_id,
                    "local",
                    tok,
                    chapter_id,
                    pages_json,
                    image_urls_json,
                    self.settings.node_lease_seconds as f64,
                )
                .map(|_| ())
                .map_err(|e| JobError::lease_lost(e.to_string()))
        } else {
            self.db.update_chapter(
                chapter_id,
                ChapterPatch {
                    pages: pages_json.map(|s| Some(s.to_string())),
                    image_urls: image_urls_json.map(|s| Some(s.to_string())),
                    ..Default::default()
                },
            )
        }
    }

    async fn publish_manga_from_chapters(
        &self,
        task: &TaskRow,
        manga: &Manga,
        cancel: &CancellationToken,
    ) -> Result<(), JobError> {
        let task_id = &task.id;
        let records = self.db.chapters(task.manga_id)?;
        let records: Vec<_> = records
            .into_iter()
            .filter(|r| manga.chapters.iter().any(|c| c.source_id == r.source_id))
            .collect();

        let mut published_any = false;
        for rec in &records {
            if cancel.is_cancelled() {
                return Err(JobError::cancelled());
            }
            self.check_task(task_id, None)?;
            if rec
                .telegraph_url
                .as_deref()
                .map(|s| !s.is_empty())
                .unwrap_or(false)
            {
                continue;
            }
            let Some(ch) = manga.chapters.iter().find(|c| c.source_id == rec.source_id) else {
                continue;
            };
            let img_urls: Vec<String> = rec
                .image_urls
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default();
            if img_urls.is_empty() {
                return Err(JobError::job(
                    "BAD_IMAGE",
                    format!("章节 {} 缺少已上传图片链接", ch.ordinal),
                    false,
                ));
            }
            let res = self
                .telegraph
                .create_chapter_page(&manga.title, &ch.title, ch.ordinal, &img_urls)
                .await?;
            let tg_urls_json = if res.all_urls.len() > 1 {
                Some(serde_json::to_string(&res.all_urls).unwrap_or_default())
            } else {
                None
            };
            self.db.update_chapter(
                rec.id,
                ChapterPatch {
                    telegraph_url: Some(Some(res.primary_url)),
                    telegraph_urls: tg_urls_json.map(Some),
                    status: Some("COMPLETED".to_string()),
                    ..Default::default()
                },
            )?;
            published_any = true;
        }

        let updated = if published_any {
            self.db.chapters(task.manga_id)?
        } else {
            records
        };
        let ch_refs: Vec<PublishChapterRef> = updated
            .iter()
            .filter_map(|r| {
                r.telegraph_url.as_ref().map(|u| PublishChapterRef {
                    ordinal: r.ordinal,
                    title: r.title.clone(),
                    telegraph_url: u.clone(),
                })
            })
            .collect();

        let mut manga_out = manga.clone();
        let db_index_url = self
            .db
            .get_manga(&manga.source, &manga.source_id)
            .ok()
            .flatten()
            .and_then(|m| m.index_url);
        if ch_refs.len() > 1 {
            if let Some(existing_idx) = db_index_url
                .as_deref()
                .filter(|u| ht_telegraph::is_valid_telegraph_url(u).is_some())
            {
                manga_out.index_url = Some(existing_idx.to_string());
            } else {
            let _ = self.db.update_task(
                task_id,
                TaskPatch {
                    progress: Some("正在生成全本目录页面".to_string()),
                    ..Default::default()
                },
            );
            let idx_links: Vec<IndexChapterLink> = ch_refs
                .iter()
                .map(|c| IndexChapterLink {
                    ordinal: c.ordinal,
                    title: c.title.clone(),
                    telegraph_url: c.telegraph_url.clone(),
                })
                .collect();
            let index_url = self
                .telegraph
                .create_index_page(
                    &manga.title,
                    &manga.authors,
                    &manga.tags,
                    &manga.source_id,
                    &idx_links,
                    &manga.source,
                )
                .await?;
            self.db.update_manga(
                task.manga_id,
                MangaPatch {
                    index_url: Some(Some(index_url.clone())),
                    ..Default::default()
                },
            )?;
            manga_out.index_url = Some(index_url);
            }
        }

        let delay = self.settings.telegraph_publish_delay.max(0.0);
        if delay > 0.0 {
            let _ = self.db.update_task(
                task_id,
                TaskPatch {
                    status: Some("PUBLISHING".to_string()),
                    phase: Some("publish".to_string()),
                    progress: Some(format!(
                        "已生成 Telegraph 页面，等待 {delay:.0}s 后发布到频道"
                    )),
                    ..Default::default()
                },
            );
            tokio::select! {
                _ = cancel.cancelled() => return Err(JobError::cancelled()),
                _ = tokio::time::sleep(Duration::from_secs_f64(delay)) => {}
            }
        }
        self.check_task(task_id, None)?;
        let _ = self.db.update_task(
            task_id,
            TaskPatch {
                status: Some("PUBLISHING".to_string()),
                phase: Some("publish".to_string()),
                progress: Some("正在发布到 Telegram 频道".to_string()),
                ..Default::default()
            },
        );

        let first_pages = updated
            .first()
            .and_then(|r| r.pages.as_deref())
            .and_then(|s| serde_json::from_str::<Vec<serde_json::Value>>(s).ok())
            .map(|a| a.len())
            .unwrap_or(0);
        let prewarm = if self.settings.instant_view_prewarm_delay > 0.0 {
            self.settings
                .instant_view_prewarm_delay
                .max(3.0 + first_pages as f64 * 0.12)
                .min(12.0)
        } else {
            0.0
        };
        let active_tags = self
            .db
            .get_channel_default_tags(&self.publisher.default_tags);
        let live_publisher = self.publisher.clone().with_default_tags(active_tags);
        let msg_id = live_publisher
            .publish(
                &manga_out,
                &ch_refs,
                Some(task.chat_id),
                Some(self.telegraph.http()),
                Some(prewarm),
            )
            .await?;
        self.db.update_task(
            task_id,
            TaskPatch {
                channel_message_id: Some(Some(msg_id)),
                progress: Some("已成功发布到频道".to_string()),
                ..Default::default()
            },
        )?;
        Ok(())
    }

    pub async fn run_master_publisher_loop(&self, cancel: CancellationToken) {
        while !cancel.is_cancelled() {
            self.touch_heartbeat();
            let task = match self.db.claim_publish_task() {
                Ok(Some(t)) => t,
                _ => {
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = tokio::time::sleep(Duration::from_millis(1500)) => {}
                    }
                    continue;
                }
            };
            let task_id = task.id.clone();
            let manga = match decode_manga(&task.snapshot) {
                Ok(m) => m,
                Err(e) => {
                    let _ = self.db.finish_task(
                        &task_id,
                        "FAILED",
                        Some("BAD_SNAPSHOT"),
                        Some(&e.to_string()),
                    );
                    continue;
                }
            };
            info!(task = %task_id, "master_publisher_started");
            match self.publish_manga_from_chapters(&task, &manga, &cancel).await {
                Ok(()) => {
                    for wait_ms in [0u64, 200, 600, 1500, 3000] {
                        if wait_ms > 0 {
                            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                        }
                        match self.db.finish_task(&task_id, "COMPLETED", None, None) {
                            Ok(()) => break,
                            Err(e) if e.retryable() && wait_ms < 3000 => {
                                warn!(task = %task_id, error = %e, "master_publisher_finish_retrying");
                            }
                            Err(e) => {
                                warn!(task = %task_id, error = %e, "master_publisher_finish_failed");
                                break;
                            }
                        }
                    }
                    self.syncer.sync_to_r2(&self.db).await;
                }
                Err(JobError::Cancelled) => {
                    let _ = self.db.finish_task(
                        &task_id,
                        "CANCELLED",
                        Some("CANCELLED"),
                        Some("任务已取消"),
                    );
                }
                Err(err) => {
                    let attempts = (task.attempts + 1) as u32;
                    if err.retryable() && attempts < self.settings.retry_max_attempts {
                        let jitter: f64 = rand::thread_rng().gen();
                        let delay = err
                            .delay()
                            .max((2f64.powi(attempts.min(10) as i32) + jitter).min(300.0));
                        let _ = self.db.update_task(
                            &task_id,
                            TaskPatch {
                                status: Some("RETRY_WAIT".to_string()),
                                phase: Some("publish".to_string()),
                                attempts: Some(attempts as i64),
                                next_at: Some(unix_now() + delay),
                                error_code: Some(Some(err.code().to_string())),
                                error: Some(Some(err.to_string())),
                                progress: Some(format!(
                                    "发布重试等待中 (第 {attempts}/{} 次): {err}",
                                    self.settings.retry_max_attempts
                                )),
                                ..Default::default()
                            },
                        );
                    } else {
                        let _ = self.db.finish_task(
                            &task_id,
                            "FAILED",
                            Some(err.code()),
                            Some(&err.to_string()),
                        );
                    }
                }
            }
        }
    }

    pub async fn run_lease_reaper_loop(&self, cancel: CancellationToken) {
        while !cancel.is_cancelled() {
            self.touch_heartbeat();
            if let Err(e) = self.db.reclaim_expired_leases() {
                debug!(error = %e, "lease_reaper_error");
            }
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_secs(15)) => {}
            }
        }
    }

    pub async fn run_shard_planner_loop(&self, cancel: CancellationToken) {
        let mut skip_until: HashMap<String, Instant> = HashMap::new();
        while !cancel.is_cancelled() {
            let shard_cfg = self.db.get_sharding_config(
                self.settings.experimental_shard_enabled,
                self.settings.experimental_shard_pages,
            );
            if shard_cfg.enabled {
                skip_until.retain(|_, until| *until > Instant::now());
                let excluded: Vec<String> = skip_until.keys().cloned().collect();
                if let Ok(Some(task)) = self.db.next_task_to_shard(&excluded) {
                    match self
                        .plan_single_task_shards(&task, shard_cfg.shard_pages, &cancel)
                        .await
                    {
                        Ok(count) if count > 0 => {
                            info!(task = %task.id, shards = count, "task_sharded");
                        }
                        Ok(_) => {
                            skip_until.insert(
                                task.id.clone(),
                                Instant::now() + Duration::from_secs(5),
                            );
                        }
                        Err(e) => {
                            if !e.retryable() {
                                warn!(task = %task.id, code = %e.code(), error = %e, "shard_plan_failed_permanently");
                                let _ = self.db.fail_unsharded_queued_task(
                                    &task.id,
                                    e.code(),
                                    &e.to_string(),
                                );
                            } else {
                                debug!(task = %task.id, error = %e, "shard_plan_skipped");
                                skip_until.insert(
                                    task.id.clone(),
                                    Instant::now() + Duration::from_secs(60),
                                );
                            }
                        }
                    }
                    continue;
                }
            }
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(300)) => {}
            }
        }
    }

    async fn plan_single_task_shards(
        &self,
        task: &TaskRow,
        shard_pages: usize,
        cancel: &CancellationToken,
    ) -> Result<usize, JobError> {
        let manga = decode_manga(&task.snapshot)
            .map_err(|e| JobError::job("BAD_SNAPSHOT", format!("解析任务快照失败: {e}"), false))?;
        let provider = self.provider_for(&manga.source)?;
        let records = self.db.chapters(task.manga_id)?;
        let matched: Vec<_> = records
            .into_iter()
            .filter(|r| manga.chapters.iter().any(|c| c.source_id == r.source_id))
            .collect();
        if matched.is_empty() {
            return Err(JobError::job("PAGE_LIMIT", "章节清单为空", false));
        }

        let policy = self.settings.image_policy();
        let mut plan_chapters = Vec::with_capacity(matched.len());
        for rec in &matched {
            if cancel.is_cancelled() {
                return Err(JobError::cancelled());
            }
            if rec
                .telegraph_url
                .as_deref()
                .is_some_and(|s| !s.is_empty())
            {
                continue;
            }
            let pages: Vec<Page> = if let Some(ref existing) = rec.pages {
                serde_json::from_str(existing).unwrap_or_default()
            } else {
                Vec::new()
            };
            let resolved = if !pages.is_empty() {
                pages
            } else {
                let fetched = provider.get_pages(&rec.source_id).await?;
                if fetched.is_empty() || fetched.len() > policy.max_chapter_pages {
                    return Err(JobError::job("PAGE_LIMIT", "章节为空或页数超出限制", false));
                }
                fetched
            };
            plan_chapters.push(ShardPlanChapter {
                chapter_id: rec.id,
                chapter_ordinal: rec.ordinal,
                pages: resolved,
            });
        }
        if plan_chapters.is_empty() {
            return Ok(0);
        }

        let online_nodes = self
            .db
            .count_online_capable_nodes(&manga.source, 90.0)
            .unwrap_or(1)
            .max(1);
        self.db
            .create_task_shards(&task.id, &plan_chapters, shard_pages, online_nodes)
    }

    async fn execute_local_shard(&self, bundle: ClaimedShardBundle, cancel: &CancellationToken) {
        let shard_id = bundle.shard.id.clone();
        let task_id = bundle.task.id.clone();
        let lease_token = bundle.shard.lease_token.clone().unwrap_or_default();
        *self.current_task_id.lock().await = Some(task_id.clone());
        let mut preserve_staging = false;

        let hb_cancel = cancel.child_token();
        let hb_ctx = self.clone();
        let hb_sid = shard_id.clone();
        let hb_tok = lease_token.clone();
        let hb_stop = hb_cancel.clone();
        let hb_handle = tokio::spawn(async move {
            let interval =
                Duration::from_secs(hb_ctx.settings.node_heartbeat_interval.max(5) as u64);
            let ttl = hb_ctx.settings.node_lease_seconds as f64;
            loop {
                tokio::select! {
                    _ = hb_stop.cancelled() => break,
                    _ = tokio::time::sleep(interval) => {
                        hb_ctx.touch_heartbeat();
                        match hb_ctx.db.renew_shard_lease(&hb_sid, "local", &hb_tok, ttl) {
                            Ok(res) if res.cancel_requested => {
                                hb_stop.cancel();
                                break;
                            }
                            Ok(_) => {}
                            Err(_) => {
                                hb_stop.cancel();
                                break;
                            }
                        }
                    }
                }
            }
        });

        let res = self.run_local_shard(&bundle, &lease_token, &hb_cancel).await;
        match res {
            Ok(page_urls) => {
                for wait_ms in [0u64, 200, 600, 1500, 3000] {
                    if wait_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                    }
                    match self
                        .db
                        .complete_shard(&shard_id, "local", &lease_token, &page_urls)
                    {
                        Ok(_) => break,
                        Err(e) if e.retryable() && wait_ms < 3000 => {
                            warn!(shard = %shard_id, error = %e, "complete_shard_retrying");
                        }
                        Err(e) => {
                            warn!(shard = %shard_id, error = %e, "complete_shard_failed");
                            break;
                        }
                    }
                }
            }
            Err(JobError::LeaseConflict(_)) | Err(JobError::LeaseLost(_)) => {
                warn!(shard = %shard_id, "local_shard_lease_lost");
            }
            Err(JobError::Cancelled) => {
                let _ = self.db.fail_shard_lease(
                    &shard_id,
                    "local",
                    &lease_token,
                    "CANCELLED",
                    "任务已取消",
                    false,
                    0.0,
                    true,
                    self.settings.retry_max_attempts,
                );
            }
            Err(err) => {
                let jitter: f64 = rand::thread_rng().gen();
                let delay = if err.retryable() {
                    preserve_staging = true;
                    err.delay().max(2.0 + jitter)
                } else {
                    0.0
                };
                let _ = self.db.fail_shard_lease(
                    &shard_id,
                    "local",
                    &lease_token,
                    err.code(),
                    &err.to_string(),
                    err.retryable(),
                    delay,
                    false,
                    self.settings.retry_max_attempts,
                );
            }
        }

        hb_cancel.cancel();
        let _ = hb_handle.await;
        *self.current_task_id.lock().await = None;
        if !preserve_staging {
            if let Ok(stage) = contained(&self.storage_root.join("staging"), &shard_id) {
                let _ = std::fs::remove_dir_all(stage);
            }
        }
    }

    async fn run_local_shard(
        &self,
        bundle: &ClaimedShardBundle,
        lease_token: &str,
        cancel_tok: &CancellationToken,
    ) -> Result<BTreeMap<u32, Vec<String>>, JobError> {
        let manga = decode_manga(&bundle.task.snapshot)
            .map_err(|e| JobError::job("BAD_SNAPSHOT", format!("解析任务快照失败: {e}"), false))?;
        let provider = self.provider_for(&manga.source)?;
        let pages: Vec<Page> = serde_json::from_str(&bundle.shard.pages)
            .map_err(|_| JobError::job("BAD_PAGES", "分片页清单无效", false))?;
        let stage_dir = contained(&self.storage_root.join("staging"), &bundle.shard.id)?;
        let _ = std::fs::create_dir_all(&stage_dir);
        let policy = self.settings.image_policy();
        let sem = Arc::new(Semaphore::new(policy.download_concurrency.max(1)));
        let mut join_set = tokio::task::JoinSet::new();
        let mut segs_map: HashMap<u32, usize> = HashMap::new();

        for page in &pages {
            if !staged_pages(&stage_dir, page.number).is_empty() {
                let segs_file = stage_dir.join(format!("{:06}.segs", page.number));
                if let Ok(raw) = std::fs::read_to_string(&segs_file) {
                    if let Ok(s) = raw.trim().parse::<usize>() {
                        if s > 1 {
                            segs_map.insert(page.number, s);
                        }
                    }
                }
                continue;
            }
            let sem = sem.clone();
            let p_clone = page.clone();
            let prov = provider.clone();
            let stage = stage_dir.clone();
            let max_b = policy.max_page_bytes;
            let max_px = policy.max_pixels;
            join_set.spawn(async move {
                let _permit = sem.acquire().await.map_err(|_| JobError::cancelled())?;
                let part = stage.join(format!("{:06}.part", p_clone.number));
                let segs = prov.download_page(&p_clone, &part, max_b).await?;
                let part_for_sniff = part.clone();
                let ext = match tokio::task::spawn_blocking(move || {
                    detect_image_ext(&part_for_sniff, max_b, max_px)
                })
                .await
                .map_err(|e| JobError::job("INTERNAL", format!("图片检测任务异常: {e}"), true))?
                {
                    Ok(e) => e,
                    Err(e) => {
                        let _ = tokio::fs::remove_file(&part).await;
                        return Err(e);
                    }
                };
                let segs_file = stage.join(format!("{:06}.segs", p_clone.number));
                if segs > 1 {
                    tokio::fs::write(&segs_file, segs.to_string())
                        .await
                        .map_err(|e| {
                            let _ = std::fs::remove_file(&part);
                            JobError::job(
                                "FILESYSTEM",
                                format!("写入反混淆元数据失败: {e}"),
                                true,
                            )
                        })?;
                }
                let final_path = stage.join(format!("{:06}{ext}", p_clone.number));
                tokio::fs::rename(&part, &final_path).await.map_err(|e| {
                    let _ = std::fs::remove_file(&part);
                    if segs > 1 {
                        let _ = std::fs::remove_file(&segs_file);
                    }
                    JobError::job("FILESYSTEM", format!("保存图片失败: {e}"), false)
                })?;
                Ok::<(u32, usize), JobError>((p_clone.number, segs))
            });
        }

        loop {
            let next = tokio::select! {
                _ = cancel_tok.cancelled() => {
                    join_set.abort_all();
                    while join_set.join_next().await.is_some() {}
                    return Err(JobError::cancelled());
                }
                joined = join_set.join_next() => joined,
            };
            let Some(joined) = next else {
                break;
            };
            let (pg, segs) = match joined {
                Ok(Ok(pair)) => pair,
                Ok(Err(e)) => {
                    join_set.abort_all();
                    while join_set.join_next().await.is_some() {}
                    return Err(e);
                }
                Err(e) => {
                    join_set.abort_all();
                    while join_set.join_next().await.is_some() {}
                    return Err(JobError::job("INTERNAL", format!("分片下载异常: {e}"), true));
                }
            };
            if segs > 1 {
                segs_map.insert(pg, segs);
            }
        }

        let storage_id = manga_storage_id(&manga.source, &manga.source_id);
        let version: String = lease_token
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .take(8)
            .collect();
        let version = if version.is_empty() {
            "v1".to_string()
        } else {
            version
        };
        let min_ordinal = manga.chapters.iter().map(|c| c.ordinal).min();
        let mut page_urls: BTreeMap<u32, Vec<String>> = BTreeMap::new();

        for page in &pages {
            self.touch_heartbeat();
            if cancel_tok.is_cancelled() {
                return Err(JobError::cancelled());
            }
            if self.has_low_disk() {
                return Err(JobError::disk_low());
            }
            let (_sh, t) = self
                .db
                .verify_shard_lease(&bundle.shard.id, "local", lease_token)
                .map_err(|e| JobError::lease_lost(e.to_string()))?;
            if t.cancel_requested {
                return Err(JobError::cancelled());
            }
            let candidates = staged_pages(&stage_dir, page.number);
            let Some(img_path) = candidates.into_iter().next() else {
                return Err(JobError::job(
                    "BAD_IMAGE",
                    format!("缺少分片图片 {}", page.number),
                    false,
                ));
            };
            let segs = segs_map.get(&page.number).copied().unwrap_or(0);
            let is_cover = min_ordinal == Some(bundle.shard.chapter_ordinal) && page.number == 1;
            let stem = format!("{:06}", page.number);
            let pol = policy.clone();
            let out_dir = stage_dir.clone();
            let upload_files = tokio::task::spawn_blocking(move || {
                optimize_and_slice_page(
                    &img_path,
                    &out_dir,
                    &stem,
                    &pol,
                    is_cover,
                    segs,
                    if segs > 1 {
                        Some(descramble_dynamic_image)
                    } else {
                        None
                    },
                )
            })
            .await
            .map_err(|e| JobError::job("INTERNAL", format!("图片处理线程失败: {e}"), false))??;
            let segs_file = stage_dir.join(format!("{:06}.segs", page.number));
            let _ = tokio::fs::remove_file(&segs_file).await;

            let total_slices = upload_files.len();
            let mut urls = Vec::with_capacity(total_slices);
            for (si, ufile) in upload_files.iter().enumerate() {
                let ext = ufile
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| format!(".{e}"))
                    .unwrap_or_else(|| ".jpg".to_string());
                let token = if total_slices == 1 {
                    format!("{:04}", page.number)
                } else {
                    format!("{:04}_{:02}", page.number, si + 1)
                };
                let s3_key = self
                    .telegraph
                    .s3
                    .as_ref()
                    .filter(|s| s.is_configured())
                    .and_then(|s3| {
                        s3.build_key(
                            &storage_id,
                            bundle.shard.chapter_ordinal,
                            &token,
                            &ext,
                            &version,
                        )
                        .ok()
                    });
                let url = self
                    .telegraph
                    .upload_image_with_meta(
                        ufile,
                        Some(&storage_id),
                        Some(bundle.shard.chapter_ordinal),
                        Some(&token),
                        Some(&version),
                        s3_key.as_deref(),
                    )
                    .await?;
                urls.push(url);
                let _ = std::fs::remove_file(ufile);
            }
            page_urls.insert(page.number, urls);
        }
        Ok(page_urls)
    }
}
