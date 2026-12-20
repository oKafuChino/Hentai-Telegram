use crate::{json_err, json_ok, AppState};
use axum::body::Body;
use axum::extract::{Extension, Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use ht_core::{manga_display_id, manga_storage_id, JobError};
use ht_db::{CompleteChapterInput, NodeRow};
use serde_json::{json, Value};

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

    let storage_cfg = if state
        .s3
        .as_ref()
        .map(|s| s.is_configured())
        .unwrap_or(false)
    {
        json!({ "mode": "presigned_s3" })
    } else {
        json!({ "mode": "http", "upload_url": state.settings.telegraph_upload_url })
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
    let pages_json = body
        .get("pages")
        .filter(|v| !v.is_null())
        .and_then(|v| serde_json::to_string(v).ok());
    let urls_json = body
        .get("image_urls")
        .filter(|v| !v.is_null())
        .and_then(|v| serde_json::to_string(v).ok());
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
    let delay = body.get("delay").and_then(|v| v.as_f64()).unwrap_or(0.0);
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
