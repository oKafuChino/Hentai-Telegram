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

fn effective_compress_on_master(state: &AppState) -> bool {
    state
        .db
        .get_worker_compress_on_master(state.settings.worker_compress_on_master)
}

fn effective_node_compress_on_master(state: &AppState, node: &NodeRow) -> bool {
    match node.compress_enabled {
        Some(true) => false,
        Some(false) => true,
        None => effective_compress_on_master(state),
    }
}

fn effective_node_compress_threads(node: &NodeRow) -> usize {
    node.compress_threads.unwrap_or(1).clamp(1, 16) as usize
}

fn worker_err(e: JobError) -> Response {
    match e {
        JobError::LeaseConflict(m) => json_err(m, StatusCode::CONFLICT, "LEASE_CONFLICT"),
        other if matches!(other.code(), "DB_ERROR" | "DB_LOCK") => {
            json_err(other.to_string(), StatusCode::INTERNAL_SERVER_ERROR, other.code())
        }
        other => json_err(other.to_string(), StatusCode::BAD_REQUEST, "BAD_REQUEST"),
    }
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
        Err(e) => worker_err(e),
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
    if (caps.is_some() || val.get("meta").map(|m| m.is_object()).unwrap_or(false))
        && ht_core::security::unix_now() - node.last_heartbeat_at >= 10.0
    {
        let _ = state.db.record_node_heartbeat(
            &node.id,
            if node.status == "DEGRADED" {
                "DEGRADED"
            } else {
                "ONLINE"
            },
            caps.as_deref(),
            val.get("meta").filter(|m| m.is_object()),
            None,
            None,
        );
    }

    let supports_sharding = val
        .get("supports_sharding")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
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

    if supports_sharding {
        match state.db.claim_shard(
            &node.id,
            caps.as_deref(),
            state.settings.node_lease_seconds as f64,
            90.0,
            10.0,
        ) {
            Ok(Some(sb)) => {
                let snap: Value =
                    serde_json::from_str(&sb.task.snapshot).unwrap_or_else(|_| json!({}));
                let source = sb
                    .task
                    .source
                    .clone()
                    .or_else(|| {
                        snap.get("source")
                            .and_then(|v| v.as_str())
                            .map(String::from)
                    })
                    .unwrap_or_else(|| "jmcomic".to_string());
                let source_id = sb
                    .task
                    .jm_id
                    .clone()
                    .or_else(|| {
                        snap.get("source_id")
                            .and_then(|v| v.as_str())
                            .map(String::from)
                    })
                    .unwrap_or_default();
                let pages_val: Value =
                    serde_json::from_str(&sb.shard.pages).unwrap_or_else(|_| json!([]));
                return json_ok(
                    json!({
                        "task": {
                            "id": sb.task.id,
                            "manga_id": sb.task.manga_id,
                            "source": source,
                            "source_id": source_id,
                            "display_id": if source_id.is_empty() { String::new() } else { manga_display_id(&source, &source_id) },
                            "snapshot": snap,
                            "attempts": sb.shard.attempts,
                            "lease_token": sb.shard.lease_token,
                            "lease_expires_at": sb.shard.lease_expires_at,
                        },
                        "shard": {
                            "id": sb.shard.id,
                            "chapter_id": sb.shard.chapter_id,
                            "chapter_ordinal": sb.shard.chapter_ordinal,
                            "shard_index": sb.shard.shard_index,
                            "total_shards": sb.total_shards,
                            "start_page": sb.shard.start_page,
                            "end_page": sb.shard.end_page,
                        },
                        "chapters": [{
                            "id": sb.chapter.id,
                            "source_id": sb.chapter.source_id,
                            "ordinal": sb.chapter.ordinal,
                            "title": sb.chapter.title,
                            "pages": pages_val,
                            "image_urls": Value::Null,
                            "telegraph_url": Value::Null,
                        }],
                        "policy": state.settings.image_policy(),
                        "storage": storage_cfg,
                        "compress_on_master": effective_node_compress_on_master(&state, &node),
                        "compress_threads": effective_node_compress_threads(&node),
                        "upload_to_master": true,
                        "lease_seconds": state.settings.node_lease_seconds,
                        "heartbeat_interval": state.settings.node_heartbeat_interval,
                    }),
                    StatusCode::OK,
                );
            }
            Ok(None) => {}
            Err(e) => {
                return json_err(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR, "DB_ERROR")
            }
        }
    }

    let shard_grace = if state
        .db
        .get_sharding_config(
            state.settings.experimental_shard_enabled,
            state.settings.experimental_shard_pages,
        )
        .enabled
    {
        ht_db::shards::SHARD_CLAIM_GRACE_SECONDS
    } else {
        0.0
    };
    let bundle = match state.db.claim_task_with_shard_grace(
        &node.id,
        caps.as_deref(),
        state.settings.node_lease_seconds as f64,
        &state.settings.node_dispatch_policy,
        90.0,
        10.0,
        shard_grace,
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
            "compress_on_master": effective_node_compress_on_master(&state, &node),
            "compress_threads": effective_node_compress_threads(&node),
            "upload_to_master": true,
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
    if let Some(shard_id) = body
        .get("shard_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return match state.db.renew_shard_lease(
            shard_id,
            &node.id,
            lease_token,
            state.settings.node_lease_seconds as f64,
        ) {
            Ok(res) => json_ok(
                serde_json::to_value(res).unwrap_or(json!({})),
                StatusCode::OK,
            ),
            Err(e) => worker_err(e),
        };
    }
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
        Err(e) => worker_err(e),
    }
}

fn validate_pages_field(val: &Value, max_pages: usize) -> Result<Value, &'static str> {
    let pages: Vec<ht_core::Page> =
        serde_json::from_value(val.clone()).map_err(|_| "pages 格式无效")?;
    if pages.len() > max_pages {
        return Err("pages 数量超出上限");
    }
    serde_json::to_value(&pages).map_err(|_| "pages 序列化失败")
}

fn validate_image_urls_field(val: &Value) -> Result<Value, &'static str> {
    let urls: Vec<String> =
        serde_json::from_value(val.clone()).map_err(|_| "image_urls 必须是字符串数组")?;
    if urls.is_empty() || urls.len() > 5000 {
        return Err("image_urls 数量无效");
    }
    let all_ok = urls.iter().all(|u| {
        if u.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return false;
        }
        url::Url::parse(u).is_ok_and(|p| {
            matches!(p.scheme(), "http" | "https")
                && p.host_str().is_some()
                && p.username().is_empty()
                && p.password().is_none()
        })
    });
    if !all_ok {
        return Err("image_urls 必须是有效的 HTTP(S) 链接");
    }
    serde_json::to_value(&urls).map_err(|_| "image_urls 序列化失败")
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
        Some(v) => match validate_pages_field(v, state.settings.max_chapter_pages) {
            Ok(norm) => serde_json::to_string(&norm).ok(),
            Err(msg) => return json_err(msg, StatusCode::BAD_REQUEST, "BAD_REQUEST"),
        },
        None => None,
    };
    let urls_json = match body.get("image_urls").filter(|v| !v.is_null()) {
        Some(v) => match validate_image_urls_field(v) {
            Ok(norm) => serde_json::to_string(&norm).ok(),
            Err(msg) => return json_err(msg, StatusCode::BAD_REQUEST, "BAD_REQUEST"),
        },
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
        Err(e) => worker_err(e),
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
    if let Some(shard_id) = body
        .get("shard_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let mut page_urls = std::collections::BTreeMap::new();
        let Some(map) = body.get("page_urls").and_then(|v| v.as_object()) else {
            return json_err(
                "分片完成请求缺少 page_urls 映射",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            );
        };
        if map.len() > state.settings.max_chapter_pages {
            return json_err(
                "page_urls 页数超出章节上限",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            );
        }
        for (k, v) in map {
            let Ok(pg) = k.parse::<u32>() else {
                return json_err("page_urls 键必须是页码", StatusCode::BAD_REQUEST, "BAD_REQUEST");
            };
            let validated = match validate_image_urls_field(v) {
                Ok(norm) => serde_json::from_value::<Vec<String>>(norm).unwrap_or_default(),
                Err(msg) => return json_err(msg, StatusCode::BAD_REQUEST, "BAD_REQUEST"),
            };
            page_urls.insert(pg, validated);
        }
        return match state
            .db
            .complete_shard(shard_id, &node.id, lease_token, &page_urls)
        {
            Ok((shard, all_ready)) => json_ok(
                json!({
                    "task_id": shard.task_id,
                    "shard_id": shard.id,
                    "status": shard.status,
                    "all_ready": all_ready,
                }),
                StatusCode::OK,
            ),
            Err(e) => worker_err(e),
        };
    }
    let chapters: Option<Vec<CompleteChapterInput>> = match body.get("chapters") {
        None | Some(Value::Null) => None,
        Some(Value::Array(arr)) => {
            if arr.len() > 2000 {
                return json_err(
                    "chapters 数量超出上限",
                    StatusCode::BAD_REQUEST,
                    "BAD_REQUEST",
                );
            }
            let mut validated = Vec::with_capacity(arr.len());
            for e in arr {
                let Some(cid) = e.get("chapter_id").and_then(|v| v.as_i64()) else {
                    return json_err(
                        "chapters 缺少有效 chapter_id",
                        StatusCode::BAD_REQUEST,
                        "BAD_REQUEST",
                    );
                };
                let pages = match e.get("pages").filter(|v| !v.is_null()) {
                    Some(v) => match validate_pages_field(v, state.settings.max_chapter_pages) {
                        Ok(norm) => Some(norm),
                        Err(msg) => return json_err(msg, StatusCode::BAD_REQUEST, "BAD_REQUEST"),
                    },
                    None => None,
                };
                let image_urls = match e.get("image_urls").filter(|v| !v.is_null()) {
                    Some(v) => match validate_image_urls_field(v) {
                        Ok(norm) => Some(norm),
                        Err(msg) => return json_err(msg, StatusCode::BAD_REQUEST, "BAD_REQUEST"),
                    },
                    None => None,
                };
                validated.push(CompleteChapterInput {
                    chapter_id: cid,
                    pages,
                    image_urls,
                });
            }
            Some(validated)
        }
        Some(_) => {
            return json_err(
                "chapters 必须是数组",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            );
        }
    };
    match state
        .db
        .complete_task_download(&task_id, &node.id, lease_token, chapters.as_deref())
    {
        Ok(task) => json_ok(
            json!({ "task_id": task.id, "status": task.status }),
            StatusCode::OK,
        ),
        Err(e) => worker_err(e),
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
    if let Some(shard_id) = body
        .get("shard_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return match state.db.fail_shard_lease(
            shard_id,
            &node.id,
            lease_token,
            error_code,
            error,
            retryable,
            delay,
            cancelled,
            state.settings.retry_max_attempts,
        ) {
            Ok(shard) => json_ok(
                json!({
                    "task_id": shard.task_id,
                    "shard_id": shard.id,
                    "status": shard.status,
                }),
                StatusCode::OK,
            ),
            Err(e) => worker_err(e),
        };
    }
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
        Err(e) => worker_err(e),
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
    let (shard_opt, task) = if let Some(shard_id) = body
        .get("shard_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match state.db.verify_shard_lease(shard_id, &node.id, lease_token) {
            Ok((shard, t)) => {
                if shard.task_id != task_id {
                    return json_err("分片与任务不匹配", StatusCode::BAD_REQUEST, "BAD_REQUEST");
                }
                (Some(shard), t)
            }
            Err(e) => return worker_err(e),
        }
    } else {
        match state.db.verify_task_lease(task_id, &node.id, lease_token) {
            Ok(t) => (None, t),
            Err(e) => return worker_err(e),
        }
    };
    if task.cancel_requested {
        return json_err("任务已请求取消", StatusCode::CONFLICT, "LEASE_CONFLICT");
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

    let valid_ordinals: std::collections::HashSet<i64> = match state.db.chapters(task.manga_id) {
        Ok(chs) => chs.into_iter().map(|c| c.ordinal).collect(),
        Err(e) => return json_err(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR, "DB_ERROR"),
    };

    let mut results = Vec::with_capacity(entries.len());
    for entry in entries {
        let ordinal = match entry.get("chapter_ordinal").and_then(|v| v.as_i64()) {
            Some(n) if valid_ordinals.contains(&n) => n,
            _ => {
                return json_err(
                    "预签名参数无效: chapter_ordinal 不属于当前任务",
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
        let mut parts = page_token.split('_');
        let base_page = parts.next().and_then(|s| s.parse::<i64>().ok());
        let slice_idx = parts.next().and_then(|s| s.parse::<u32>().ok());
        if parts.next().is_some()
            || !base_page.is_some_and(|p| p >= 1 && p <= state.settings.max_chapter_pages as i64)
            || (page_token.contains('_') && !slice_idx.is_some_and(|s| (1..=64).contains(&s)))
        {
            return json_err(
                "预签名参数无效: page_token 超出有效范围",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            );
        }
        if let Some(ref shard) = shard_opt {
            if ordinal != shard.chapter_ordinal {
                return json_err(
                    "预签名参数无效: 章节与当前分片不匹配",
                    StatusCode::BAD_REQUEST,
                    "BAD_REQUEST",
                );
            }
            match base_page {
                Some(p) if p >= shard.start_page && p <= shard.end_page => {}
                _ => {
                    return json_err(
                        "预签名参数无效: 页码超出当前分片范围",
                        StatusCode::BAD_REQUEST,
                        "BAD_REQUEST",
                    )
                }
            }
        }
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
        let dir = std::mem::take(&mut self.0);
        if dir.as_os_str().is_empty() {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(move || {
                let _ = std::fs::remove_dir_all(&dir);
            });
        } else {
            let _ = std::fs::remove_dir_all(&dir);
        }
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
    // Allow raw uploads if global offload is enabled or this node explicitly offloads to Master.
    if node.compress_enabled != Some(false)
        && !(node.compress_enabled.is_none() && effective_compress_on_master(&state))
    {
        return json_err(
            "宿主机未启用 WORKER_COMPRESS_ON_MASTER 卸载压缩",
            StatusCode::FORBIDDEN,
            "OFFLOAD_DISABLED",
        );
    }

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

    let shard_id = headers
        .get("x-shard-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    let task = if let Some(ref sid) = shard_id {
        match state.db.verify_shard_lease(sid, &node.id, &lease_token) {
            Ok((shard, t)) => {
                if shard.task_id != task_id
                    || shard.chapter_id != chapter_id
                    || (page_number as i64) < shard.start_page
                    || (page_number as i64) > shard.end_page
                {
                    return json_err(
                        "分片与上传页码不匹配",
                        StatusCode::BAD_REQUEST,
                        "BAD_REQUEST",
                    );
                }
                t
            }
            Err(e) => return worker_err(e),
        }
    } else {
        match state.db.verify_task_lease(&task_id, &node.id, &lease_token) {
            Ok(t) => t,
            Err(e) => return worker_err(e),
        }
    };
    if task.cancel_requested {
        return json_err("任务已请求取消", StatusCode::CONFLICT, "LEASE_CONFLICT");
    }

    if page_number == 0 || page_number as usize > state.settings.max_chapter_pages {
        return json_err(
            "page_number 超出有效范围",
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
        );
    }

    let chapters = match state.db.chapters(task.manga_id) {
        Ok(chs) => chs,
        Err(e) => return json_err(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR, "DB_ERROR"),
    };
    let min_ordinal = chapters.iter().map(|c| c.ordinal).min();
    let Some(chapter) = chapters.into_iter().find(|c| c.id == chapter_id) else {
        return json_err("章节不属于当前任务", StatusCode::BAD_REQUEST, "BAD_REQUEST");
    };
    // Always trust Master's DB chapter row instead of client-supplied X-Chapter-Ordinal / X-Is-First-Image.
    let chapter_ordinal = chapter.ordinal;
    let is_first_image = min_ordinal == Some(chapter_ordinal) && page_number == 1;

    let max_bytes = state.settings.max_page_bytes.min(8 * 1024 * 1024);
    if let Some(cl) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        if cl == 0 {
            return json_err("上传的图片为空", StatusCode::BAD_REQUEST, "BAD_IMAGE");
        }
        if cl > max_bytes {
            return json_err(
                "压缩图片切片超出大小限制 (8 MiB)",
                StatusCode::PAYLOAD_TOO_LARGE,
                "SIZE_LIMIT",
            );
        }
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

    let node_io_sem = {
        static NODE_SEMS: std::sync::OnceLock<
            std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Semaphore>>>,
        > = std::sync::OnceLock::new();
        let map = NODE_SEMS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() > 256 {
            guard.retain(|_, s| std::sync::Arc::strong_count(s) > 1);
        }
        guard
            .entry(node.id.clone())
            .or_insert_with(|| std::sync::Arc::new(tokio::sync::Semaphore::new(2)))
            .clone()
    };
    let _node_io_permit = match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        node_io_sem.acquire_owned(),
    )
    .await
    {
        Ok(Ok(p)) => p,
        _ => {
            return Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header(header::RETRY_AFTER, "2")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_string(&json!({
                        "ok": false,
                        "code": "BUSY",
                        "error": "当前节点并发上传过多，请稍后重试"
                    }))
                    .unwrap_or_default(),
                ))
                .unwrap_or_else(|_| StatusCode::TOO_MANY_REQUESTS.into_response());
        }
    };

    let io_permit = match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        state.raw_io_sem.clone().acquire_owned(),
    )
    .await
    {
        Ok(Ok(p)) => p,
        _ => {
            return Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header(header::RETRY_AFTER, "2")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_string(&json!({
                        "ok": false,
                        "code": "BUSY",
                        "error": "宿主机图片上传队列繁忙，请稍后重试"
                    }))
                    .unwrap_or_default(),
                ))
                .unwrap_or_else(|_| StatusCode::TOO_MANY_REQUESTS.into_response());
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
    let cleanup = TempDirGuard(job_dir.clone());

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
    let read_res = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        while let Some(chunk_res) = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            stream.next(),
        )
        .await
        .map_err(|_| {
            (
                "读取节点上传图片数据空闲超时".to_string(),
                StatusCode::REQUEST_TIMEOUT,
                "TIMEOUT",
            )
        })? {
            let chunk = chunk_res.map_err(|e| {
                (
                    format!("读取节点上传图片流失败: {e}"),
                    StatusCode::BAD_REQUEST,
                    "NETWORK",
                )
            })?;
            written = written.saturating_add(chunk.len() as u64);
            if written > max_bytes {
                return Err((
                    "图片超出大小限制".to_string(),
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "SIZE_LIMIT",
                ));
            }
            file.write_all(&chunk).await.map_err(|e| {
                (
                    format!("写入宿主机临时图片失败: {e}"),
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "FILESYSTEM",
                )
            })?;
        }
        Ok::<(), (String, StatusCode, &'static str)>(())
    })
    .await;
    match read_res {
        Ok(Ok(())) => {}
        Ok(Err((msg, status, code))) => return json_err(msg, status, code),
        Err(_) => {
            return json_err(
                "读取节点上传图片超时",
                StatusCode::REQUEST_TIMEOUT,
                "TIMEOUT",
            )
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
    drop(io_permit);

    // Narrow the CPU/RAM semaphore strictly to image decode/encode, and move both
    // the permit and TempDirGuard into spawn_blocking so a client disconnect cannot
    // delete job_dir or release the permit while image processing is still running.
    // Wait briefly for a free slot so concurrent worker nodes queue smoothly instead
    // of immediately failing with 429; honor live `local` node compress_threads override.
    let master_compress_limit = state
        .db
        .get_node("local")
        .ok()
        .flatten()
        .and_then(|n| n.compress_threads)
        .unwrap_or(state.settings.worker_compress_concurrency as i64)
        .clamp(1, 16) as usize;
    let permit = match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        state
            .raw_upload_limiter
            .clone()
            .acquire_limit(master_compress_limit),
    )
    .await
    {
        Ok(p) => p,
        Err(_) => {
            return Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header(header::RETRY_AFTER, "3")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_string(&json!({
                        "ok": false,
                        "code": "BUSY",
                        "error": "宿主机图片处理队列繁忙，请稍后重试"
                    }))
                    .unwrap_or_default(),
                ))
                .unwrap_or_else(|_| StatusCode::TOO_MANY_REQUESTS.into_response());
        }
    };

    let policy = state.settings.image_policy();
    let max_pixels = policy.max_pixels;
    let dir_for_proc = job_dir.clone();
    let stem_for_proc = stem.clone();
    let (processed, _cleanup) = match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let guard = cleanup;
        let ext = detect_image_ext(&part_path, max_bytes, max_pixels)?;
        let img_path = dir_for_proc.join(format!("{stem_for_proc}{ext}"));
        std::fs::rename(&part_path, &img_path).map_err(|e| {
            let _ = std::fs::remove_file(&part_path);
            JobError::job("FILESYSTEM", format!("保存原始图片失败: {e}"), false)
        })?;
        let files = optimize_and_slice_page(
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
        )?;
        Ok::<_, JobError>((files, guard))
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
                    let status = if e.retryable() {
                        StatusCode::BAD_GATEWAY
                    } else {
                        StatusCode::BAD_REQUEST
                    };
                    return json_err(e.to_string(), status, e.code());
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
                    let status = if e.retryable() {
                        StatusCode::BAD_GATEWAY
                    } else {
                        StatusCode::BAD_REQUEST
                    };
                    return json_err(e.to_string(), status, e.code());
                }
            }
        };
        image_urls.push(url);
    }

    json_ok(json!({ "image_urls": image_urls }), StatusCode::OK)
}

/// Receive a single already-compressed page (or slice) uploaded back from a worker node,
/// verify its image header & dimensions without re-encoding, and store it through Master's
/// configured storage stack (local disk, R2/S3, or dual-storage backup).
pub async fn upload_compressed_page(
    State(state): State<AppState>,
    Extension(node): Extension<NodeRow>,
    Path((task_id, chapter_id, page_number)): Path<(String, i64, u32)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if effective_node_compress_on_master(&state, &node) {
        return json_err(
            "该节点已配置为由宿主机压缩，禁止直接上传压缩图",
            StatusCode::FORBIDDEN,
            "OFFLOAD_DISABLED",
        );
    }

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

    let parse_u32_hdr = |name: &str, default: u32| -> Result<u32, &'static str> {
        match headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            None => Ok(default),
            Some(raw) => raw.parse::<u32>().map_err(|_| "切片请求头必须是正整数"),
        }
    };
    let slice_total = match parse_u32_hdr("x-slice-total", 1) {
        Ok(n) if (1..=64).contains(&n) => n,
        _ => {
            return json_err(
                "X-Slice-Total 必须是 1-64 的整数",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };
    let slice_index = match parse_u32_hdr("x-slice-index", 1) {
        Ok(n) if n >= 1 && n <= slice_total => n,
        _ => {
            return json_err(
                "X-Slice-Index 必须是 1 到 X-Slice-Total 之间的整数",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };

    let shard_id = headers
        .get("x-shard-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    let task = if let Some(ref sid) = shard_id {
        match state.db.verify_shard_lease(sid, &node.id, &lease_token) {
            Ok((shard, t)) => {
                if shard.task_id != task_id
                    || shard.chapter_id != chapter_id
                    || (page_number as i64) < shard.start_page
                    || (page_number as i64) > shard.end_page
                {
                    return json_err(
                        "分片与上传页码不匹配",
                        StatusCode::BAD_REQUEST,
                        "BAD_REQUEST",
                    );
                }
                t
            }
            Err(e) => return worker_err(e),
        }
    } else {
        match state.db.verify_task_lease(&task_id, &node.id, &lease_token) {
            Ok(t) => t,
            Err(e) => return worker_err(e),
        }
    };
    if task.cancel_requested {
        return json_err("任务已请求取消", StatusCode::CONFLICT, "LEASE_CONFLICT");
    }

    if page_number == 0 || page_number as usize > state.settings.max_chapter_pages {
        return json_err(
            "page_number 超出有效范围",
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
        );
    }

    let chapters = match state.db.chapters(task.manga_id) {
        Ok(chs) => chs,
        Err(e) => return json_err(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR, "DB_ERROR"),
    };
    let Some(chapter) = chapters.into_iter().find(|c| c.id == chapter_id) else {
        return json_err("章节不属于当前任务", StatusCode::BAD_REQUEST, "BAD_REQUEST");
    };
    let chapter_ordinal = chapter.ordinal;

    let max_bytes = state.settings.max_page_bytes.min(8 * 1024 * 1024);
    if let Some(cl) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        if cl == 0 {
            return json_err("上传的图片为空", StatusCode::BAD_REQUEST, "BAD_IMAGE");
        }
        if cl > max_bytes {
            return json_err(
                "压缩图片切片超出大小限制 (8 MiB)",
                StatusCode::PAYLOAD_TOO_LARGE,
                "SIZE_LIMIT",
            );
        }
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

    let io_permit = match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        state.raw_io_sem.clone().acquire_owned(),
    )
    .await
    {
        Ok(Ok(p)) => p,
        _ => {
            return Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header(header::RETRY_AFTER, "2")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_string(&json!({
                        "ok": false,
                        "code": "BUSY",
                        "error": "宿主机压缩图上传队列繁忙，请稍后重试"
                    }))
                    .unwrap_or_default(),
                ))
                .unwrap_or_else(|_| StatusCode::TOO_MANY_REQUESTS.into_response());
        }
    };

    let upload_root = std::path::PathBuf::from(&state.settings.storage_root)
        .join("staging")
        .join("worker_compressed");
    if let Err(e) = tokio::fs::create_dir_all(&upload_root).await {
        return json_err(
            format!("创建宿主机缓存目录失败: {e}"),
            StatusCode::INTERNAL_SERVER_ERROR,
            "FILESYSTEM",
        );
    }
    let job_rel = format!(
        "{task_id}-{chapter_id}-{page_number}-{slice_index}-{}",
        Uuid::new_v4().simple()
    );
    let job_dir = match contained(&upload_root, &job_rel) {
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
    let cleanup = TempDirGuard(job_dir.clone());

    let stem = if slice_total <= 1 {
        format!("{page_number:06}")
    } else {
        format!("{page_number:06}_{slice_index:02}")
    };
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
    let read_res = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        while let Some(chunk_res) = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            stream.next(),
        )
        .await
        .map_err(|_| {
            (
                "读取节点上传图片数据空闲超时".to_string(),
                StatusCode::REQUEST_TIMEOUT,
                "TIMEOUT",
            )
        })? {
            let chunk = chunk_res.map_err(|e| {
                (
                    format!("读取节点上传压缩图流失败: {e}"),
                    StatusCode::BAD_REQUEST,
                    "NETWORK",
                )
            })?;
            written = written.saturating_add(chunk.len() as u64);
            if written > max_bytes {
                return Err((
                    "图片超出大小限制".to_string(),
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "SIZE_LIMIT",
                ));
            }
            file.write_all(&chunk).await.map_err(|e| {
                (
                    format!("写入宿主机临时图片失败: {e}"),
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "FILESYSTEM",
                )
            })?;
        }
        Ok::<(), (String, StatusCode, &'static str)>(())
    })
    .await;
    match read_res {
        Ok(Ok(())) => {}
        Ok(Err((msg, status, code))) => return json_err(msg, status, code),
        Err(_) => {
            return json_err(
                "读取节点上传压缩图超时",
                StatusCode::REQUEST_TIMEOUT,
                "TIMEOUT",
            )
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
    drop(io_permit);

    let max_pixels = state.settings.max_pixels;
    let dir_for_check = job_dir.clone();
    let stem_for_check = stem.clone();
    let (img_path, ext, _cleanup) = match tokio::task::spawn_blocking(move || {
        let guard = cleanup;
        let ext = detect_image_ext(&part_path, max_bytes, max_pixels)?;
        let final_path = dir_for_check.join(format!("{stem_for_check}{ext}"));
        std::fs::rename(&part_path, &final_path).map_err(|e| {
            let _ = std::fs::remove_file(&part_path);
            JobError::job("FILESYSTEM", format!("保存压缩图片失败: {e}"), false)
        })?;
        Ok::<_, JobError>((final_path, ext.to_string(), guard))
    })
    .await
    {
        Ok(Ok(v)) => v,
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
                format!("校验压缩图片线程异常: {e}"),
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL",
            )
        }
    };

    let page_token = if slice_total <= 1 {
        format!("{page_number:04}")
    } else {
        format!("{page_number:04}_{slice_index:02}")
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
                &img_path,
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
                let status = if e.retryable() {
                    StatusCode::BAD_GATEWAY
                } else {
                    StatusCode::BAD_REQUEST
                };
                return json_err(e.to_string(), status, e.code());
            }
        }
    } else {
        match state
            .syncer
            .storage()
            .upload_image(
                &img_path,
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
                let status = if e.retryable() {
                    StatusCode::BAD_GATEWAY
                } else {
                    StatusCode::BAD_REQUEST
                };
                return json_err(e.to_string(), status, e.code());
            }
        }
    };

    json_ok(json!({ "image_urls": [url] }), StatusCode::OK)
}
