use clap::{Parser, Subcommand};
use ht_bot::BotRunner;
use ht_core::fs_safe::{database_path, InstanceLock};
use ht_core::security::{collect_env_secrets, redact_secrets, unix_now, RecentLogs, UserService};
use ht_core::Settings;
use ht_db::Db;
use ht_providers::command::CommandProvider;
use ht_providers::ehentai::EHentaiProvider;
use ht_providers::jmcomic::JmProvider;
use ht_providers::nhentai::NHentaiProvider;
use ht_providers::SourceProvider;
use ht_service::{Diagnostics, NodeInspector, SelfUpdater, TaskService};
use ht_storage::{
    LibrarySyncer, LocalStore, MultiStorage, S3Client, StorageConfig, StorageTarget, SyncDirection,
};
use ht_telegraph::TelegraphClient;
use ht_tg_api::{ChannelPublisher, TgClient};
use ht_web::jobs::JobTracker;
use ht_web::{run_server, AppState};
use ht_worker::WorkerContext;
use reqwest::Client;
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "master-rs",
    version,
    about = "Hentai-Telegram pure-Rust main controller"
)]
struct Cli {
    /// Override Mini App static asset directory (defaults to web/static or /app/static)
    #[arg(long, global = true)]
    static_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the main controller (Bot + Worker + Mini App + Worker API)
    Run,
    /// Removed Python remote worker command; use hentai-telegram-agent instead
    WorkerNode,
    /// Validate environment configuration and exit
    CheckConfig,
    /// Verify Telegram channel connectivity and permissions
    CheckChannel,
    /// Verify S3/R2/B2 storage connectivity
    CheckStorage,
    /// Probe metadata lookup for a manga reference
    CheckSource {
        #[arg(long)]
        manga_id: String,
    },
    /// Liveness check for container healthcheck (reads data/heartbeat)
    Health,
    /// Backup SQLite database to a local file
    Backup {
        #[arg(long)]
        destination: PathBuf,
    },
    /// Export library JSON backup to R2/S3
    BackupR2,
    /// Restore library JSON backup from R2/S3 into SQLite
    RestoreR2 {
        #[arg(long, default_value_t = false)]
        overwrite: bool,
    },
    /// Backup library metadata to enabled primary & backup storage targets
    BackupLibrary,
    /// Restore library metadata from primary (with backup fallback) or specified target
    RestoreLibrary {
        #[arg(long, default_value = "auto")]
        target: String,
        #[arg(long, default_value_t = false)]
        overwrite: bool,
    },
    /// One-click sync of library metadata and optionally media files between local and cloud storage
    SyncLibrary {
        #[arg(long, default_value = "primary_to_backup")]
        direction: String,
        #[arg(long, default_value_t = true)]
        include_media: bool,
    },
    /// Pull all manga files (and optionally library backup / DB import) from cloud storage to local
    PullCloud {
        #[arg(long, default_value_t = false)]
        overwrite: bool,
        #[arg(long, default_value_t = false)]
        skip_backup: bool,
        #[arg(long, default_value_t = false)]
        restore_db: bool,
    },
}

#[derive(Clone)]
struct RingMakeWriter {
    logs: RecentLogs,
}

struct RingWriter {
    logs: RecentLogs,
    buf: Vec<u8>,
}

impl<'a> MakeWriter<'a> for RingMakeWriter {
    type Writer = RingWriter;

    fn make_writer(&'a self) -> Self::Writer {
        RingWriter {
            logs: self.logs.clone(),
            buf: Vec::with_capacity(256),
        }
    }
}

impl Write for RingWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for RingWriter {
    fn drop(&mut self) {
        if !self.buf.is_empty() {
            let line = String::from_utf8_lossy(&self.buf);
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                self.logs.push(trimmed);
            }
        }
    }
}

fn init_logging(level: &str, logs: RecentLogs) {
    let filter = EnvFilter::try_new(level).unwrap_or_else(|_| EnvFilter::new("info"));
    let stdout_layer = tracing_subscriber::fmt::layer()
        .json()
        .with_writer(std::io::stdout);
    let ring_layer = tracing_subscriber::fmt::layer()
        .json()
        .with_writer(RingMakeWriter { logs });
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(stdout_layer)
        .with(ring_layer)
        .try_init();
}

fn resolve_static_dir(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(p) = explicit {
        return p;
    }
    for candidate in [
        "web/static",
        "/app/static",
        "src/hentai_telegram/web/static",
        "webapp/dist",
    ] {
        let p = PathBuf::from(candidate);
        if p.is_dir() {
            return p;
        }
    }
    PathBuf::from("web/static")
}

fn build_http_client(timeout_secs: u64) -> Result<Client, String> {
    Client::builder()
        .timeout(Duration::from_secs(timeout_secs.max(15)))
        .connect_timeout(Duration::from_secs(15.min(timeout_secs.max(5))))
        .pool_max_idle_per_host(6)
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(ht_providers::PublicIpResolver))
        .build()
        .map_err(|e| format!("初始化 HTTP 客户端失败: {e}"))
}

type ProviderSet = (
    Arc<SourceProvider>,
    Option<Arc<SourceProvider>>,
    Option<Arc<SourceProvider>>,
    Option<Arc<SourceProvider>>,
);

fn build_providers(settings: &Settings, http: &Client) -> Result<ProviderSet, String> {
    let jm_provider = if !settings.provider_command.trim().is_empty() {
        Arc::new(SourceProvider::Command(CommandProvider::from_command_str(
            &settings.provider_command,
            settings.operation_timeout,
        )?))
    } else {
        Arc::new(SourceProvider::JmComic(JmProvider::new(
            http.clone(),
            settings.max_chapter_pages,
            settings.jm_api_domains.clone(),
        )))
    };

    let exhentai_provider = if !settings.exhentai_cookie.trim().is_empty() {
        Some(Arc::new(SourceProvider::EHentai(
            EHentaiProvider::exhentai(
                http.clone(),
                settings.max_chapter_pages,
                &settings.exhentai_cookie,
            ),
        )))
    } else {
        None
    };

    let ehentai_provider = Some(Arc::new(SourceProvider::EHentai(EHentaiProvider::ehentai(
        http.clone(),
        settings.max_chapter_pages,
    ))));

    let nhentai_provider = Some(Arc::new(SourceProvider::NHentai(NHentaiProvider::new(
        http.clone(),
        settings.max_chapter_pages,
        settings.nhentai_api_key.clone(),
    ))));

    Ok((
        jm_provider,
        exhentai_provider,
        ehentai_provider,
        nhentai_provider,
    ))
}

fn resolve_db_path(settings: &Settings) -> Result<PathBuf, String> {
    database_path(&settings.database_url)
}

fn resolve_data_dir(settings: &Settings) -> PathBuf {
    resolve_db_path(settings)
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("data"))
}

fn build_s3_and_telegraph(settings: &Settings) -> (Option<S3Client>, TelegraphClient) {
    let s3 = S3Client::from_settings(settings);
    let storage_root = PathBuf::from(&settings.storage_root);
    let token_file = Some(storage_root.join(".telegraph_token"));
    let telegraph = TelegraphClient::new(
        &settings.telegraph_api_url,
        &settings.telegraph_upload_url,
        &settings.telegraph_access_token,
        &settings.telegraph_author_name,
        &settings.telegraph_author_url,
        token_file,
        &settings.catbox_userhash,
        s3.clone(),
        settings.telegraph_max_images_per_page,
    );
    (s3, telegraph)
}

async fn run_main(settings: Settings, static_dir: PathBuf, logs: RecentLogs) -> Result<(), String> {
    let secrets = collect_env_secrets();
    let db_path = resolve_db_path(&settings)?;
    let data_dir = resolve_data_dir(&settings);
    let storage_root = PathBuf::from(&settings.storage_root);
    std::fs::create_dir_all(&data_dir)
        .map_err(|e| format!("无法创建数据目录 {}: {e}", data_dir.display()))?;
    std::fs::create_dir_all(&storage_root)
        .map_err(|e| format!("无法创建存储目录 {}: {e}", storage_root.display()))?;

    let lock_path = data_dir.join("master.lock");
    let _instance_lock = InstanceLock::acquire(&lock_path)?;

    let db = Db::open(&db_path)?;
    let (s3, base_telegraph) = build_s3_and_telegraph(&settings);
    let storage = MultiStorage::from_settings_and_db(&settings, &db, s3.clone());
    let telegraph = base_telegraph.with_storage(storage.clone());
    let syncer = LibrarySyncer::with_multi(storage.clone());
    let _ = syncer.restore_if_empty(&db).await;

    // Clean up stale host updater trigger/status files on startup (leave active update.running alone).
    for name in ["update.request", "update.status"] {
        let p = data_dir.join(name);
        if p.symlink_metadata().is_ok() {
            let _ = std::fs::remove_file(&p);
        }
    }

    let tg = TgClient::new(&settings.telegram_bot_token);
    let publisher = ChannelPublisher::new(
        tg.clone(),
        &settings.telegram_channel_id,
        &settings.telegram_cache_chat_id,
        settings.instant_view_prewarm_delay,
    )
    .with_default_tags(settings.channel_default_tags.clone());

    let http = build_http_client(settings.operation_timeout)?;
    let (jm_provider, exhentai_provider, ehentai_provider, nhentai_provider) =
        build_providers(&settings, &http)?;

    let users = UserService::new(settings.allowed_user_ids.clone());
    let started = Instant::now();
    let heartbeat_ms = Arc::new(AtomicI64::new((unix_now() * 1000.0) as i64));
    let current_task_id = Arc::new(Mutex::new(None));
    let restart_notify = Arc::new(Notify::new());

    let service = TaskService::new(
        db.clone(),
        jm_provider.clone(),
        exhentai_provider.clone(),
        ehentai_provider.clone(),
        nhentai_provider.clone(),
        settings.jm_api_domains.clone(),
        users.clone(),
        Some(telegraph.clone()),
        s3.clone(),
        syncer.clone(),
        storage_root.clone(),
    );

    let diagnostics = Diagnostics {
        users: users.clone(),
        db: db.clone(),
        logs: logs.clone(),
        publisher: Some(publisher.clone()),
        storage_root: storage_root.clone(),
        storage: Some(storage.clone()),
        multi_node_enabled: settings.multi_node_enabled,
        started,
        secrets: secrets.clone(),
    };

    let updater = SelfUpdater::new(
        db.clone(),
        data_dir.clone(),
        settings.update_command.clone(),
        syncer.clone(),
        restart_notify.clone(),
        secrets.clone(),
    );

    // Notify pending restart/update completion if recorded before exit.
    if let Ok(raw) = db.get_setting("pending_update_notify") {
        if !raw.trim().is_empty() {
            let _ = db.set_setting("pending_update_notify", "");
            if let Ok(info_val) = serde_json::from_str::<Value>(&raw) {
                if let Some(chat_id) = info_val.get("chat_id").and_then(|v| v.as_i64()) {
                    let old_c = info_val
                        .get("old_commit")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let msg = if old_c.is_empty() {
                        "✅ 主控已重启并恢复运行（master-rs）。".to_string()
                    } else {
                        format!("✅ 主控已重启并恢复运行（master-rs，更新前提交: {old_c}）。")
                    };
                    if let Err(e) = tg
                        .send_message(&json!(chat_id), &msg, None, None, None, false)
                        .await
                    {
                        warn!(error = %e, "pending_update_notify_send_failed");
                    }
                }
            }
        }
    }

    let worker = WorkerContext {
        db: db.clone(),
        jm_provider,
        exhentai_provider,
        ehentai_provider,
        nhentai_provider,
        telegraph: telegraph.clone(),
        publisher: publisher.clone(),
        syncer: syncer.clone(),
        settings: settings.clone(),
        storage_root: storage_root.clone(),
        heartbeat_ms: heartbeat_ms.clone(),
        current_task_id: current_task_id.clone(),
    };

    let hb_ref = heartbeat_ms.clone();
    let bot = BotRunner::new(
        tg.clone(),
        db.clone(),
        service.clone(),
        diagnostics.clone(),
        publisher.clone(),
        updater.clone(),
        users,
        settings.telegram_channel_id.clone(),
        settings.miniapp_public_url.clone(),
        settings.telegraph_publish_delay,
        Arc::new(move || {
            let last = hb_ref.load(Ordering::Relaxed) as f64 / 1000.0;
            (unix_now() - last).max(0.0)
        }),
    );

    let inspector = NodeInspector::new(
        settings.clone(),
        db.clone(),
        storage_root,
        Some(publisher.clone()),
        s3.clone(),
        Some(telegraph.clone()),
        started,
        heartbeat_ms.clone(),
        current_task_id.clone(),
        secrets.clone(),
    )
    .with_storage(storage);

    let cancel = CancellationToken::new();
    let mut handles = Vec::new();

    // Heartbeat file writer for container healthcheck (only reads hb_atomic so hung loops trip health).
    let hb_file = data_dir.join("heartbeat");
    let hb_cancel = cancel.clone();
    let hb_atomic = heartbeat_ms.clone();
    handles.push(tokio::spawn(async move {
        while !hb_cancel.is_cancelled() {
            let hb_ts = hb_atomic.load(Ordering::Relaxed) as f64 / 1000.0;
            let tmp = hb_file.with_extension("tmp");
            if tokio::fs::write(&tmp, format!("{hb_ts:.3}\n")).await.is_ok() {
                let _ = tokio::fs::rename(&tmp, &hb_file).await;
            }
            tokio::select! {
                _ = hb_cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
            }
        }
        let _ = std::fs::remove_file(&hb_file);
    }));

    // Local worker loop
    let w = worker.clone();
    let c = cancel.clone();
    handles.push(tokio::spawn(async move {
        w.run_worker_loop(c).await;
    }));

    if settings.multi_node_enabled {
        let wp = worker.clone();
        let cp = cancel.clone();
        handles.push(tokio::spawn(async move {
            wp.run_master_publisher_loop(cp).await;
        }));
        let wr = worker.clone();
        let cr = cancel.clone();
        handles.push(tokio::spawn(async move {
            wr.run_lease_reaper_loop(cr).await;
        }));
        let ws = worker.clone();
        let cs = cancel.clone();
        handles.push(tokio::spawn(async move {
            ws.run_shard_planner_loop(cs).await;
        }));
    }

    // Telegram Bot polling + progress updater
    let b1 = bot.clone();
    let cb1 = cancel.clone();
    handles.push(tokio::spawn(async move {
        b1.run_polling(cb1).await;
    }));
    let b2 = bot.clone();
    let cb2 = cancel.clone();
    handles.push(tokio::spawn(async move {
        b2.run_progress_updater(cb2).await;
    }));

    // Mini App + Worker API HTTP server
    if settings.miniapp_enabled || settings.worker_api_enabled {
        let state = AppState {
            settings: settings.clone(),
            db: db.clone(),
            service,
            diagnostics,
            inspector,
            publisher: Some(publisher),
            tg: Some(tg),
            s3,
            syncer,
            telegraph: Some(telegraph),
            updater: Some(updater),
            jobs: JobTracker::default(),
            static_dir,
            raw_upload_limiter: Arc::new(ht_web::CompressLimiter::default()),
            raw_io_sem: Arc::new(tokio::sync::Semaphore::new(4)),
        };
        let host = settings.miniapp_host.clone();
        let port = settings.miniapp_port;
        let cw = cancel.clone();
        handles.push(tokio::spawn(async move {
            if let Err(e) = run_server(state, &host, port, cw).await {
                warn!(error = %e, "web_server_exited_with_error");
            }
        }));
    }

    info!(
        multi_node = settings.multi_node_enabled,
        miniapp_enabled = settings.miniapp_enabled,
        worker_compress_concurrency = settings.worker_compress_concurrency,
        "master_rs_started"
    );

    // Wait for shutdown signal or restart notification
    tokio::select! {
        _ = wait_shutdown_signal() => {
            info!("shutdown_signal_received");
        }
        _ = restart_notify.notified() => {
            info!("restart_notify_received");
        }
    }

    cancel.cancel();
    let drain = tokio::time::timeout(Duration::from_secs(25), async {
        for h in handles {
            let _ = h.await;
        }
    })
    .await;
    if drain.is_err() {
        warn!("graceful_shutdown_timed_out");
    }
    let _ = std::fs::remove_file(data_dir.join("heartbeat"));
    info!("master_rs_stopped");
    Ok(())
}

async fn wait_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        let mut int = signal(SignalKind::interrupt()).expect("install SIGINT handler");
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn check_health(settings: &Settings) -> Result<(), String> {
    let hb_path = resolve_data_dir(settings).join("heartbeat");
    let raw = std::fs::read_to_string(&hb_path)
        .map_err(|e| format!("无法读取心跳文件 {}: {e}", hb_path.display()))?;
    let ts: f64 = raw
        .trim()
        .parse()
        .map_err(|_| "心跳文件时间戳无效".to_string())?;
    if !ts.is_finite() || ts <= 0.0 {
        return Err("心跳文件时间戳无效".to_string());
    }
    let age = (unix_now() - ts).max(0.0);
    if age > 30.0 {
        return Err(format!("心跳已超时 ({age:.1}s > 30s)"));
    }
    println!("{}", json!({ "ok": true, "heartbeat_age_secs": age }));
    Ok(())
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let cmd = cli.command.unwrap_or(Commands::Run);
    let secrets = collect_env_secrets();

    if matches!(cmd, Commands::WorkerNode) {
        eprintln!(
            "Python worker-node has been replaced by the pure-Rust agent binary: hentai-telegram-agent"
        );
        std::process::exit(2);
    }

    let settings = match Settings::from_env() {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "配置校验失败: {}",
                redact_secrets(&e, &secrets, false, Some(500))
            );
            std::process::exit(2);
        }
    };

    let logs = RecentLogs::new(100);
    let log_level = std::env::var("LOG_LEVEL").unwrap_or_else(|_| "info".to_string());
    init_logging(&log_level, logs.clone());

    let result: Result<(), String> = match cmd {
        Commands::Run => {
            let static_dir = resolve_static_dir(cli.static_dir);
            run_main(settings, static_dir, logs).await
        }
        Commands::WorkerNode => unreachable!(),
        Commands::CheckConfig => {
            let has_s3 = S3Client::from_settings(&settings).is_some();
            let cfg = StorageConfig::from_settings(&settings, has_s3);
            println!(
                "{}",
                json!({
                    "ok": true,
                    "storage_backend": if has_s3 { "s3" } else { "http" },
                    "storage_local_enabled": cfg.local_enabled,
                    "storage_cloud_enabled": cfg.cloud_enabled,
                    "storage_primary": cfg.primary.as_str(),
                    "storage_backup_enabled": cfg.backup_enabled,
                    "storage_backup_media": cfg.backup_media,
                    "multi_node_enabled": settings.multi_node_enabled,
                    "miniapp_enabled": settings.miniapp_enabled,
                    "image_format": settings.image_format,
                })
            );
            Ok(())
        }
        Commands::CheckChannel => {
            let tg = TgClient::new(&settings.telegram_bot_token);
            let publisher = ChannelPublisher::new(
                tg,
                &settings.telegram_channel_id,
                &settings.telegram_cache_chat_id,
                settings.instant_view_prewarm_delay,
            );
            match publisher.verify_channel().await {
                Ok(info) => {
                    println!(
                        "{}",
                        json!({ "ok": true, "title": info.title, "chat_id": info.id })
                    );
                    Ok(())
                }
                Err(e) => Err(e.to_string()),
            }
        }
        Commands::CheckStorage => {
            let local_enabled = settings.storage_local_enabled;
            let cloud_enabled = settings.storage_cloud_enabled;
            let local_res = if local_enabled {
                let local = LocalStore::from_settings(&settings);
                Some(local.verify().await)
            } else {
                None
            };
            let cloud_res = if cloud_enabled {
                S3Client::from_settings(&settings)
                    .map(|s3| async move { s3.verify_bucket().await })
            } else {
                None
            };
            let cloud_res = match cloud_res {
                Some(fut) => Some(fut.await),
                None => None,
            };
            let local_ok = local_res.as_ref().map(|r| r.is_ok()).unwrap_or(false);
            let cloud_ok = cloud_res.as_ref().map(|r| r.is_ok()).unwrap_or(false);
            let overall_ok = match settings.storage_primary.as_str() {
                "cloud" => cloud_ok,
                _ => local_ok,
            };
            let payload = json!({
                "ok": overall_ok,
                "local": match &local_res {
                    Some(Ok(info)) => json!({ "ok": true, "info": info }),
                    Some(Err(e)) => json!({ "ok": false, "error": e.to_string() }),
                    None => json!({ "enabled": false }),
                },
                "cloud": match &cloud_res {
                    Some(Ok(info)) => json!({ "ok": true, "info": info }),
                    Some(Err(e)) => json!({ "ok": false, "error": e.to_string() }),
                    None => json!({ "enabled": cloud_enabled, "configured": false }),
                },
            });
            println!("{}", payload);
            if overall_ok {
                Ok(())
            } else {
                Err("主存储后端校验失败".to_string())
            }
        }
        Commands::CheckSource { manga_id } => {
            let http = match build_http_client(settings.operation_timeout) {
                Ok(h) => h,
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            };
            match build_providers(&settings, &http) {
                Ok((jm, ex, eh, nh)) => {
                    let parsed = ht_core::reference::resolve_submission_reference(
                        &manga_id,
                        None,
                        &settings.jm_api_domains,
                    );
                    let res = match parsed {
                        Ok((src, id, canonical)) => {
                            let prov = match src.as_str() {
                                "exhentai" => ex.as_ref(),
                                "ehentai" => eh.as_ref(),
                                "nhentai" => nh.as_ref(),
                                _ => Some(&jm),
                            };
                            let target = if src == "jmcomic" { id } else { canonical };
                            match prov {
                                Some(p) => p.get_manga(&target).await.map_err(|e| e.to_string()),
                                None => Err(format!("图源 {src} 未启用或未配置")),
                            }
                        }
                        Err(e) => Err(e),
                    };
                    match res {
                        Ok(m) => {
                            println!(
                                "{}",
                                json!({
                                    "ok": true,
                                    "source": m.source,
                                    "source_id": m.source_id,
                                    "title": m.title,
                                    "chapters": m.chapters.len(),
                                })
                            );
                            Ok(())
                        }
                        Err(e) => Err(e),
                    }
                }
                Err(e) => Err(e),
            }
        }
        Commands::Health => check_health(&settings),
        Commands::Backup { destination } => match resolve_db_path(&settings)
            .and_then(|p| Db::open(&p))
            .and_then(|db| db.backup_to(&destination))
        {
            Ok(()) => {
                println!("{}", json!({ "ok": true, "destination": destination }));
                Ok(())
            }
            Err(e) => Err(e),
        },
        Commands::BackupR2 => {
            let _lock = match InstanceLock::acquire(&resolve_data_dir(&settings).join("master.lock")) {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("{}", redact_secrets(&e, &secrets, false, Some(800)));
                    std::process::exit(1);
                }
            };
            let s3 = S3Client::from_settings(&settings);
            let syncer = LibrarySyncer::new(s3);
            match resolve_db_path(&settings).and_then(|p| Db::open(&p)) {
                Ok(db) => {
                    if syncer.sync_to_r2(&db).await {
                        println!("{}", json!({ "ok": true }));
                        Ok(())
                    } else {
                        Err("备份到 R2/S3 失败或未配置".to_string())
                    }
                }
                Err(e) => Err(e),
            }
        }
        Commands::RestoreR2 { overwrite } => {
            match InstanceLock::acquire(&resolve_data_dir(&settings).join("master.lock")) {
                Err(e) => Err(e),
                Ok(_lock) => match S3Client::from_settings(&settings) {
                    Some(s3) => match s3.download_json(&s3.library_backup_key()).await {
                        Ok(Some(payload)) => match resolve_db_path(&settings)
                            .and_then(|p| Db::open(&p))
                            .and_then(|db| {
                                db.import_library(&payload, overwrite)
                                    .map_err(|e| e.to_string())
                            }) {
                            Ok(stats) => {
                                println!("{}", json!({ "ok": true, "stats": format!("{stats:?}") }));
                                Ok(())
                            }
                            Err(e) => Err(e),
                        },
                        Ok(None) => Err("远端未找到备份文件".to_string()),
                        Err(e) => Err(e.to_string()),
                    },
                    None => Err("未配置 S3/R2/B2 对象存储".to_string()),
                },
            }
        }
        Commands::BackupLibrary => {
            let _lock = match InstanceLock::acquire(&resolve_data_dir(&settings).join("master.lock")) {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("{}", redact_secrets(&e, &secrets, false, Some(800)));
                    std::process::exit(1);
                }
            };
            let s3 = S3Client::from_settings(&settings);
            match resolve_db_path(&settings).and_then(|p| Db::open(&p)) {
                Ok(db) => {
                    let storage = MultiStorage::from_settings_and_db(&settings, &db, s3);
                    let syncer = LibrarySyncer::with_multi(storage);
                    match syncer.sync_library(&db).await {
                        Some(res) if res.ok => {
                            println!(
                                "{}",
                                serde_json::to_string(&res).unwrap_or_else(|_| "{}".into())
                            );
                            Ok(())
                        }
                        Some(res) => Err(format!(
                            "备份失败: {}",
                            serde_json::to_string(&res).unwrap_or_default()
                        )),
                        None => Err("未启用任何可用存储库或导出失败".to_string()),
                    }
                }
                Err(e) => Err(e),
            }
        }
        Commands::RestoreLibrary { target, overwrite } => {
            let _lock = match InstanceLock::acquire(&resolve_data_dir(&settings).join("master.lock")) {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("{}", redact_secrets(&e, &secrets, false, Some(800)));
                    std::process::exit(1);
                }
            };
            let preferred = if target.trim().is_empty() || target.eq_ignore_ascii_case("auto") {
                None
            } else {
                match StorageTarget::parse_alias(&target) {
                    Ok(t) => Some(t),
                    Err(e) => {
                        eprintln!("{e}");
                        std::process::exit(2);
                    }
                }
            };
            let s3 = S3Client::from_settings(&settings);
            match resolve_db_path(&settings).and_then(|p| Db::open(&p)) {
                Ok(db) => {
                    let storage = MultiStorage::from_settings_and_db(&settings, &db, s3);
                    let syncer = LibrarySyncer::with_multi(storage);
                    match syncer.restore_library(&db, overwrite, preferred).await {
                        Ok(res) => {
                            println!(
                                "{}",
                                serde_json::to_string(&res).unwrap_or_else(|_| "{}".into())
                            );
                            Ok(())
                        }
                        Err(e) => Err(e.to_string()),
                    }
                }
                Err(e) => Err(e),
            }
        }
        Commands::SyncLibrary {
            direction,
            include_media,
        } => {
            let _lock = match InstanceLock::acquire(&resolve_data_dir(&settings).join("master.lock")) {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("{}", redact_secrets(&e, &secrets, false, Some(800)));
                    std::process::exit(1);
                }
            };
            let dir = match SyncDirection::parse_alias(&direction) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(2);
                }
            };
            let s3 = S3Client::from_settings(&settings);
            match resolve_db_path(&settings).and_then(|p| Db::open(&p)) {
                Ok(db) => {
                    let storage = MultiStorage::from_settings_and_db(&settings, &db, s3);
                    let syncer = LibrarySyncer::with_multi(storage);
                    match syncer
                        .sync_library_full(&db, include_media, dir, |msg| {
                            eprintln!("{msg}");
                        })
                        .await
                    {
                        Ok(res) => {
                            println!(
                                "{}",
                                serde_json::to_string(&res).unwrap_or_else(|_| "{}".into())
                            );
                            if res.ok {
                                Ok(())
                            } else {
                                Err("同步完成，但存在部分失败条目".to_string())
                            }
                        }
                        Err(e) => Err(e.to_string()),
                    }
                }
                Err(e) => Err(e),
            }
        }
        Commands::PullCloud {
            overwrite,
            skip_backup,
            restore_db,
        } => {
            let _lock = match InstanceLock::acquire(&resolve_data_dir(&settings).join("master.lock")) {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("{}", redact_secrets(&e, &secrets, false, Some(800)));
                    std::process::exit(1);
                }
            };
            let s3 = S3Client::from_settings(&settings);
            match resolve_db_path(&settings).and_then(|p| Db::open(&p)) {
                Ok(db) => {
                    let storage = MultiStorage::from_settings_and_db(&settings, &db, s3);
                    let syncer = LibrarySyncer::with_multi(storage);
                    match syncer
                        .pull_all_from_cloud(&db, overwrite, !skip_backup, restore_db, |msg| {
                            eprintln!("{msg}");
                        })
                        .await
                    {
                        Ok(res) => {
                            println!(
                                "{}",
                                serde_json::to_string(&res).unwrap_or_else(|_| "{}".into())
                            );
                            if res.ok {
                                Ok(())
                            } else {
                                Err("拉取完成，但存在部分失败条目".to_string())
                            }
                        }
                        Err(e) => Err(e.to_string()),
                    }
                }
                Err(e) => Err(e),
            }
        }
    };

    if let Err(err) = result {
        eprintln!("{}", redact_secrets(&err, &secrets, false, Some(800)));
        std::process::exit(1);
    }
}
