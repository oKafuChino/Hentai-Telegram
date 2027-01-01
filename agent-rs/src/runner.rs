use crate::client::MasterClient;
use crate::config::AgentConfig;
use crate::error::AgentError;
use crate::models::{ClaimResponse, CompleteChapterPayload, HeartbeatRequest, Page};
use crate::providers::command::CommandProvider;
use crate::providers::ehentai::EHentaiProvider;
use crate::providers::jmcomic::JmProvider;
use crate::providers::nhentai::NHentaiProvider;
use crate::providers::{detect_image_ext, SourceProvider};
use crate::telemetry::{collect_telemetry, disk_free_bytes};
use crate::upload::{upload_catbox, upload_presigned_s3};
use ht_media::optimize_and_slice_page;
use ht_providers::jmcomic::descramble_dynamic_image;
use reqwest::Client;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify, Semaphore};

struct HeartbeatState {
    sent_at: Instant,
    telemetry: serde_json::Value,
    can_claim: bool,
}

pub struct AgentRunner {
    cfg: AgentConfig,
    client: MasterClient,
    http: Client,
    providers: HashMap<String, Arc<SourceProvider>>,
    started: Instant,
    staging: PathBuf,
    hb_state: Mutex<Option<HeartbeatState>>,
}

impl AgentRunner {
    pub fn new(cfg: AgentConfig) -> Result<Self, String> {
        let timeout = Duration::from_secs(cfg.operation_timeout_secs);
        let http = Client::builder()
            .timeout(timeout)
            .connect_timeout(Duration::from_secs(15.min(cfg.operation_timeout_secs)))
            .pool_max_idle_per_host(4)
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(Arc::new(ht_providers::PublicIpResolver))
            .build()
            .map_err(|e| format!("初始化 HTTP 客户端失败: {e}"))?;

        let master_http = Client::builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .pool_max_idle_per_host(2)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("初始化 Master 客户端失败: {e}"))?;

        let client = MasterClient::new(&cfg.master_url, &cfg.worker_token, master_http);

        let mut providers: HashMap<String, Arc<SourceProvider>> = HashMap::new();
        for cap in &cfg.capabilities {
            match cap.as_str() {
                "nhentai" => {
                    providers.insert(
                        "nhentai".to_string(),
                        Arc::new(SourceProvider::NHentai(NHentaiProvider::new(
                            http.clone(),
                            cfg.max_chapter_pages,
                            cfg.nhentai_api_key.clone(),
                        ))),
                    );
                }
                "ehentai" => {
                    providers.insert(
                        "ehentai".to_string(),
                        Arc::new(SourceProvider::EHentai(EHentaiProvider::ehentai(
                            http.clone(),
                            cfg.max_chapter_pages,
                        ))),
                    );
                }
                "exhentai" => {
                    providers.insert(
                        "exhentai".to_string(),
                        Arc::new(SourceProvider::EHentai(EHentaiProvider::exhentai(
                            http.clone(),
                            cfg.max_chapter_pages,
                            &cfg.exhentai_cookie,
                        ))),
                    );
                }
                "jmcomic" => {
                    if let Some(cmd_raw) = &cfg.provider_command {
                        let bridge =
                            CommandProvider::from_command_str(cmd_raw, cfg.operation_timeout_secs)?;
                        providers.insert(
                            "jmcomic".to_string(),
                            Arc::new(SourceProvider::Command(bridge)),
                        );
                    } else {
                        providers.insert(
                            "jmcomic".to_string(),
                            Arc::new(SourceProvider::JmComic(JmProvider::new(
                                http.clone(),
                                cfg.max_chapter_pages,
                                cfg.jm_api_domains.clone(),
                            ))),
                        );
                    }
                }
                _ => {}
            }
        }

        let staging = cfg.storage_root.join("staging");
        if staging.exists() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        std::fs::create_dir_all(&staging)
            .map_err(|e| format!("无法创建临时缓存目录 {}: {e}", staging.display()))?;

        Ok(Self {
            cfg,
            client,
            http,
            providers,
            started: Instant::now(),
            staging,
            hb_state: Mutex::new(None),
        })
    }

    fn effective_capabilities(&self) -> Vec<String> {
        let mut caps: Vec<String> = self.providers.keys().cloned().collect();
        caps.sort();
        caps
    }

    fn is_disk_low(&self) -> bool {
        if !self.cfg.disk_space_check_enabled {
            return false;
        }
        let min_bytes = self
            .cfg
            .min_free_space_gb
            .saturating_mul(1024 * 1024 * 1024);
        disk_free_bytes(&self.cfg.storage_root)
            .map(|free| free < min_bytes)
            .unwrap_or(false)
    }

    pub async fn run(&self) {
        let caps = self.effective_capabilities();
        eprintln!(
            "{{\"level\":\"INFO\",\"event\":\"rust_agent_started\",\"master\":\"{}\",\"sources\":{:?}}}",
            self.cfg.master_url, caps
        );

        let shutdown_flag = Arc::new(AtomicBool::new(false));
        let shutdown_notify = Arc::new(Notify::new());
        let sf = shutdown_flag.clone();
        let sn = shutdown_notify.clone();
        tokio::spawn(async move {
            #[cfg(unix)]
            {
                use tokio::signal::unix::{signal, SignalKind};
                if let Ok(mut term) = signal(SignalKind::terminate()) {
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {}
                        _ = term.recv() => {}
                    }
                    sf.store(true, Ordering::SeqCst);
                    sn.notify_waiters();
                    return;
                }
            }
            let _ = tokio::signal::ctrl_c().await;
            sf.store(true, Ordering::SeqCst);
            sn.notify_waiters();
        });

        loop {
            if shutdown_flag.load(Ordering::SeqCst) {
                eprintln!("{{\"level\":\"INFO\",\"event\":\"rust_agent_shutdown\"}}");
                break;
            }
            let did_work = self.run_once(&shutdown_flag).await;
            if shutdown_flag.load(Ordering::SeqCst) {
                eprintln!("{{\"level\":\"INFO\",\"event\":\"rust_agent_shutdown\"}}");
                break;
            }
            if !did_work {
                tokio::select! {
                    _ = shutdown_notify.notified() => {
                        eprintln!("{{\"level\":\"INFO\",\"event\":\"rust_agent_shutdown\"}}");
                        break;
                    }
                    _ = tokio::time::sleep(Duration::from_secs(self.cfg.poll_interval_secs)) => {}
                }
            }
        }
    }

    pub async fn run_once(&self, shutdown: &Arc<AtomicBool>) -> bool {
        let caps = self.effective_capabilities();
        if caps.is_empty() {
            return false;
        }

        let hb_interval = Duration::from_secs(self.cfg.heartbeat_interval_secs.clamp(5, 60));
        let (can_claim, telemetry) = {
            let cached = self.hb_state.lock().await;
            match &*cached {
                Some(st) if st.sent_at.elapsed() < hb_interval => {
                    (Some(st.can_claim), Some(st.telemetry.clone()))
                }
                _ => (None, None),
            }
        };

        let (can_claim, telemetry) = if let (Some(ok), Some(tel)) = (can_claim, telemetry) {
            (ok, tel)
        } else {
            let tel = collect_telemetry(
                self.started,
                &self.cfg.storage_root,
                self.cfg.download_concurrency,
            );
            let low_disk = self.is_disk_low();
            let hb_req = HeartbeatRequest {
                status: if low_disk {
                    "DEGRADED".to_string()
                } else {
                    "ONLINE".to_string()
                },
                capabilities: caps.clone(),
                meta: tel.clone(),
                last_error: if low_disk {
                    Some("本地磁盘空间不足".to_string())
                } else {
                    Some(String::new())
                },
                active_task_id: None,
            };

            let hb = match self.client.heartbeat(&hb_req).await {
                Ok(res) => res,
                Err(err) => {
                    let log = serde_json::json!({
                        "level": "WARNING",
                        "event": "heartbeat_failed",
                        "error": err.to_string(),
                    });
                    eprintln!("{log}");
                    return false;
                }
            };
            let ok = !low_disk && !hb.drain_requested && hb.enabled;
            *self.hb_state.lock().await = Some(HeartbeatState {
                sent_at: Instant::now(),
                telemetry: tel.clone(),
                can_claim: ok,
            });
            (ok, tel)
        };

        if !can_claim || self.is_disk_low() {
            return false;
        }

        let claimed = match self.client.claim_task(&caps, &telemetry).await {
            Ok(Some(c)) => c,
            Ok(None) => return false,
            Err(err) => {
                let log = serde_json::json!({
                    "level": "WARNING",
                    "event": "claim_failed",
                    "error": err.to_string(),
                });
                eprintln!("{log}");
                return false;
            }
        };

        self.execute_claimed(claimed, shutdown).await;
        // Force a fresh heartbeat on the next tick so Master sees idle state promptly.
        *self.hb_state.lock().await = None;
        true
    }

    async fn execute_claimed(&self, claimed: ClaimResponse, shutdown: &Arc<AtomicBool>) {
        let task_id = claimed.task.id.clone();
        let lease_token = claimed.task.lease_token.clone();
        let shard_id = claimed.shard.as_ref().map(|s| s.id.clone());
        let valid_id = |s: &str| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        };
        if !valid_id(&task_id) || shard_id.as_deref().is_some_and(|sid| !valid_id(sid)) {
            let log = serde_json::json!({
                "level": "WARNING",
                "event": "invalid_task_id_rejected",
                "task_len": task_id.len(),
            });
            eprintln!("{log}");
            return;
        }
        let stage_name = shard_id.as_deref().unwrap_or(task_id.as_str());
        let task_stage = self.staging.join(stage_name);
        let _ = tokio::fs::create_dir_all(&task_stage).await;

        let cancel_flag = Arc::new(AtomicBool::new(false));
        let lease_lost_flag = Arc::new(AtomicBool::new(false));
        let hb_interval = Duration::from_secs(claimed.heartbeat_interval.max(5));

        let keepalive_client = self.client.clone();
        let keepalive_tid = task_id.clone();
        let keepalive_tok = lease_token.clone();
        let keepalive_sid = shard_id.clone();
        let keepalive_cancel = cancel_flag.clone();
        let keepalive_lost = lease_lost_flag.clone();
        let keepalive = tokio::spawn(async move {
            let mut failures = 0u32;
            loop {
                tokio::time::sleep(hb_interval).await;
                match keepalive_client
                    .report_progress(
                        &keepalive_tid,
                        &keepalive_tok,
                        keepalive_sid.as_deref(),
                        None,
                        None,
                        None,
                    )
                    .await
                {
                    Ok(res) => {
                        failures = 0;
                        if res.cancel_requested {
                            keepalive_cancel.store(true, Ordering::SeqCst);
                            break;
                        }
                    }
                    Err(AgentError::LeaseLost(_)) => {
                        keepalive_lost.store(true, Ordering::SeqCst);
                        break;
                    }
                    Err(_) => {
                        failures += 1;
                        if failures >= 3 {
                            keepalive_lost.store(true, Ordering::SeqCst);
                            break;
                        }
                    }
                }
            }
        });

        let result = self
            .process_book(&claimed, &task_stage, &cancel_flag, &lease_lost_flag, shutdown)
            .await;

        keepalive.abort();
        let _ = keepalive.await;
        let _ = tokio::fs::remove_dir_all(&task_stage).await;

        match result {
            Ok((chapters_payload, shard_page_urls)) => {
                let mut last_err = None;
                for attempt in 0..4u32 {
                    if attempt > 0 {
                        tokio::time::sleep(Duration::from_secs(1 + attempt as u64)).await;
                    }
                    let finish_res = if let Some(sid) = shard_id.as_deref() {
                        self.client
                            .complete_shard(&task_id, sid, &lease_token, &shard_page_urls)
                            .await
                    } else {
                        self.client
                            .complete_task(&task_id, &lease_token, &chapters_payload)
                            .await
                    };
                    match finish_res {
                        Ok(()) => {
                            last_err = None;
                            break;
                        }
                        Err(err) => {
                            let retryable = !matches!(err, AgentError::LeaseLost(_))
                                && err.retryable();
                            last_err = Some(err);
                            if !retryable {
                                break;
                            }
                        }
                    }
                }
                if let Some(err) = last_err {
                    let log = serde_json::json!({
                        "level": "WARNING",
                        "event": "complete_failed",
                        "task": task_id,
                        "shard": shard_id,
                        "error": err.to_string(),
                    });
                    eprintln!("{log}");
                }
            }
            Err(AgentError::LeaseLost(msg)) => {
                let log = serde_json::json!({
                    "level": "WARNING",
                    "event": "lease_lost",
                    "task": task_id,
                    "shard": shard_id,
                    "error": msg,
                });
                eprintln!("{log}");
            }
            Err(AgentError::Cancelled) => {
                let _ = self
                    .client
                    .fail_task(
                        &task_id,
                        &lease_token,
                        shard_id.as_deref(),
                        "CANCELLED",
                        "任务已取消",
                        false,
                        0.0,
                        true,
                    )
                    .await;
            }
            Err(err) => {
                let is_shutdown = err.code() == "AGENT_SHUTDOWN";
                let delay = if is_shutdown { 1.0 } else { err.delay() };
                let _ = self
                    .client
                    .fail_task(
                        &task_id,
                        &lease_token,
                        shard_id.as_deref(),
                        err.code(),
                        &err.to_string(),
                        err.retryable(),
                        delay,
                        false,
                    )
                    .await;
            }
        }
    }

    fn check_guards(
        &self,
        cancel: &AtomicBool,
        lost: &AtomicBool,
        shutdown: &AtomicBool,
    ) -> Result<(), AgentError> {
        if shutdown.load(Ordering::SeqCst) {
            return Err(AgentError::job(
                "AGENT_SHUTDOWN",
                "节点正在关闭，任务重新排队",
                true,
            ));
        }
        if cancel.load(Ordering::SeqCst) {
            return Err(AgentError::Cancelled);
        }
        if lost.load(Ordering::SeqCst) {
            return Err(AgentError::LeaseLost("任务租约已失效".to_string()));
        }
        if self.is_disk_low() {
            return Err(AgentError::DiskLow);
        }
        Ok(())
    }

    async fn process_book(
        &self,
        claimed: &ClaimResponse,
        task_stage: &Path,
        cancel: &Arc<AtomicBool>,
        lost: &Arc<AtomicBool>,
        shutdown: &Arc<AtomicBool>,
    ) -> Result<(Vec<CompleteChapterPayload>, BTreeMap<u32, Vec<String>>), AgentError> {
        let task_id = &claimed.task.id;
        let lease_token = &claimed.task.lease_token;
        let shard_id = claimed.shard.as_ref().map(|s| s.id.as_str());
        let is_shard = claimed.shard.is_some();
        let source = claimed.task.snapshot.source.as_str();
        let policy = &claimed.policy;
        let storage_mode = claimed.storage.mode.as_str();
        let compress_on_master = claimed.compress_on_master;
        let fallback_upload_url = claimed
            .storage
            .upload_url
            .as_deref()
            .unwrap_or(&self.cfg.telegraph_upload_url);

        let provider = self.providers.get(source).ok_or_else(|| {
            AgentError::job(
                format!("{}_CONFIG", source.to_ascii_uppercase()),
                format!("Rust 节点未启用图源 {source}"),
                true,
            )
        })?;

        let total_chapters = claimed.chapters.len();
        let mut completed_payloads: Vec<CompleteChapterPayload> =
            Vec::with_capacity(total_chapters);
        let mut shard_page_urls: BTreeMap<u32, Vec<String>> = BTreeMap::new();
        let mut last_progress_at = Instant::now() - Duration::from_secs(10);

        let min_ordinal = claimed
            .task
            .snapshot
            .chapters
            .iter()
            .map(|c| c.ordinal)
            .min();
        for (ch_idx, chapter) in claimed.chapters.iter().enumerate() {
            self.check_guards(cancel, lost, shutdown)?;

            // Skip already published chapters
            if chapter
                .telegraph_url
                .as_deref()
                .is_some_and(|u| !u.is_empty())
            {
                continue;
            }
            // Skip chapters already uploaded in a previous checkpoint
            if let Some(existing_urls) = &chapter.image_urls {
                if !existing_urls.is_empty() {
                    completed_payloads.push(CompleteChapterPayload {
                        chapter_id: chapter.id,
                        pages: chapter.pages.clone().unwrap_or_default(),
                        image_urls: existing_urls.clone(),
                    });
                    continue;
                }
            }

            let pages: Vec<Page> = match &chapter.pages {
                Some(existing) if !existing.is_empty() => existing.clone(),
                _ => {
                    let msg = format!(
                        "章节 {}/{total_chapters}: 正在获取分页信息",
                        chapter.ordinal
                    );
                    let p_res = self
                        .client
                        .report_progress(
                            task_id,
                            lease_token,
                            shard_id,
                            Some("DOWNLOADING"),
                            Some("download"),
                            Some(&msg),
                        )
                        .await;
                    match p_res {
                        Ok(r) if r.cancel_requested => {
                            cancel.store(true, Ordering::SeqCst);
                            return Err(AgentError::Cancelled);
                        }
                        Ok(_) => {}
                        Err(AgentError::LeaseLost(e)) => return Err(AgentError::LeaseLost(e)),
                        Err(e) if e.retryable() => {
                            eprintln!(
                                "{}",
                                serde_json::json!({
                                    "level": "WARNING",
                                    "event": "report_progress_transient_error",
                                    "error": e.to_string(),
                                })
                            );
                        }
                        Err(e) => return Err(e),
                    }
                    let fetched = provider.get_pages(&chapter.source_id).await?;
                    if fetched.is_empty() || fetched.len() > policy.max_chapter_pages {
                        return Err(AgentError::job(
                            "PAGE_LIMIT",
                            "章节为空或页数超出限制",
                            false,
                        ));
                    }
                    if !is_shard {
                        let cp = self
                            .client
                            .checkpoint_chapter(
                                task_id,
                                chapter.id,
                                lease_token,
                                Some(&fetched),
                                None,
                            )
                            .await?;
                        if cp.cancel_requested {
                            cancel.store(true, Ordering::SeqCst);
                            return Err(AgentError::Cancelled);
                        }
                    }
                    fetched
                }
            };

            let chapter_stage = task_stage.join(chapter.id.to_string());
            tokio::fs::create_dir_all(&chapter_stage)
                .await
                .map_err(|e| {
                    AgentError::job("FILESYSTEM", format!("创建章节缓存目录失败: {e}"), false)
                })?;

            let msg = if let Some(sh) = claimed.shard.as_ref() {
                format!(
                    "分片 {}/{} (第{}话 P{}-{}): 正在下载图片 (0/{})",
                    sh.shard_index + 1,
                    sh.total_shards,
                    sh.chapter_ordinal,
                    sh.start_page,
                    sh.end_page,
                    pages.len()
                )
            } else {
                format!(
                    "章节 {}/{total_chapters}: 正在下载图片 (0/{})",
                    chapter.ordinal,
                    pages.len()
                )
            };
            match self
                .client
                .report_progress(
                    task_id,
                    lease_token,
                    shard_id,
                    Some("DOWNLOADING"),
                    Some("download"),
                    Some(&msg),
                )
                .await
            {
                Ok(r) if r.cancel_requested => {
                    cancel.store(true, Ordering::SeqCst);
                    return Err(AgentError::Cancelled);
                }
                Ok(_) => {}
                Err(AgentError::LeaseLost(e)) => return Err(AgentError::LeaseLost(e)),
                Err(e) if e.retryable() => {
                    eprintln!(
                        "{}",
                        serde_json::json!({
                            "level": "WARNING",
                            "event": "report_progress_transient_error",
                            "error": e.to_string(),
                        })
                    );
                }
                Err(e) => return Err(e),
            }

            // Download chapter pages concurrently with bounded Semaphore
            let sem = Arc::new(Semaphore::new(self.cfg.download_concurrency));
            let mut join_set = tokio::task::JoinSet::new();
            for page in pages.clone() {
                let sem = sem.clone();
                let prov = provider.clone();
                let stage = chapter_stage.clone();
                let max_bytes = policy.max_page_bytes;
                let max_pixels = policy.max_pixels;
                let cancel_c = cancel.clone();
                let lost_c = lost.clone();
                join_set.spawn(async move {
                    let _permit = sem
                        .acquire_owned()
                        .await
                        .map_err(|_| AgentError::Cancelled)?;
                    if cancel_c.load(Ordering::SeqCst) {
                        return Err(AgentError::Cancelled);
                    }
                    if lost_c.load(Ordering::SeqCst) {
                        return Err(AgentError::LeaseLost("任务租约已失效".to_string()));
                    }
                    let partial = stage.join(format!("{:06}.part", page.number));
                    let segments = match prov.download_page(&page, &partial, max_bytes).await {
                        Ok(segs) => segs,
                        Err(e) => {
                            let _ = tokio::fs::remove_file(&partial).await;
                            return Err(e);
                        }
                    };
                    let ext = if compress_on_master {
                        // Perform only a 16-byte magic-header check locally (zero image decode)
                        // so HTML block pages still trigger CDN failover before Master offload.
                        match tokio::fs::metadata(&partial).await {
                            Ok(m) if m.len() > 0 && m.len() <= max_bytes => {
                                let partial_for_sniff = partial.clone();
                                match tokio::task::spawn_blocking(move || {
                                    ht_media::sniff_image_magic(&partial_for_sniff)
                                })
                                .await
                                .map_err(|e| {
                                    AgentError::job(
                                        "INTERNAL",
                                        format!("图片头检测任务异常: {e}"),
                                        true,
                                    )
                                })? {
                                    Ok(_) => ".raw",
                                    Err(e) => {
                                        let _ = tokio::fs::remove_file(&partial).await;
                                        return Err(AgentError::job(
                                            "BAD_IMAGE",
                                            e.to_string(),
                                            true,
                                        ));
                                    }
                                }
                            }
                            _ => {
                                let _ = tokio::fs::remove_file(&partial).await;
                                return Err(AgentError::job(
                                    "SIZE_LIMIT",
                                    "图片大小无效或超出限制",
                                    false,
                                ));
                            }
                        }
                    } else {
                        let partial_for_sniff = partial.clone();
                        match tokio::task::spawn_blocking(move || {
                            detect_image_ext(&partial_for_sniff, max_bytes, max_pixels)
                        })
                        .await
                        .map_err(|e| {
                            AgentError::job("INTERNAL", format!("图片检测任务异常: {e}"), false)
                        })? {
                            Ok(ext) => ext,
                            Err(e) => {
                                let _ = tokio::fs::remove_file(&partial).await;
                                return Err(e);
                            }
                        }
                    };
                    let final_path = stage.join(format!("{:06}{ext}", page.number));
                    tokio::fs::rename(&partial, &final_path)
                        .await
                        .map_err(|e| {
                            AgentError::job("FILESYSTEM", format!("保存图片失败: {e}"), false)
                        })?;
                    Ok::<(u32, usize), AgentError>((page.number, segments))
                });
            }

            let mut page_segments: HashMap<u32, usize> = HashMap::new();
            while let Some(res) = join_set.join_next().await {
                match res {
                    Ok(Ok((page_num, segs))) => {
                        if segs > 1 {
                            page_segments.insert(page_num, segs);
                        }
                    }
                    Ok(Err(e)) => {
                        join_set.abort_all();
                        while join_set.join_next().await.is_some() {}
                        let _ = tokio::fs::remove_dir_all(&chapter_stage).await;
                        return Err(e);
                    }
                    Err(e) => {
                        join_set.abort_all();
                        while join_set.join_next().await.is_some() {}
                        let _ = tokio::fs::remove_dir_all(&chapter_stage).await;
                        return Err(AgentError::job(
                            "INTERNAL",
                            format!("下载任务异常: {e}"),
                            true,
                        ));
                    }
                }
            }

            // Optimize & upload chapter pages (sequentially when threads == 1 or offloading
            // to Master; bounded parallel JoinSet when worker compresses with threads > 1).
            let mut image_urls: Vec<String> = Vec::with_capacity(pages.len());
            let total_pages = pages.len();
            let compress_threads = claimed.compress_threads.clamp(1, 16);
            if !compress_on_master && compress_threads > 1 {
                let comp_sem = Arc::new(Semaphore::new(compress_threads));
                let mut comp_set = tokio::task::JoinSet::new();
                for page in &pages {
                    let img_path = find_staged_page(&chapter_stage, page.number).ok_or_else(|| {
                        AgentError::job("BAD_IMAGE", format!("缺少图片 {}", page.number), false)
                    })?;
                    let is_first_image = if is_shard {
                        min_ordinal.unwrap_or(1) == chapter.ordinal && page.number == 1
                    } else {
                        ch_idx == 0 && page.number == 1
                    };
                    let descramble_segments = page_segments.remove(&page.number).unwrap_or(0);
                    let page_num = page.number;
                    let chapter_id = chapter.id;
                    let chapter_ordinal = chapter.ordinal;
                    let sem_c = comp_sem.clone();
                    let policy_clone = policy.clone();
                    let client_c = self.client.clone();
                    let http_c = self.http.clone();
                    let task_id_c = task_id.clone();
                    let lease_tok_c = lease_token.clone();
                    let shard_id_c = shard_id.map(str::to_string);
                    let upload_to_master = claimed.upload_to_master;
                    let storage_mode_c = storage_mode.to_string();
                    let fallback_url_c = fallback_upload_url.to_string();
                    let catbox_hash_c = self.cfg.catbox_userhash.clone();
                    let cancel_c = cancel.clone();
                    let lost_c = lost.clone();

                    comp_set.spawn(async move {
                        let _permit = sem_c
                            .acquire_owned()
                            .await
                            .map_err(|_| AgentError::Cancelled)?;
                        if cancel_c.load(Ordering::SeqCst) {
                            return Err(AgentError::Cancelled);
                        }
                        if lost_c.load(Ordering::SeqCst) {
                            return Err(AgentError::LeaseLost("任务租约已失效".to_string()));
                        }
                        let stem = img_path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("page")
                            .to_string();
                        let out_dir = img_path
                            .parent()
                            .map(Path::to_path_buf)
                            .unwrap_or_else(|| PathBuf::from("."));
                        let upload_files = tokio::task::spawn_blocking(move || {
                            optimize_and_slice_page(
                                &img_path,
                                &out_dir,
                                &stem,
                                &policy_clone,
                                is_first_image,
                                descramble_segments,
                                if descramble_segments > 0 {
                                    Some(descramble_dynamic_image)
                                } else {
                                    None
                                },
                            )
                        })
                        .await
                        .map_err(|e| {
                            AgentError::job("INTERNAL", format!("图片处理失败: {e}"), false)
                        })??;

                        let total_slices = upload_files.len();
                        let mut page_urls = Vec::with_capacity(total_slices);
                        for (slice_idx, upload_file) in upload_files.iter().enumerate() {
                            if upload_to_master {
                                let urls = client_c
                                    .upload_compressed_page(
                                        &http_c,
                                        &task_id_c,
                                        chapter_id,
                                        page_num,
                                        &lease_tok_c,
                                        shard_id_c.as_deref(),
                                        (slice_idx + 1) as u32,
                                        total_slices as u32,
                                        upload_file,
                                        &cancel_c,
                                        &lost_c,
                                    )
                                    .await?;
                                page_urls.extend(urls);
                            } else {
                                let page_token = if total_slices == 1 {
                                    format!("{page_num:04}")
                                } else {
                                    format!("{:04}_{:02}", page_num, slice_idx + 1)
                                };
                                let url = if storage_mode_c == "presigned_s3" {
                                    upload_presigned_s3(
                                        &client_c,
                                        &http_c,
                                        &task_id_c,
                                        &lease_tok_c,
                                        shard_id_c.as_deref(),
                                        upload_file,
                                        chapter_ordinal,
                                        &page_token,
                                    )
                                    .await?
                                } else {
                                    let safe_userhash = url::Url::parse(&fallback_url_c)
                                        .ok()
                                        .filter(|u| {
                                            u.scheme() == "https"
                                                && u.host_str().is_some_and(|h| {
                                                    h == "catbox.moe"
                                                        || h.ends_with(".catbox.moe")
                                                })
                                        })
                                        .map(|_| catbox_hash_c.as_str())
                                        .unwrap_or("");
                                    upload_catbox(&http_c, &fallback_url_c, safe_userhash, upload_file)
                                        .await?
                                };
                                page_urls.push(url);
                            }
                            let _ = tokio::fs::remove_file(upload_file).await;
                        }
                        Ok::<(u32, Vec<String>), AgentError>((page_num, page_urls))
                    });
                }

                let mut results_by_page: BTreeMap<u32, Vec<String>> = BTreeMap::new();
                let mut done_pages = 0usize;
                while let Some(res) = comp_set.join_next().await {
                    match res {
                        Ok(Ok((pnum, purls))) => {
                            done_pages += 1;
                            results_by_page.insert(pnum, purls);
                            if last_progress_at.elapsed() >= Duration::from_secs(2)
                                || done_pages == total_pages
                            {
                                last_progress_at = Instant::now();
                                let msg = if let Some(sh) = claimed.shard.as_ref() {
                                    format!(
                                        "分片 {}/{} (第{}话 P{}-{}): 正在压缩并上传 ({done_pages}/{total_pages})",
                                        sh.shard_index + 1,
                                        sh.total_shards,
                                        sh.chapter_ordinal,
                                        sh.start_page,
                                        sh.end_page,
                                    )
                                } else {
                                    format!(
                                        "章节 {}/{total_chapters}: 正在压缩并上传 ({done_pages}/{total_pages})",
                                        chapter.ordinal
                                    )
                                };
                                let p_res = self
                                    .client
                                    .report_progress(
                                        task_id,
                                        lease_token,
                                        shard_id,
                                        Some("UPLOADING"),
                                        Some("upload"),
                                        Some(&msg),
                                    )
                                    .await;
                                match p_res {
                                    Ok(r) if r.cancel_requested => {
                                        cancel.store(true, Ordering::SeqCst);
                                        comp_set.abort_all();
                                        while comp_set.join_next().await.is_some() {}
                                        return Err(AgentError::Cancelled);
                                    }
                                    Ok(_) => {}
                                    Err(AgentError::LeaseLost(e)) => {
                                        comp_set.abort_all();
                                        while comp_set.join_next().await.is_some() {}
                                        return Err(AgentError::LeaseLost(e));
                                    }
                                    Err(e) if e.retryable() => {
                                        eprintln!(
                                            "{}",
                                            serde_json::json!({
                                                "level": "WARNING",
                                                "event": "report_progress_transient_error",
                                                "error": e.to_string(),
                                            })
                                        );
                                    }
                                    Err(e) => {
                                        comp_set.abort_all();
                                        while comp_set.join_next().await.is_some() {}
                                        return Err(e);
                                    }
                                }
                            }
                        }
                        Ok(Err(e)) => {
                            comp_set.abort_all();
                            while comp_set.join_next().await.is_some() {}
                            return Err(e);
                        }
                        Err(e) => {
                            comp_set.abort_all();
                            while comp_set.join_next().await.is_some() {}
                            return Err(AgentError::job(
                                "INTERNAL",
                                format!("压缩上传任务异常: {e}"),
                                true,
                            ));
                        }
                    }
                }
                for page in &pages {
                    let purls = results_by_page.remove(&page.number).ok_or_else(|| {
                        AgentError::job(
                            "BAD_IMAGE",
                            format!("缺少图片上传结果 {}", page.number),
                            false,
                        )
                    })?;
                    if is_shard {
                        shard_page_urls.insert(page.number, purls.clone());
                    }
                    image_urls.extend(purls);
                }
            } else {
            for (page_idx, page) in pages.iter().enumerate() {
                self.check_guards(cancel, lost, shutdown)?;
                let img_path = find_staged_page(&chapter_stage, page.number).ok_or_else(|| {
                    AgentError::job("BAD_IMAGE", format!("缺少图片 {}", page.number), false)
                })?;

                let is_first_image = if is_shard {
                    min_ordinal.unwrap_or(1) == chapter.ordinal && page.number == 1
                } else {
                    ch_idx == 0 && page.number == 1
                };
                let descramble_segments = page_segments.remove(&page.number).unwrap_or(0);
                let mut page_uploaded_urls: Vec<String> = Vec::new();
                if compress_on_master {
                    let urls = self
                        .client
                        .upload_raw_page(
                            &self.http,
                            task_id,
                            chapter.id,
                            page.number,
                            lease_token,
                            shard_id,
                            chapter.ordinal,
                            is_first_image,
                            descramble_segments,
                            &img_path,
                            cancel,
                            lost,
                        )
                        .await?;
                    if is_shard {
                        page_uploaded_urls.extend(urls.iter().cloned());
                    }
                    image_urls.extend(urls);
                    let _ = tokio::fs::remove_file(&img_path).await;
                } else {
                    let policy_clone = policy.clone();
                    let stem = img_path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("page")
                        .to_string();
                    let out_dir = img_path
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| PathBuf::from("."));
                    let upload_files = tokio::task::spawn_blocking(move || {
                        optimize_and_slice_page(
                            &img_path,
                            &out_dir,
                            &stem,
                            &policy_clone,
                            is_first_image,
                            descramble_segments,
                            if descramble_segments > 0 {
                                Some(descramble_dynamic_image)
                            } else {
                                None
                            },
                        )
                    })
                    .await
                    .map_err(|e| AgentError::job("INTERNAL", format!("图片处理失败: {e}"), false))??;

                    let total_slices = upload_files.len();
                    for (slice_idx, upload_file) in upload_files.iter().enumerate() {
                        if claimed.upload_to_master {
                            let urls = self
                                .client
                                .upload_compressed_page(
                                    &self.http,
                                    task_id,
                                    chapter.id,
                                    page.number,
                                    lease_token,
                                    shard_id,
                                    (slice_idx + 1) as u32,
                                    total_slices as u32,
                                    upload_file,
                                    cancel,
                                    lost,
                                )
                                .await?;
                            if is_shard {
                                page_uploaded_urls.extend(urls.iter().cloned());
                            }
                            image_urls.extend(urls);
                        } else {
                            let page_token = if total_slices == 1 {
                                format!("{:04}", page.number)
                            } else {
                                format!("{:04}_{:02}", page.number, slice_idx + 1)
                            };
                            let url = if storage_mode == "presigned_s3" {
                                upload_presigned_s3(
                                    &self.client,
                                    &self.http,
                                    task_id,
                                    lease_token,
                                    shard_id,
                                    upload_file,
                                    chapter.ordinal,
                                    &page_token,
                                )
                                .await?
                            } else {
                                let safe_userhash = url::Url::parse(fallback_upload_url)
                                    .ok()
                                    .filter(|u| {
                                        u.scheme() == "https"
                                            && u.host_str().is_some_and(|h| {
                                                h == "catbox.moe" || h.ends_with(".catbox.moe")
                                            })
                                    })
                                    .map(|_| self.cfg.catbox_userhash.as_str())
                                    .unwrap_or("");
                                upload_catbox(
                                    &self.http,
                                    fallback_upload_url,
                                    safe_userhash,
                                    upload_file,
                                )
                                .await?
                            };
                            if is_shard {
                                page_uploaded_urls.push(url.clone());
                            }
                            image_urls.push(url);
                        }
                        let _ = tokio::fs::remove_file(upload_file).await;
                    }
                }
                if is_shard {
                    shard_page_urls.insert(page.number, page_uploaded_urls);
                }

                let done_pages = page_idx + 1;
                if last_progress_at.elapsed() >= Duration::from_secs(2)
                    || done_pages == total_pages
                {
                    last_progress_at = Instant::now();
                    let msg = if let Some(sh) = claimed.shard.as_ref() {
                        format!(
                            "分片 {}/{} (第{}话 P{}-{}): 正在上传图片 ({done_pages}/{total_pages})",
                            sh.shard_index + 1,
                            sh.total_shards,
                            sh.chapter_ordinal,
                            sh.start_page,
                            sh.end_page,
                        )
                    } else {
                        format!(
                            "章节 {}/{total_chapters}: 正在上传图片 ({done_pages}/{total_pages})",
                            chapter.ordinal
                        )
                    };
                    match self
                        .client
                        .report_progress(
                            task_id,
                            lease_token,
                            shard_id,
                            Some("UPLOADING"),
                            Some("upload"),
                            Some(&msg),
                        )
                        .await
                    {
                        Ok(r) if r.cancel_requested => {
                            cancel.store(true, Ordering::SeqCst);
                            return Err(AgentError::Cancelled);
                        }
                        Ok(_) => {}
                        Err(AgentError::LeaseLost(e)) => return Err(AgentError::LeaseLost(e)),
                        Err(e) if e.retryable() => {
                            eprintln!(
                                "{}",
                                serde_json::json!({
                                    "level": "WARNING",
                                    "event": "report_progress_transient_error",
                                    "error": e.to_string(),
                                })
                            );
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
            }

            if !is_shard {
                let cp = self
                    .client
                    .checkpoint_chapter(
                        task_id,
                        chapter.id,
                        lease_token,
                        Some(&pages),
                        Some(&image_urls),
                    )
                    .await?;
                if cp.cancel_requested {
                    cancel.store(true, Ordering::SeqCst);
                    return Err(AgentError::Cancelled);
                }

                completed_payloads.push(CompleteChapterPayload {
                    chapter_id: chapter.id,
                    pages,
                    image_urls,
                });
            }
            let _ = tokio::fs::remove_dir_all(&chapter_stage).await;
        }

        Ok((completed_payloads, shard_page_urls))
    }
}

fn find_staged_page(stage: &Path, number: u32) -> Option<PathBuf> {
    let prefix = format!("{number:06}.");
    for ext in ["raw", "jpg", "jpeg", "png", "webp", "gif"] {
        let candidate = stage.join(format!("{prefix}{ext}"));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
