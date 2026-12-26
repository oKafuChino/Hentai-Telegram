use crate::{json_err, json_ok, AppState};
use axum::body::Body;
use axum::extract::{Extension, Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use ht_core::fs_safe::contained;
use ht_core::{manga_display_id, manga_storage_id, JobError};
use ht_db::{CompleteChapterInput, NodeRow};
use ht_media::{detect_image_ext, optimize_and_slice_page};
use ht_providers::jmcomic::descramble_dynamic_image;
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

const INSTALL_AGENT_SCRIPT: &str =
    include_str!("../../../src/hentai_telegram/web/install_agent.sh");

pub async fn install_script() -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/x-shellscript; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(INSTALL_AGENT_SCRIPT))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub async fn heartbeat(
    State(state): State<AppState>,
    Extension(node): Extension<NodeRow>,
    Json(body): Json<Value>,
) -> Response {
    let status = body
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("ONLINE")
        .trim()
        .to_ascii_uppercase();
    let caps: Option<Vec<String>> = body
        .get("capabilities")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        });
    let meta = body.get("meta").filter(|v| v.is_object());
    let last_error = body.get("last_error").and_then(|v| v.as_str());
    let active_tid = body
        .get("active_task_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match state.db.record_node_heartbeat(
        &node.id,
        &status,
        caps.as_deref(),
        meta,
        last_error,
        active_tid,
    ) {
        Ok(updated) => json_ok(
            json!({
                "node_id": updated.id,
                "status": updated.status,
                "drain_requested": updated.drain_requested,
                "enabled": updated.enabled,
                "cancel_requested": updated.cancel_requested,
                "lease_seconds": state.settings.node_lease_seconds,
                "heartbeat_interval": state.settings.node_heartbeat_interval,
            }),
            StatusCode::OK,
        ),
        Err(e) => json_err(e.to_string(), StatusCode::BAD_REQUEST, "BAD_REQUEST"),
    }
}

pub async fn claim_task(
    State(state): State<AppState>,
    Extension(node): Extension<NodeRow>,
    body: Option<Json<Value>>,
) -> Response {
    if !state.settings.multi_node_enabled {
        return StatusCode::NO_CONTENT.into_response();
    }
    let val = body.map(|b| b.0).unwrap_or_else(|| json!({}));
    let caps: Option<Vec<String>> = val.get("capabilities").and_then(|v| v.as_array()).map(|a| {
        a.iter()
            .filter_map(|x| x.as_str().map(String::from))
            .collect()
    });
    if caps.is_some() || val.get("meta").map(|m| m.is_object()).unwrap_or(false) {
        let _ = state.db.record_node_heartbeat(
            &node.id,
            "ONLINE",
            caps.as_deref(),
            val.get("meta").filter(|m| m.is_object()),
            None,
            None,
        );
    }

    let bundle = match state.db.claim_task(
        &node.id,
        caps.as_deref(),
        state.settings.node_lease_seconds as f64,
        &state.settings.node_dispatch_policy,
        90.0,
        10.0,
    ) {
        Ok(Some(b)) => b,
        Ok(None) => return StatusCode::NO_CONTENT.into_response(),
        Err(e) => return json_err(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR, "DB_ERROR"),
    };

    let snap: Value = serde_json::from_str(&bundle.task.snapshot).unwrap_or_else(|_| json!({}));
    let source = bundle
        .task
        .source
        .clone()
        .or_else(|| {
            snap.get("source")
                .and_then(|v| v.as_str())
                .map(String::from)
        })
        .unwrap_or_else(|| "jmcomic".to_string());
    let source_id = bundle
        .task
        .jm_id
        .clone()
        .or_else(|| {
            snap.get("source_id")
                .and_then(|v| v.as_str())
                .map(String::from)
        })
        .unwrap_or_default();

    let chapters: Vec<Value> = bundle
        .chapters
        .into_iter()
        .map(|ch| {
            json!({
                "id": ch.id,
                "source_id": ch.source_id,
                "ordinal": ch.ordinal,
                "title": ch.title,
                "pages": ch.pages.and_then(|s| serde_json::from_str::<Value>(&s).ok()),
                "image_urls": ch.image_urls.and_then(|s| serde_json::from_str::<Value>(&s).ok()),
                "telegraph_url": ch.telegraph_url,
            })
        })
        .collect();

    let storage = state.syncer.storage();
    let storage_cfg = if storage.is_cloud_enabled() {
        json!({
            "mode": "presigned_s3",
            "primary": storage.effective_primary().as_str(),
            "backup": storage.effective_backup().map(|b| b.as_str()),
        })
    } else {
        json!({
            "mode": "http",
            "upload_url": state.settings.telegraph_upload_url,
            "primary": storage.effective_primary().as_str(),
            "backup": storage.effective_backup().map(|b| b.as_str()),
        })
    };

    json_ok(
        json!({
            "task": {
                "id": bundle.task.id,
                "manga_id": bundle.task.manga_id,
                "source": source,
                "source_id": source_id,
                "display_id": if source_id.is_empty() { String::new() } else { manga_display_id(&source, &source_id) },
                "snapshot": snap,
                "attempts": bundle.task.attempts,
                "lease_token": bundle.task.lease_token,
                "lease_expires_at": bundle.task.lease_expires_at,
            },
            "chapters": chapters,
            "policy": state.settings.image_policy(),
            "storage": storage_cfg,
            "compress_on_master": state.settings.worker_compress_on_master,
            "lease_seconds": state.settings.node_lease_seconds,
            "heartbeat_interval": state.settings.node_heartbeat_interval,
        }),
        StatusCode::OK,
    )
}

pub async fn task_progress(
    State(state): State<AppState>,
    Extension(node): Extension<NodeRow>,
    Path(task_id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let lease_token = body
        .get("lease_token")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    match state.db.renew_task_lease(
        &task_id,
        &node.id,
        lease_token,
        state.settings.node_lease_seconds as f64,
        body.get("status").and_then(|v| v.as_str()),
        body.get("phase").and_then(|v| v.as_str()),
        body.get("progress").and_then(|v| v.as_str()),
    ) {
        Ok(res) => json_ok(
            serde_json::to_value(res).unwrap_or(json!({})),
            StatusCode::OK,
        ),
        Err(JobError::LeaseConflict(m)) => json_err(m, StatusCode::CONFLICT, "LEASE_CONFLICT"),
        Err(e) => json_err(e.to_string(), StatusCode::BAD_REQUEST, "BAD_REQUEST"),
    }
}

pub async fn chapter_checkpoint(
    State(state): State<AppState>,
    Extension(node): Extension<NodeRow>,
    Path((task_id, chapter_id)): Path<(String, i64)>,
    Json(body): Json<Value>,
) -> Response {
    let lease_token = body
        .get("lease_token")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let pages_json = match body.get("pages").filter(|v| !v.is_null()) {
        Some(v) => {
            let pages: Vec<ht_core::Page> = match serde_json::from_value(v.clone()) {
                Ok(p) => p,
                Err(_) => return json_err("pages 格式无效", StatusCode::BAD_REQUEST, "BAD_REQUEST"),
            };
            if pages.len() > state.settings.max_chapter_pages {
                return json_err("pages 数量超出上限", StatusCode::BAD_REQUEST, "BAD_REQUEST");
            }
            serde_json::to_string(&pages).ok()
        }
        None => None,
    };
    let urls_json = match body.get("image_urls").filter(|v| !v.is_null()) {
        Some(v) => {
            let urls: Vec<String> = match serde_json::from_value(v.clone()) {
                Ok(u) => u,
                Err(_) => {
                    return json_err(
                        "image_urls 必须是字符串数组",
                        StatusCode::BAD_REQUEST,
                        "BAD_REQUEST",
                    )
                }
            };
            if urls.is_empty() || urls.len() > 5000 {
                return json_err("image_urls 数量无效", StatusCode::BAD_REQUEST, "BAD_REQUEST");
            }
            if !urls
                .iter()
                .all(|u| u.starts_with("http://") || u.starts_with("https://"))
            {
                return json_err(
                    "image_urls 必须是 HTTP(S) 链接",
                    StatusCode::BAD_REQUEST,
                    "BAD_REQUEST",
                );
            }
            serde_json::to_string(&urls).ok()
        }
        None => None,
    };
    match state.db.save_chapter_checkpoint(
        &task_id,
        &node.id,
        lease_token,
        chapter_id,
        pages_json.as_deref(),
        urls_json.as_deref(),
        state.settings.node_lease_seconds as f64,
    ) {
        Ok(res) => json_ok(
            serde_json::to_value(res).unwrap_or(json!({})),
            StatusCode::OK,
        ),
        Err(JobError::LeaseConflict(m)) => json_err(m, StatusCode::CONFLICT, "LEASE_CONFLICT"),
        Err(e) => json_err(e.to_string(), StatusCode::BAD_REQUEST, "BAD_REQUEST"),
    }
}

pub async fn complete_task(
    State(state): State<AppState>,
    Extension(node): Extension<NodeRow>,
    Path(task_id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let lease_token = body
        .get("lease_token")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let chapters: Option<Vec<CompleteChapterInput>> =
        body.get("chapters").and_then(|v| v.as_array()).map(|arr| {
            arr.iter()
                .filter_map(|e| {
                    let cid = e.get("chapter_id")?.as_i64()?;
                    Some(CompleteChapterInput {
                        chapter_id: cid,
                        pages: e.get("pages").cloned().filter(|v| !v.is_null()),
                        image_urls: e.get("image_urls").cloned().filter(|v| !v.is_null()),
                    })
                })
                .collect()
        });
    match state
        .db
        .complete_task_download(&task_id, &node.id, lease_token, chapters.as_deref())
    {
        Ok(task) => json_ok(
            json!({ "task_id": task.id, "status": task.status }),
            StatusCode::OK,
        ),
        Err(JobError::LeaseConflict(m)) => json_err(m, StatusCode::CONFLICT, "LEASE_CONFLICT"),
        Err(e) => json_err(e.to_string(), StatusCode::BAD_REQUEST, "BAD_REQUEST"),
    }
}

pub async fn fail_task(
    State(state): State<AppState>,
    Extension(node): Extension<NodeRow>,
    Path(task_id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let lease_token = body
        .get("lease_token")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let retryable = body
        .get("retryable")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let cancelled = body
        .get("cancelled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let delay = body
        .get("delay")
        .and_then(|v| v.as_f64())
        .filter(|d| d.is_finite())
        .map(|d| d.clamp(0.0, 300.0))
        .unwrap_or(0.0);
    let error_code = body
        .get("error_code")
        .and_then(|v| v.as_str())
        .unwrap_or("WORKER_ERROR");
    let error = body
        .get("error")
        .and_then(|v| v.as_str())
        .unwrap_or("工作节点下载失败");
    match state.db.fail_task_lease(
        &task_id,
        &node.id,
        lease_token,
        error_code,
        error,
        retryable,
        delay,
        cancelled,
        state.settings.retry_max_attempts,
        false,
    ) {
        Ok(task) => json_ok(
            json!({ "task_id": task.id, "status": task.status }),
            StatusCode::OK,
        ),
        Err(JobError::LeaseConflict(m)) => json_err(m, StatusCode::CONFLICT, "LEASE_CONFLICT"),
        Err(e) => json_err(e.to_string(), StatusCode::BAD_REQUEST, "BAD_REQUEST"),
    }
}

pub async fn presign_upload(
    State(state): State<AppState>,
    Extension(node): Extension<NodeRow>,
    Json(body): Json<Value>,
) -> Response {
    if !state.syncer.storage().is_cloud_enabled() {
        return json_err(
            "云端对象存储已禁用",
            StatusCode::FORBIDDEN,
            "CLOUD_DISABLED",
        );
    }
    let Some(ref s3) = state.s3 else {
        return json_err(
            "Master 未配置 S3/R2 对象存储",
            StatusCode::BAD_REQUEST,
            "S3_NOT_CONFIGURED",
        );
    };
    if !s3.is_configured() {
        return json_err(
            "Master 未配置 S3/R2 对象存储",
            StatusCode::BAD_REQUEST,
            "S3_NOT_CONFIGURED",
        );
    }

    let task_id = body
        .get("task_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let lease_token = body
        .get("lease_token")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let task = match state.db.verify_task_lease(task_id, &node.id, lease_token) {
        Ok(t) => t,
        Err(JobError::LeaseConflict(m)) => {
            return json_err(m, StatusCode::CONFLICT, "LEASE_CONFLICT")
        }
        Err(e) => return json_err(e.to_string(), StatusCode::BAD_REQUEST, "BAD_REQUEST"),
    };

    let snap: Value = serde_json::from_str(&task.snapshot).unwrap_or_default();
    let source = snap
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("jmcomic");
    let source_id = snap.get("source_id").and_then(|v| v.as_str()).unwrap_or("");
    if source_id.is_empty() {
        return json_err(
            "任务缺少有效 source_id",
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
        );
    }
    let storage_id = manga_storage_id(source, source_id);
    let version: String = {
        let v: String = lease_token
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .take(8)
            .collect();
        if v.is_empty() {
            "v1".to_string()
        } else {
            v
        }
    };

    let is_batch = body.get("items").is_some();
    let entries: Vec<&Value> = if let Some(arr) = body.get("items").and_then(|v| v.as_array()) {
        if arr.is_empty() || arr.len() > 100 {
            return json_err(
                "items 必须是 1-100 条上传请求",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            );
        }
        arr.iter().collect()
    } else {
        vec![&body]
    };

    let mut results = Vec::with_capacity(entries.len());
    for entry in entries {
        let ordinal = match entry.get("chapter_ordinal").and_then(|v| v.as_i64()) {
            Some(n) if (0..=100_000).contains(&n) => n,
            _ => {
                return json_err(
                    "预签名参数无效: chapter_ordinal",
                    StatusCode::BAD_REQUEST,
                    "BAD_REQUEST",
                )
            }
        };
        let page_token = match entry.get("page_token") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => {
                return json_err(
                    "预签名参数无效: page_token",
                    StatusCode::BAD_REQUEST,
                    "BAD_REQUEST",
                )
            }
        };
        let ext = entry
            .get("ext")
            .and_then(|v| v.as_str())
            .unwrap_or(".jpg")
            .trim()
            .to_ascii_lowercase();
        if !matches!(ext.as_str(), ".jpg" | ".jpeg" | ".png" | ".webp" | ".gif") {
            return json_err(
                format!("不支持的图片扩展名: {ext}"),
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            );
        }
        let key = match s3.build_key(&storage_id, ordinal, &page_token, &ext, &version) {
            Ok(k) => k,
            Err(e) => return json_err(e.to_string(), StatusCode::BAD_REQUEST, "BAD_REQUEST"),
        };
        match s3.generate_presigned_put(&key, &ext, 900) {
            Ok(signed) => results.push(serde_json::to_value(signed).unwrap_or(json!({}))),
            Err(e) => {
                return json_err(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR, "S3_ERROR")
            }
        }
    }

    if is_batch {
        json_ok(json!({ "items": results }), StatusCode::OK)
    } else {
        json_ok(
            results.into_iter().next().unwrap_or(json!({})),
            StatusCode::OK,
        )
    }
}

struct TempDirGuard(std::path::PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Receive a single raw page image streamed from a lightweight worker node,
/// validate & descramble (if JMComic) & optimize/slice on the Master host,
/// upload via Master's configured storage stack, and return the public URLs.
pub async fn upload_raw_page(
    State(state): State<AppState>,
    Extension(node): Extension<NodeRow>,
    Path((task_id, chapter_id, page_number)): Path<(String, i64, u32)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let lease_token = headers
        .get("x-lease-token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_string();
    if lease_token.is_empty() {
        return json_err(
            "缺少 X-Lease-Token 请求头",
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
        );
    }

    let segments: usize = match headers
        .get("x-descramble-segments")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => 0,
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) if n <= 20 => n,
            _ => {
                return json_err(
                    "X-Descramble-Segments 必须是 0-20 的整数",
                    StatusCode::BAD_REQUEST,
                    "BAD_REQUEST",
                )
            }
        },
    };

    let is_first_image = headers
        .get("x-is-first-image")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes"));

    let chapter_ordinal: i64 = match headers
        .get("x-chapter-ordinal")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => 1,
        Some(raw) => match raw.parse::<i64>() {
            Ok(n) if (0..=100_000).contains(&n) => n,
            _ => {
                return json_err(
                    "X-Chapter-Ordinal 超出有效范围",
                    StatusCode::BAD_REQUEST,
                    "BAD_REQUEST",
                )
            }
        },
    };

    let task = match state.db.verify_task_lease(&task_id, &node.id, &lease_token) {
        Ok(t) => t,
        Err(JobError::LeaseConflict(m)) => {
            return json_err(m, StatusCode::CONFLICT, "LEASE_CONFLICT")
        }
        Err(e) => return json_err(e.to_string(), StatusCode::BAD_REQUEST, "BAD_REQUEST"),
    };

    if page_number == 0 || page_number as usize > state.settings.max_chapter_pages {
        return json_err(
            "page_number 超出有效范围",
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
        );
    }

    let chapter_ok = state
        .db
        .chapters(task.manga_id)
        .map(|chs| chs.iter().any(|c| c.id == chapter_id))
        .unwrap_or(false);
    if !chapter_ok {
        return json_err(
            "章节不属于当前任务",
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
        );
    }

    let snap: Value = serde_json::from_str(&task.snapshot).unwrap_or_default();
    let source = snap
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("jmcomic");
    let source_id = snap.get("source_id").and_then(|v| v.as_str()).unwrap_or("");
    if source_id.is_empty() {
        return json_err(
            "任务缺少有效 source_id",
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
        );
    }
    let storage_id = manga_storage_id(source, source_id);
    let version: String = {
        let v: String = lease_token
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .take(8)
            .collect();
        if v.is_empty() {
            "v1".to_string()
        } else {
            v
        }
    };

    let raw_root = std::path::PathBuf::from(&state.settings.storage_root)
        .join("staging")
        .join("worker_raw");
    if let Err(e) = tokio::fs::create_dir_all(&raw_root).await {
        return json_err(
            format!("创建宿主机缓存目录失败: {e}"),
            StatusCode::INTERNAL_SERVER_ERROR,
            "FILESYSTEM",
        );
    }
    let job_rel = format!(
        "{task_id}-{chapter_id}-{page_number}-{}",
        Uuid::new_v4().simple()
    );
    let job_dir = match contained(&raw_root, &job_rel) {
        Ok(p) => p,
        Err(e) => return json_err(e.to_string(), StatusCode::BAD_REQUEST, "INVALID_PATH"),
    };
    if let Err(e) = tokio::fs::create_dir_all(&job_dir).await {
        return json_err(
            format!("创建图片临时目录失败: {e}"),
            StatusCode::INTERNAL_SERVER_ERROR,
            "FILESYSTEM",
        );
    }
    let _cleanup = TempDirGuard(job_dir.clone());

    let max_bytes = state.settings.max_page_bytes;
    let stem = format!("{page_number:06}");
    let part_path = job_dir.join(format!("{stem}.part"));
    let mut file = match tokio::fs::File::create(&part_path).await {
        Ok(f) => f,
        Err(e) => {
            return json_err(
                format!("创建临时图片文件失败: {e}"),
                StatusCode::INTERNAL_SERVER_ERROR,
                "FILESYSTEM",
            )
        }
    };

    let mut written: u64 = 0;
    let mut stream = body.into_data_stream();
    while let Some(chunk_res) = stream.next().await {
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(e) => {
                return json_err(
                    format!("读取节点上传图片流失败: {e}"),
                    StatusCode::BAD_REQUEST,
                    "NETWORK",
                )
            }
        };
        written = written.saturating_add(chunk.len() as u64);
        if written > max_bytes {
            return json_err(
                "图片超出大小限制",
                StatusCode::PAYLOAD_TOO_LARGE,
                "SIZE_LIMIT",
            );
        }
        if let Err(e) = file.write_all(&chunk).await {
            return json_err(
                format!("写入宿主机临时图片失败: {e}"),
                StatusCode::INTERNAL_SERVER_ERROR,
                "FILESYSTEM",
            );
        }
    }
    if written == 0 {
        return json_err("上传的图片为空", StatusCode::BAD_REQUEST, "BAD_IMAGE");
    }
    if let Err(e) = file.flush().await {
        return json_err(
            format!("刷新宿主机临时图片失败: {e}"),
            StatusCode::INTERNAL_SERVER_ERROR,
            "FILESYSTEM",
        );
    }
    drop(file);

    let policy = state.settings.image_policy();
    let max_pixels = policy.max_pixels;
    let dir_for_proc = job_dir.clone();
    let stem_for_proc = stem.clone();
    let processed = match tokio::task::spawn_blocking(move || {
        let ext = detect_image_ext(&part_path, max_bytes, max_pixels)?;
        let img_path = dir_for_proc.join(format!("{stem_for_proc}{ext}"));
        std::fs::rename(&part_path, &img_path).map_err(|e| {
            let _ = std::fs::remove_file(&part_path);
            JobError::job("FILESYSTEM", format!("保存原始图片失败: {e}"), false)
        })?;
        optimize_and_slice_page(
            &img_path,
            &dir_for_proc,
            &stem_for_proc,
            &policy,
            is_first_image,
            segments,
            if segments > 1 {
                Some(descramble_dynamic_image)
            } else {
                None
            },
        )
    })
    .await
    {
        Ok(Ok(files)) => files,
        Ok(Err(e)) => {
            let status = if e.code() == "SIZE_LIMIT" {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::BAD_REQUEST
            };
            return json_err(e.to_string(), status, e.code());
        }
        Err(e) => {
            return json_err(
                format!("宿主机图片处理线程异常: {e}"),
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL",
            )
        }
    };

    let total_slices = processed.len();
    let mut image_urls = Vec::with_capacity(total_slices);
    for (si, ufile) in processed.iter().enumerate() {
        let ext = ufile
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{e}"))
            .unwrap_or_else(|| ".jpg".to_string());
        let page_token = if total_slices == 1 {
            format!("{page_number:04}")
        } else {
            format!("{page_number:04}_{:02}", si + 1)
        };
        let s3_key = state
            .s3
            .as_ref()
            .filter(|s| s.is_configured())
            .and_then(|s3| {
                s3.build_key(&storage_id, chapter_ordinal, &page_token, &ext, &version)
                    .ok()
            });

        let url = if let Some(ref tg) = state.telegraph {
            match tg
                .upload_image_with_meta(
                    ufile,
                    Some(&storage_id),
                    Some(chapter_ordinal),
                    Some(&page_token),
                    Some(&version),
                    s3_key.as_deref(),
                )
                .await
            {
                Ok(u) => u,
                Err(e) => {
                    return json_err(
                        e.to_string(),
                        StatusCode::BAD_GATEWAY,
                        e.code(),
                    )
                }
            }
        } else {
            match state
                .syncer
                .storage()
                .upload_image(
                    ufile,
                    Some(&storage_id),
                    Some(chapter_ordinal),
                    Some(&page_token),
                    Some(&version),
                    s3_key.as_deref(),
                )
                .await
            {
                Ok(out) => match out.public_url {
                    Some(u) => u,
                    None => {
                        return json_err(
                            "存储上传成功但未返回公开访问 URL",
                            StatusCode::BAD_GATEWAY,
                            "STORAGE_URL_MISSING",
                        )
                    }
                },
                Err(e) => {
                    return json_err(e.to_string(), StatusCode::BAD_GATEWAY, e.code())
                }
            }
        };
        image_urls.push(url);
    }

    json_ok(json!({ "image_urls": image_urls }), StatusCode::OK)
}
