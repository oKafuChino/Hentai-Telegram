pub mod auth;
pub mod jobs;
pub mod routes_miniapp;
pub mod routes_worker;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{header, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, patch, post};
use axum::Router;
use ht_core::Settings;
use ht_db::Db;
use ht_service::{Diagnostics, NodeInspector, SelfUpdater, TaskService};
use ht_storage::{LibrarySyncer, S3Client};
use ht_telegraph::TelegraphClient;
use ht_tg_api::{ChannelPublisher, TgClient};
use jobs::JobTracker;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::io::ReaderStream;
use tokio_util::sync::CancellationToken;
use tower_http::limit::RequestBodyLimitLayer;
use tracing::info;

/// Dynamic concurrency limiter for Master raw-image compression slots so the
/// `local` node's compression thread count can be changed live from the panel.
#[derive(Default)]
pub struct CompressLimiter {
    active: std::sync::Mutex<usize>,
    notify: tokio::sync::Notify,
}

pub struct CompressGuard(Arc<CompressLimiter>);

impl Drop for CompressGuard {
    fn drop(&mut self) {
        if let Ok(mut active) = self.0.active.lock() {
            *active = active.saturating_sub(1);
        }
        self.0.notify.notify_one();
    }
}

impl CompressLimiter {
    pub async fn acquire_limit(self: Arc<Self>, limit: usize) -> CompressGuard {
        let cap = limit.max(1);
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
                if *active < cap {
                    *active += 1;
                    return CompressGuard(self.clone());
                }
            }
            notified.await;
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub settings: Settings,
    pub db: Db,
    pub service: TaskService,
    pub diagnostics: Diagnostics,
    pub inspector: NodeInspector,
    pub publisher: Option<ChannelPublisher>,
    pub tg: Option<TgClient>,
    pub s3: Option<S3Client>,
    pub syncer: LibrarySyncer,
    pub telegraph: Option<TelegraphClient>,
    pub updater: Option<SelfUpdater>,
    pub jobs: JobTracker,
    pub static_dir: PathBuf,
    pub raw_upload_limiter: Arc<CompressLimiter>,
    pub raw_io_sem: Arc<tokio::sync::Semaphore>,
}

pub(crate) fn json_ok(data: Value, status: StatusCode) -> Response {
    (status, Json(json!({ "ok": true, "data": data }))).into_response()
}

pub(crate) fn json_err(message: impl Into<String>, status: StatusCode, code: &str) -> Response {
    (
        status,
        Json(json!({ "ok": false, "code": code, "error": message.into() })),
    )
        .into_response()
}

async fn security_headers(req: Request<Body>, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.entry("x-content-type-options")
        .or_insert_with(|| http::HeaderValue::from_static("nosniff"));
    h.entry("referrer-policy")
        .or_insert_with(|| http::HeaderValue::from_static("no-referrer"));
    h.entry("content-security-policy").or_insert_with(|| {
        http::HeaderValue::from_static(
            "default-src 'self'; script-src 'self' https://telegram.org; \
             style-src 'self' 'unsafe-inline'; img-src 'self' data: https: blob:; \
             connect-src 'self'; font-src 'self' data:; \
             frame-ancestors 'self' https://web.telegram.org https://*.telegram.org; \
             base-uri 'self'; form-action 'self'",
        )
    });
    resp
}

async fn serve_spa_path(state: State<AppState>, rel: String) -> Response {
    if rel.starts_with("api/") {
        return json_err("接口不存在", StatusCode::NOT_FOUND, "NOT_FOUND");
    }
    if rel.contains('\0')
        || std::path::Path::new(&rel).components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let root = tokio::fs::canonicalize(&state.static_dir)
        .await
        .unwrap_or_else(|_| state.static_dir.clone());
    if !rel.is_empty() {
        let candidate = root.join(&rel);
        if let Ok(canon) = tokio::fs::canonicalize(&candidate).await {
            if canon.starts_with(&root)
                && tokio::fs::metadata(&canon)
                    .await
                    .is_ok_and(|m| m.is_file())
            {
                if let Ok(bytes) = tokio::fs::read(&canon).await {
                    let mime = guess_mime(&canon);
                    let is_asset = canon
                        .strip_prefix(&root)
                        .is_ok_and(|p| p.starts_with("assets"));
                    let cache = if is_asset {
                        "public, max-age=31536000, immutable"
                    } else {
                        "no-cache"
                    };
                    return Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, mime)
                        .header(header::CACHE_CONTROL, cache)
                        .body(Body::from(bytes))
                        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                }
            }
        }
        let file_name = std::path::Path::new(&rel)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if file_name.contains('.') || rel.starts_with("assets/") {
            return StatusCode::NOT_FOUND.into_response();
        }
    }
    let index = root.join("index.html");
    match tokio::fs::read(&index).await {
        Ok(bytes) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::from(bytes))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "Mini App 前端静态资源尚未构建（webapp/dist）。",
        )
            .into_response(),
    }
}

async fn spa_root(state: State<AppState>) -> Response {
    serve_spa_path(state, String::new()).await
}

async fn spa_tail(state: State<AppState>, Path(tail): Path<String>) -> Response {
    serve_spa_path(state, tail.trim_start_matches('/').to_string()).await
}

async fn serve_local_media(state: State<AppState>, Path(key): Path<String>) -> Response {
    static MEDIA_SEM: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    let sem = MEDIA_SEM.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(16)));
    let Ok(_permit) = sem.try_acquire() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    let storage = state.syncer.storage();
    let cfg = storage.config();
    let allow_public = storage.is_local_enabled()
        && (cfg.primary == ht_storage::StorageTarget::Local
            || storage.local().is_some_and(|l| l.has_public_url()));
    if !allow_public {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(local) = storage.local().cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let path = match tokio::task::spawn_blocking(move || local.resolve_safe_media_path(&key)).await
    {
        Ok(Some(p)) => p,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    let meta = match file.metadata().await {
        Ok(m) if m.is_file() && m.len() <= 64 * 1024 * 1024 => m,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let stream = ReaderStream::new(file);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, guess_mime(&path))
        .header(header::CONTENT_LENGTH, meta.len())
        .header(header::CACHE_CONTROL, "public, max-age=31536000, immutable")
        .header("x-content-type-options", "nosniff")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn guess_mime(path: &std::path::Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

pub fn build_router(state: AppState) -> Router {
    let worker_routes = Router::new()
        .route("/api/worker/v1/heartbeat", post(routes_worker::heartbeat))
        .route(
            "/api/worker/v1/tasks/claim",
            post(routes_worker::claim_task),
        )
        .route(
            "/api/worker/v1/tasks/{task_id}/progress",
            post(routes_worker::task_progress),
        )
        .route(
            "/api/worker/v1/tasks/{task_id}/chapters/{chapter_id}/checkpoint",
            post(routes_worker::chapter_checkpoint),
        )
        .route(
            "/api/worker/v1/tasks/{task_id}/complete",
            post(routes_worker::complete_task),
        )
        .route(
            "/api/worker/v1/tasks/{task_id}/fail",
            post(routes_worker::fail_task),
        )
        .route(
            "/api/worker/v1/storage/presign",
            post(routes_worker::presign_upload),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::worker_auth_middleware,
        ));

    // Streaming image upload endpoints for worker nodes (raw offload + compressed return).
    // Both enforce MAX_PAGE_BYTES inline without buffering in memory.
    let worker_raw_routes = Router::new()
        .route(
            "/api/worker/v1/tasks/{task_id}/chapters/{chapter_id}/pages/{page_number}/raw",
            post(routes_worker::upload_raw_page),
        )
        .route(
            "/api/worker/v1/tasks/{task_id}/chapters/{chapter_id}/pages/{page_number}/upload",
            post(routes_worker::upload_compressed_page),
        )
        .layer(DefaultBodyLimit::disable())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::worker_auth_middleware,
        ));

    let mut router = Router::new()
        .route("/worker/install.sh", get(routes_worker::install_script))
        .route("/media/{*key}", get(serve_local_media))
        .merge(worker_routes);

    if state.settings.miniapp_enabled {
        let api_routes = Router::new()
            .route("/api/v1/me", get(routes_miniapp::get_me))
            .route("/api/v1/overview", get(routes_miniapp::get_overview))
            .route(
                "/api/v1/batches/preview",
                post(routes_miniapp::preview_batch),
            )
            .route(
                "/api/v1/batches",
                get(routes_miniapp::list_batches).post(routes_miniapp::create_batch),
            )
            .route("/api/v1/batches/{batch_id}", get(routes_miniapp::get_batch))
            .route(
                "/api/v1/batches/{batch_id}/cancel",
                post(routes_miniapp::cancel_batch),
            )
            .route("/api/v1/tasks", get(routes_miniapp::list_tasks))
            .route(
                "/api/v1/tasks/{task_id}/cancel",
                post(routes_miniapp::cancel_task),
            )
            .route(
                "/api/v1/tasks/{task_id}/retry",
                post(routes_miniapp::retry_task),
            )
            .route(
                "/api/v1/nodes",
                get(routes_miniapp::get_nodes).post(routes_miniapp::create_node),
            )
            .route(
                "/api/v1/nodes/{node_id}",
                patch(routes_miniapp::update_node).delete(routes_miniapp::delete_node),
            )
            .route(
                "/api/v1/nodes/{node_id}/rotate-token",
                post(routes_miniapp::rotate_node_token),
            )
            .route(
                "/api/v1/nodes/probes",
                post(routes_miniapp::run_node_probes),
            )
            .route("/api/v1/logs", get(routes_miniapp::get_logs))
            .route("/api/v1/manga", get(routes_miniapp::list_manga))
            .route(
                "/api/v1/manga/export",
                post(routes_miniapp::export_manga_excel),
            )
            .route(
                "/api/v1/manga/{source}/{source_id}",
                get(routes_miniapp::get_manga_detail)
                    .patch(routes_miniapp::patch_manga)
                    .delete(routes_miniapp::delete_manga),
            )
            .route(
                "/api/v1/manga/{source}/{source_id}/republish",
                post(routes_miniapp::republish_manga),
            )
            .route(
                "/api/v1/manga/{source}/{source_id}/redownload",
                post(routes_miniapp::redownload_manga),
            )
            .route("/api/v1/system/backup", post(routes_miniapp::backup_r2))
            .route(
                "/api/v1/system/restore",
                post(routes_miniapp::restore_library),
            )
            .route(
                "/api/v1/storage",
                get(routes_miniapp::get_storage).patch(routes_miniapp::update_storage),
            )
            .route(
                "/api/v1/settings/sharding",
                get(routes_miniapp::get_sharding).patch(routes_miniapp::update_sharding),
            )
            .route(
                "/api/v1/settings/worker-compression",
                get(routes_miniapp::get_worker_compression)
                    .patch(routes_miniapp::update_worker_compression),
            )
            .route(
                "/api/v1/settings/channel-tags",
                get(routes_miniapp::get_channel_tags).patch(routes_miniapp::update_channel_tags),
            )
            .route("/api/v1/storage/scan", post(routes_miniapp::scan_storage))
            .route(
                "/api/v1/storage/sync",
                post(routes_miniapp::sync_library_job),
            )
            .route(
                "/api/v1/storage/pull-cloud",
                post(routes_miniapp::pull_cloud_job),
            )
            .route(
                "/api/v1/storage/cleanup-staging",
                post(routes_miniapp::cleanup_staging),
            )
            .route(
                "/api/v1/system/sync",
                post(routes_miniapp::sync_library_job),
            )
            .route(
                "/api/v1/system/update",
                post(routes_miniapp::trigger_update),
            )
            .route(
                "/api/v1/system/delete-all",
                post(routes_miniapp::delete_all),
            )
            .route("/api/v1/jobs/{job_id}", get(routes_miniapp::get_job))
            .layer(middleware::from_fn_with_state(
                state.clone(),
                auth::miniapp_auth_middleware,
            ));

        router = router
            .merge(api_routes)
            .route("/", get(spa_root))
            .route("/{*tail}", get(spa_tail));
    }

    let limited_router = router.layer(RequestBodyLimitLayer::new(2 * 1024 * 1024));

    limited_router
        .merge(worker_raw_routes)
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

pub async fn run_server(
    state: AppState,
    host: &str,
    port: u16,
    cancel: CancellationToken,
) -> Result<(), String> {
    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .map_err(|e| format!("无效监听地址 {host}:{port}: {e}"))?;
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("绑定端口 {addr} 失败: {e}"))?;
    info!(host = %host, port = port, "miniapp_server_started");

    let inspector = Arc::new(state.inspector.clone());
    let hb_cancel = cancel.clone();
    let hb_task = tokio::spawn(async move {
        while !hb_cancel.is_cancelled() {
            let _ = inspector.collect_local_snapshot().await;
            tokio::select! {
                _ = hb_cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_secs(15)) => {}
            }
        }
    });

    let app = build_router(state);
    let res = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            cancel.cancelled().await;
        })
        .await
        .map_err(|e| format!("Web 服务异常退出: {e}"));

    let _ = hb_task.await;
    res
}
