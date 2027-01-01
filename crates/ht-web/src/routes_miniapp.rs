use crate::auth::TgSession;
use crate::{json_err, json_ok, AppState};
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::Json;
use chrono::Local;
use ht_bot::{
    batch_cancel_markup, build_library_excel, describe_batch, format_library_summary,
    MAX_BATCH_ITEMS,
};
use ht_core::reference::{original_work_url, parse_batch_lines, resolve_submission_reference};
use ht_core::security::html_escape;
use ht_core::{
    manga_display_id, normalize_source_alias, normalize_tags, JobError, GALLERY_SOURCES,
};
use ht_db::{BatchRow, MangaPatch, NodeConfigPatch, TaskRow};
use ht_service::diagnostics::read_disk_usage;
use ht_storage::{StorageConfigPatch, StorageTarget, SyncDirection};
use ht_tg_api::channel_post_link;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;

fn format_task_summary(task: &TaskRow, channel_id: &str) -> Value {
    let snap: Value = serde_json::from_str(&task.snapshot).unwrap_or_default();
    let source = task
        .source
        .as_deref()
        .or_else(|| snap.get("source").and_then(|v| v.as_str()))
        .unwrap_or("jmcomic");
    let source_id = task
        .jm_id
        .as_deref()
        .or_else(|| snap.get("source_id").and_then(|v| v.as_str()))
        .unwrap_or("");
    let title = task
        .title
        .as_deref()
        .or_else(|| snap.get("title").and_then(|v| v.as_str()))
        .unwrap_or("");
    let c_link = task
        .channel_message_id
        .filter(|_| !channel_id.trim().is_empty())
        .map(|mid| channel_post_link(channel_id, mid));
    json!({
        "id": task.id,
        "manga_id": task.manga_id,
        "source": source,
        "source_id": source_id,
        "display_id": if source_id.is_empty() { String::new() } else { manga_display_id(source, source_id) },
        "title": title,
        "status": task.status,
        "phase": task.phase,
        "progress": task.progress,
        "error_code": task.error_code,
        "error": task.error,
        "channel_message_id": task.channel_message_id,
        "channel_link": c_link,
        "assigned_node_id": task.assigned_node_id,
        "assigned_node_name": task.assigned_node_name,
        "created_at": task.created_at,
        "updated_at": task.updated_at,
    })
}

fn serialize_batch(batch: &BatchRow, state: &AppState) -> Value {
    let items: Vec<Value> = serde_json::from_str(&batch.items).unwrap_or_default();
    let task_ids: Vec<String> = items
        .iter()
        .filter_map(|it| it.get("task_id").and_then(|v| v.as_str()).map(String::from))
        .collect();
    let tasks = state.db.get_tasks_by_ids(&task_ids).unwrap_or_default();
    serialize_batch_with_tasks(batch, &items, &tasks, &state.settings.telegram_channel_id)
}

fn serialize_batch_with_tasks(
    batch: &BatchRow,
    items: &[Value],
    tasks: &std::collections::BTreeMap<String, ht_db::TaskRow>,
    ch_id_raw: &str,
) -> Value {
    let ch_id = ch_id_raw.trim();

    let (mut pending, mut queued, mut skipped, mut sub_failed) = (0usize, 0, 0, 0);
    let (mut completed, mut active, mut failed, mut cancelled) = (0usize, 0, 0, 0);
    let mut enriched = Vec::with_capacity(items.len());

    for (idx, entry) in items.iter().enumerate() {
        let st = entry
            .get("state")
            .and_then(|v| v.as_str())
            .unwrap_or("pending");
        let tid = entry.get("task_id").and_then(|v| v.as_str());
        let task = tid.and_then(|id| tasks.get(id));
        let source = task
            .and_then(|t| t.source.as_deref())
            .or_else(|| entry.get("source").and_then(|v| v.as_str()))
            .unwrap_or("");
        let source_id = task
            .and_then(|t| t.jm_id.as_deref())
            .or_else(|| entry.get("source_id").and_then(|v| v.as_str()))
            .unwrap_or("");
        let display_id = if !source.is_empty() && !source_id.is_empty() {
            manga_display_id(source, source_id)
        } else {
            entry
                .get("raw")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        let title = task
            .and_then(|t| t.title.as_deref())
            .or_else(|| entry.get("title").and_then(|v| v.as_str()))
            .unwrap_or("");
        let task_status = task.map(|t| t.status.as_str());
        let c_link = task
            .and_then(|t| t.channel_message_id)
            .filter(|_| !ch_id.is_empty())
            .map(|mid| channel_post_link(ch_id, mid));

        match st {
            "pending" => pending += 1,
            "skipped" => skipped += 1,
            "failed" => sub_failed += 1,
            _ => {
                queued += 1;
                match task_status {
                    Some("COMPLETED") => completed += 1,
                    Some("FAILED") => failed += 1,
                    Some("CANCELLED") => cancelled += 1,
                    Some(_) => active += 1,
                    None => {}
                }
            }
        }
        enriched.push(json!({
            "index": idx + 1,
            "raw": entry.get("raw").and_then(|v| v.as_str()).unwrap_or(""),
            "source": source,
            "source_id": source_id,
            "display_id": display_id,
            "title": title,
            "state": st,
            "reason": entry.get("reason").and_then(|v| v.as_str()).unwrap_or(""),
            "task_id": tid,
            "task_status": task_status,
            "assigned_node_id": task.and_then(|t| t.assigned_node_id.clone()),
            "assigned_node_name": task.and_then(|t| t.assigned_node_name.clone()),
            "progress": task.map(|t| t.progress.as_str()).unwrap_or(""),
            "error": task.and_then(|t| t.error.as_deref()).unwrap_or(""),
            "channel_link": c_link,
        }));
    }

    let has_active = batch.submit_state == "SUBMITTING" || active > 0;
    json!({
        "id": batch.id,
        "user_id": batch.user_id,
        "completed": batch.completed,
        "submit_state": batch.submit_state,
        "submit_progress": batch.submit_progress,
        "has_active": has_active,
        "stats": {
            "total": items.len(), "pending": pending, "queued": queued, "skipped": skipped,
            "submit_failed": sub_failed, "completed": completed, "active": active,
            "failed": failed, "cancelled": cancelled,
        },
        "items": enriched,
        "created_at": batch.created_at,
        "updated_at": batch.updated_at,
    })
}

pub async fn get_me(
    State(state): State<AppState>,
    Extension(sess): Extension<TgSession>,
) -> Response {
    let ch = state.settings.telegram_channel_id.trim();
    let ch_url = ch.strip_prefix('@').map(|u| format!("https://t.me/{u}"));
    let storage = state.syncer.storage();
    let (cfg, primary, backup) = storage.snapshot_config();
    let mode = match (primary, backup) {
        (_, Some(_)) => "dual",
        (StorageTarget::Cloud, None) => "cloud",
        (StorageTarget::Local, None) => "local",
    };
    json_ok(
        json!({
            "user": sess.user,
            "channel_id": ch,
            "channel_url": ch_url,
            "send_bot_notifications": state.settings.miniapp_send_bot_notifications,
            "r2_configured": state.s3.as_ref().map(|s| s.is_configured()).unwrap_or(false),
            "storage_mode": mode,
            "storage_primary": primary.as_str(),
            "storage_backup": backup.map(|b| b.as_str()),
            "local_storage_enabled": cfg.local_enabled,
            "cloud_storage_enabled": cfg.cloud_enabled,
            "updater_configured": state.updater.is_some(),
            "git_revision": state.inspector.git_revision(),
            "max_batch_items": MAX_BATCH_ITEMS,
            "features": {
                "multi_node": state.settings.multi_node_enabled,
                "multi_storage": true,
                "metadata_edit": true,
            }
        }),
        StatusCode::OK,
    )
}

pub async fn get_overview(State(state): State<AppState>) -> Response {
    let stats = state.db.overview_stats().ok();
    let local_node = state.inspector.collect_local_snapshot().await;
    let recent: Vec<Value> = state
        .db
        .list_tasks(10, false)
        .unwrap_or_default()
        .iter()
        .map(|t| format_task_summary(t, &state.settings.telegram_channel_id))
        .collect();
    json_ok(
        json!({
            "stats": stats,
            "local_node": local_node,
            "recent_tasks": recent,
        }),
        StatusCode::OK,
    )
}

pub async fn preview_batch(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let text = match body.get("text") {
        Some(Value::String(s)) => s.as_str(),
        None | Some(Value::Null) => "",
        Some(_) => {
            return json_err("text 必须是字符串", StatusCode::BAD_REQUEST, "BAD_REQUEST")
        }
    };
    let force_opt = match body.get("force") {
        Some(Value::Bool(b)) => *b,
        None | Some(Value::Null) => false,
        Some(_) => {
            return json_err("force 必须是布尔值", StatusCode::BAD_REQUEST, "BAD_REQUEST")
        }
    };
    let raw_src = match body.get("gallery_source") {
        Some(Value::String(s)) => s.trim(),
        None | Some(Value::Null) => "",
        Some(_) => {
            return json_err(
                "gallery_source 必须是字符串",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };
    let gallery_source = if raw_src.is_empty() {
        None
    } else {
        match normalize_source_alias(raw_src) {
            Some("jmcomic") => None,
            Some(s) => Some(s),
            None => {
                return json_err(
                    format!("不支持的图源: {raw_src}"),
                    StatusCode::BAD_REQUEST,
                    "BAD_REQUEST",
                )
            }
        }
    };
    let (items, global_force) = parse_batch_lines(text);
    let eff_global = force_opt || global_force;
    let mut seen = HashSet::new();
    let mut resolved = Vec::with_capacity(items.len().min(MAX_BATCH_ITEMS));
    let mut lookup_pairs: Vec<(String, String)> = Vec::new();
    let mut lookup_seen = HashSet::new();

    for (raw_ref, line_force) in items.iter().take(MAX_BATCH_ITEMS) {
        let eff_force = eff_global || *line_force;
        match resolve_submission_reference(raw_ref, gallery_source, &state.service.domains) {
            Err(e) => {
                resolved.push((raw_ref.as_str(), eff_force, Err(e), false));
            }
            Ok((src, sid, canon)) => {
                let key = (src.clone(), sid.clone());
                let is_dup = !seen.insert(key.clone());
                if !is_dup && lookup_seen.insert(key.clone()) {
                    lookup_pairs.push(key);
                }
                resolved.push((raw_ref.as_str(), eff_force, Ok((src, sid, canon)), is_dup));
            }
        }
    }

    let status_map = state
        .db
        .latest_task_statuses(&lookup_pairs)
        .unwrap_or_default();

    let mut out = Vec::with_capacity(resolved.len());
    let (mut valid_cnt, mut dup_cnt, mut inv_cnt) = (0usize, 0, 0);
    for (idx, (raw_ref, eff_force, res, is_dup)) in resolved.into_iter().enumerate() {
        match res {
            Err(e) => {
                inv_cnt += 1;
                out.push(json!({
                    "index": idx + 1, "raw": raw_ref.chars().take(120).collect::<String>(),
                    "valid": false, "duplicate": false, "force": eff_force,
                    "source": gallery_source.unwrap_or(""), "source_id": "",
                    "display_id": raw_ref.chars().take(40).collect::<String>(),
                    "existing_status": Value::Null, "reason": e,
                }));
            }
            Ok((src, sid, canon)) => {
                if is_dup {
                    dup_cnt += 1;
                } else {
                    valid_cnt += 1;
                }
                let existing_status = status_map.get(&(src.clone(), sid.clone())).cloned();
                let is_active = existing_status.as_deref().is_some_and(|s| {
                    !matches!(s, "COMPLETED" | "FAILED" | "CANCELLED")
                });
                let reason = if is_dup {
                    "批内重复，将跳过"
                } else if is_active {
                    "已有进行中任务，将跳过"
                } else if existing_status.as_deref() == Some("COMPLETED") && !eff_force {
                    "已在库中（未启用 force 将跳过）"
                } else {
                    ""
                };
                out.push(json!({
                    "index": idx + 1, "raw": raw_ref.chars().take(120).collect::<String>(),
                    "valid": true, "duplicate": is_dup, "force": eff_force,
                    "source": src, "source_id": sid, "display_id": manga_display_id(&src, &sid),
                    "canonical_ref": canon, "existing_status": existing_status, "reason": reason,
                }));
            }
        }
    }

    json_ok(
        json!({
            "total": items.len(),
            "exceeds_limit": items.len() > MAX_BATCH_ITEMS,
            "max_items": MAX_BATCH_ITEMS,
            "global_force": eff_global,
            "valid_count": valid_cnt,
            "duplicate_count": dup_cnt,
            "invalid_count": inv_cnt,
            "items": out,
        }),
        StatusCode::OK,
    )
}

pub async fn create_batch(
    State(state): State<AppState>,
    Extension(sess): Extension<TgSession>,
    Json(body): Json<Value>,
) -> Response {
    let text = match body.get("text") {
        Some(Value::String(s)) => s.as_str(),
        None | Some(Value::Null) => "",
        Some(_) => return json_err("text 必须是字符串", StatusCode::BAD_REQUEST, "BAD_REQUEST"),
    };
    let force = match body.get("force") {
        Some(Value::Bool(b)) => *b,
        None | Some(Value::Null) => false,
        Some(_) => return json_err("force 必须是布尔值", StatusCode::BAD_REQUEST, "BAD_REQUEST"),
    };
    let notify_bot = match body.get("notify_bot") {
        Some(Value::Bool(b)) => *b,
        None | Some(Value::Null) => state.settings.miniapp_send_bot_notifications,
        Some(_) => {
            return json_err(
                "notify_bot 必须是布尔值",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };
    let raw_src = match body.get("gallery_source") {
        Some(Value::String(s)) => s.trim(),
        None | Some(Value::Null) => "",
        Some(_) => {
            return json_err(
                "gallery_source 必须是字符串",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };
    let gallery_source = if raw_src.is_empty() {
        None
    } else {
        match normalize_source_alias(raw_src) {
            Some("jmcomic") => None,
            Some(s) => Some(s.to_string()),
            None => {
                return json_err(
                    format!("不支持的图源: {raw_src}"),
                    StatusCode::BAD_REQUEST,
                    "BAD_REQUEST",
                )
            }
        }
    };

    let (items, global_force) = parse_batch_lines(text);
    let eff_global = force || global_force;
    if items.is_empty() {
        return json_err(
            "请至少输入一条有效漫画 ID 或链接",
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
        );
    }
    if items.len() > MAX_BATCH_ITEMS {
        return json_err(
            format!(
                "批量数量超出上限：单次最多 {MAX_BATCH_ITEMS} 条，当前共 {} 条",
                items.len()
            ),
            StatusCode::BAD_REQUEST,
            "BATCH_LIMIT_EXCEEDED",
        );
    }

    let initial: Vec<Value> = items
        .iter()
        .map(|(r, _)| {
            json!({
                "raw": r.chars().take(120).collect::<String>(),
                "source": gallery_source.as_deref().unwrap_or(""),
                "source_id": "", "title": "", "state": "pending",
                "task_id": Value::Null, "reason": "等待解析入队",
            })
        })
        .collect();
    let initial_json = serde_json::to_string(&initial).unwrap_or_else(|_| "[]".to_string());
    let batch_row = match state.db.create_batch(
        sess.user_id,
        sess.user_id,
        None,
        &initial_json,
        false,
        "SUBMITTING",
        &format!("0/{}", items.len()),
    ) {
        Ok(b) => b,
        Err(e) => return json_err(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR, "DB_ERROR"),
    };
    let bid = batch_row.id.clone();
    let uid = sess.user_id;
    let st = state.clone();

    tokio::spawn(async move {
        let total = items.len();
        let mut bot_mid: Option<i64> = None;
        if notify_bot {
            if let Some(ref tg) = st.tg {
                if let Ok(sent) = tg
                    .send_message(
                        &json!(uid),
                        &format!("⏳ <b>已通过管理面板发起批量下载</b>\n正在解析并提交 <b>{total}</b> 个任务 (0/{total})..."),
                        Some("HTML"),
                        None,
                        None,
                        false,
                    )
                    .await
                {
                    bot_mid = Some(sent.message_id);
                    let _ = st.db.update_batch(&bid, bot_mid, None, None, None, None);
                }
            }
        }

        let mut working = initial;
        let mut seen = HashSet::new();
        let mut queued = HashSet::new();
        let mut last_flush = std::time::Instant::now();
        for (idx, (raw_ref, line_force)) in items.iter().enumerate() {
            let eff_force = eff_global || *line_force;
            match resolve_submission_reference(
                raw_ref,
                gallery_source.as_deref(),
                &st.service.domains,
            ) {
                Err(e) => {
                    working[idx] = json!({
                        "raw": raw_ref.chars().take(120).collect::<String>(),
                        "source": gallery_source.as_deref().unwrap_or(""),
                        "source_id": "", "title": "", "state": "failed",
                        "task_id": Value::Null, "reason": e.chars().take(200).collect::<String>(),
                    });
                }
                Ok((src, sid, canon)) => {
                    let key = (src.clone(), sid.clone());
                    if seen.contains(&key) && (queued.contains(&key) || !eff_force) {
                        working[idx] = json!({
                            "raw": raw_ref.chars().take(120).collect::<String>(),
                            "source": src, "source_id": sid, "title": "",
                            "state": "skipped", "task_id": Value::Null, "reason": "批内重复，已跳过",
                        });
                    } else {
                        seen.insert(key.clone());
                        let sub = if GALLERY_SOURCES.contains(&src.as_str()) {
                            st.service
                                .download_gallery(&canon, &src, uid, uid, None, eff_force)
                                .await
                        } else {
                            st.service.download(&canon, uid, uid, None, eff_force).await
                        };
                        match sub {
                            Ok(task) => {
                                let snap: Value =
                                    serde_json::from_str(&task.snapshot).unwrap_or_default();
                                queued.insert(key);
                                working[idx] = json!({
                                    "raw": raw_ref.chars().take(120).collect::<String>(),
                                    "source": snap.get("source").and_then(|v| v.as_str()).unwrap_or(&src),
                                    "source_id": snap.get("source_id").and_then(|v| v.as_str()).unwrap_or(&sid),
                                    "title": snap.get("title").and_then(|v| v.as_str()).unwrap_or("").chars().take(200).collect::<String>(),
                                    "state": "queued", "task_id": task.id, "reason": "",
                                });
                            }
                            Err(JobError::SubmissionSkipped(msg)) => {
                                working[idx] = json!({
                                    "raw": raw_ref.chars().take(120).collect::<String>(),
                                    "source": src, "source_id": sid, "title": "",
                                    "state": "skipped", "task_id": Value::Null, "reason": msg.chars().take(200).collect::<String>(),
                                });
                            }
                            Err(e) => {
                                working[idx] = json!({
                                    "raw": raw_ref.chars().take(120).collect::<String>(),
                                    "source": src, "source_id": sid, "title": "",
                                    "state": "failed", "task_id": Value::Null, "reason": e.to_string().chars().take(200).collect::<String>(),
                                });
                            }
                        }
                    }
                }
            }
            if (idx + 1) % 5 == 0 || last_flush.elapsed() >= std::time::Duration::from_secs(1) {
                let w_json = serde_json::to_string(&working).unwrap_or_else(|_| "[]".to_string());
                if let Err(e) = st.db.update_batch(
                    &bid,
                    None,
                    Some(&w_json),
                    None,
                    None,
                    Some(&format!("{}/{total}", idx + 1)),
                ) {
                    tracing::warn!(batch = %bid, error = %e, "batch_progress_update_failed");
                }
                last_flush = std::time::Instant::now();
            }
        }

        let qids: Vec<String> = working
            .iter()
            .filter_map(|x| x.get("task_id").and_then(|v| v.as_str()).map(String::from))
            .collect();
        let tmap = st.db.get_tasks_by_ids(&qids).unwrap_or_default();
        let (text_html, has_active) =
            describe_batch(&working, &tmap, &st.settings.telegram_channel_id);
        let w_json = serde_json::to_string(&working).unwrap_or_else(|_| "[]".to_string());
        if let Err(e) = st.db.update_batch(
            &bid,
            None,
            Some(&w_json),
            Some(!has_active),
            Some("READY"),
            Some(&format!("{total}/{total}")),
        ) {
            tracing::error!(batch = %bid, error = %e, "batch_final_update_failed");
        }
        if let (Some(mid), Some(tg)) = (bot_mid, st.tg.as_ref()) {
            let markup = if has_active {
                Some(batch_cancel_markup(&bid))
            } else {
                None
            };
            let _ = tg
                .edit_message_text(uid, mid, &text_html, Some("HTML"), markup.as_ref())
                .await;
        }
    });

    json_ok(serialize_batch(&batch_row, &state), StatusCode::ACCEPTED)
}

#[derive(Deserialize)]
pub struct BatchListQuery {
    status: Option<String>,
    page: Option<i64>,
    page_size: Option<i64>,
}

pub async fn list_batches(
    State(state): State<AppState>,
    Query(q): Query<BatchListQuery>,
) -> Response {
    let active_only = match q
        .status
        .as_deref()
        .unwrap_or("all")
        .to_ascii_lowercase()
        .as_str()
    {
        "active" => Some(true),
        "history" => Some(false),
        _ => None,
    };
    let page = q.page.unwrap_or(1).clamp(1, 1_000_000);
    let page_size = q.page_size.unwrap_or(20).clamp(1, 50);
    match state
        .db
        .list_batches(active_only, page_size, (page - 1) * page_size)
    {
        Ok((rows, total)) => {
            let parsed_rows: Vec<Vec<Value>> = rows
                .iter()
                .map(|b| serde_json::from_str(&b.items).unwrap_or_default())
                .collect();
            let all_task_ids: Vec<String> = parsed_rows
                .iter()
                .flat_map(|items| {
                    items
                        .iter()
                        .filter_map(|it| it.get("task_id").and_then(|v| v.as_str()).map(String::from))
                })
                .collect();
            let tasks = state.db.get_tasks_by_ids(&all_task_ids).unwrap_or_default();
            let items: Vec<Value> = rows
                .iter()
                .zip(parsed_rows.iter())
                .map(|(b, parsed)| {
                    serialize_batch_with_tasks(
                        b,
                        parsed,
                        &tasks,
                        &state.settings.telegram_channel_id,
                    )
                })
                .collect();
            let total_pages = if total > 0 {
                (total + page_size - 1) / page_size
            } else {
                1
            };
            json_ok(
                json!({ "items": items, "total": total, "page": page, "page_size": page_size, "total_pages": total_pages }),
                StatusCode::OK,
            )
        }
        Err(e) => json_err(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR, "DB_ERROR"),
    }
}

pub async fn get_batch(State(state): State<AppState>, Path(batch_id): Path<String>) -> Response {
    match state.db.get_batch(&batch_id) {
        Ok(Some(b)) => json_ok(serialize_batch(&b, &state), StatusCode::OK),
        Ok(None) => json_err("批次不存在", StatusCode::NOT_FOUND, "NOT_FOUND"),
        Err(e) => json_err(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR, "DB_ERROR"),
    }
}

pub async fn cancel_batch(
    State(state): State<AppState>,
    Extension(sess): Extension<TgSession>,
    Path(batch_id): Path<String>,
) -> Response {
    match state.service.cancel_batch(&batch_id, sess.user_id) {
        Ok(cnt) => json_ok(
            json!({ "batch_id": batch_id, "cancelled_count": cnt }),
            StatusCode::OK,
        ),
        Err(e) => {
            if matches!(e.code(), "DB_ERROR" | "DB_LOCK") {
                json_err(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR, e.code())
            } else if e.to_string().contains("不存在") {
                json_err(e.to_string(), StatusCode::NOT_FOUND, "NOT_FOUND")
            } else {
                json_err(e.to_string(), StatusCode::BAD_REQUEST, "BAD_REQUEST")
            }
        }
    }
}

#[derive(Deserialize)]
pub struct TaskListQuery {
    active_only: Option<String>,
    limit: Option<i64>,
}

pub async fn list_tasks(
    State(state): State<AppState>,
    Extension(sess): Extension<TgSession>,
    Query(q): Query<TaskListQuery>,
) -> Response {
    let active_only = matches!(
        q.active_only
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes"
    );
    let limit = q.limit.unwrap_or(50).clamp(1, 100);
    match state.service.list_tasks(sess.user_id, limit, active_only) {
        Ok(rows) => {
            let items: Vec<Value> = rows
                .iter()
                .map(|r| format_task_summary(r, &state.settings.telegram_channel_id))
                .collect();
            json_ok(Value::Array(items), StatusCode::OK)
        }
        Err(e) => json_err(e.to_string(), StatusCode::BAD_REQUEST, "BAD_REQUEST"),
    }
}

pub async fn cancel_task(
    State(state): State<AppState>,
    Extension(sess): Extension<TgSession>,
    Path(task_id): Path<String>,
) -> Response {
    if let Err(e) = state.service.cancel(&task_id, sess.user_id) {
        let status = match e.code() {
            "DB_ERROR" | "DB_LOCK" => StatusCode::INTERNAL_SERVER_ERROR,
            "NOT_FOUND" => StatusCode::NOT_FOUND,
            "LEASE_CONFLICT" | "CONFLICT" => StatusCode::CONFLICT,
            _ => StatusCode::BAD_REQUEST,
        };
        return json_err(e.to_string(), status, e.code());
    }
    let data = state
        .db
        .resolve_task(&task_id)
        .ok()
        .flatten()
        .map(|t| format_task_summary(&t, &state.settings.telegram_channel_id))
        .unwrap_or_else(|| json!({ "id": task_id }));
    json_ok(data, StatusCode::OK)
}

pub async fn retry_task(
    State(state): State<AppState>,
    Extension(sess): Extension<TgSession>,
    Path(task_id): Path<String>,
) -> Response {
    match state.service.retry(&task_id, sess.user_id) {
        Ok(t) => json_ok(
            format_task_summary(&t, &state.settings.telegram_channel_id),
            StatusCode::OK,
        ),
        Err(e) => {
            let status = match e.code() {
                "DB_ERROR" | "DB_LOCK" => StatusCode::INTERNAL_SERVER_ERROR,
                "NOT_FOUND" => StatusCode::NOT_FOUND,
                "LEASE_CONFLICT" | "CONFLICT" => StatusCode::CONFLICT,
                _ => StatusCode::BAD_REQUEST,
            };
            json_err(e.to_string(), status, e.code())
        }
    }
}

pub async fn get_nodes(State(state): State<AppState>) -> Response {
    let mut payload = state.inspector.list_nodes_payload().await;
    let shard_cfg = state.db.get_sharding_config(
        state.settings.experimental_shard_enabled,
        state.settings.experimental_shard_pages,
    );
    let compress_on_master = state
        .db
        .get_worker_compress_on_master(state.settings.worker_compress_on_master);
    if let Some(summary) = payload.get_mut("summary").and_then(|v| v.as_object_mut()) {
        summary.insert(
            "sharding".to_string(),
            json!({
                "enabled": shard_cfg.enabled,
                "shard_pages": shard_cfg.shard_pages,
            }),
        );
        summary.insert(
            "worker_compression".to_string(),
            json!({
                "compress_on_master": compress_on_master,
                "worker_compress_enabled": !compress_on_master,
            }),
        );
    }
    json_ok(payload, StatusCode::OK)
}

pub async fn get_worker_compression(State(state): State<AppState>) -> Response {
    let compress_on_master = state
        .db
        .get_worker_compress_on_master(state.settings.worker_compress_on_master);
    json_ok(
        json!({
            "compress_on_master": compress_on_master,
            "worker_compress_enabled": !compress_on_master,
        }),
        StatusCode::OK,
    )
}

pub async fn get_channel_tags(State(state): State<AppState>) -> Response {
    let default_tags = state
        .db
        .get_channel_default_tags(&state.settings.channel_default_tags);
    json_ok(
        json!({
            "default_tags": default_tags,
            "env_default": state.settings.channel_default_tags,
        }),
        StatusCode::OK,
    )
}

pub async fn update_channel_tags(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Response {
    let parsed: Vec<String> = if let Some(val) = body.get("default_tags") {
        match val {
            Value::Array(arr) => {
                let mut items = Vec::with_capacity(arr.len());
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return json_err(
                            "default_tags 必须是字符串数组",
                            StatusCode::BAD_REQUEST,
                            "BAD_REQUEST",
                        );
                    };
                    items.push(s.to_string());
                }
                ht_core::parse_default_tags(&items.join(","))
            }
            Value::String(s) => ht_core::parse_default_tags(s),
            _ => {
                return json_err(
                    "default_tags 必须是字符串数组或逗号分隔的字符串",
                    StatusCode::BAD_REQUEST,
                    "BAD_REQUEST",
                );
            }
        }
    } else if let Some(Value::String(raw)) = body.get("raw") {
        ht_core::parse_default_tags(raw)
    } else if let Some(Value::Null) = body.get("raw") {
        Vec::new()
    } else {
        return json_err(
            "缺少 default_tags 或 raw 参数",
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
        );
    };

    if parsed.len() > 15 {
        return json_err(
            "默认标签最多支持 15 个",
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
        );
    }

    match state.db.set_channel_default_tags(&parsed) {
        Ok(saved) => json_ok(
            json!({
                "default_tags": saved,
                "env_default": state.settings.channel_default_tags,
            }),
            StatusCode::OK,
        ),
        Err(e) => json_err(
            e.to_string(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "DB_ERROR",
        ),
    }
}

pub async fn update_worker_compression(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Response {
    let on_master = match body.get("compress_on_master") {
        Some(Value::Bool(b)) => Some(*b),
        None | Some(Value::Null) => None,
        Some(_) => {
            return json_err(
                "compress_on_master 必须是布尔值",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };
    let on_worker = match body.get("worker_compress_enabled") {
        Some(Value::Bool(b)) => Some(*b),
        None | Some(Value::Null) => None,
        Some(_) => {
            return json_err(
                "worker_compress_enabled 必须是布尔值",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };
    let next_compress_on_master = match (on_master, on_worker) {
        (Some(m), Some(w)) if m == w => {
            return json_err(
                "compress_on_master 与 worker_compress_enabled 取值冲突",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
        (Some(m), _) => m,
        (None, Some(w)) => !w,
        (None, None) => state
            .db
            .get_worker_compress_on_master(state.settings.worker_compress_on_master),
    };
    match state
        .db
        .set_worker_compress_on_master(next_compress_on_master)
    {
        Ok(m) => json_ok(
            json!({
                "compress_on_master": m,
                "worker_compress_enabled": !m,
            }),
            StatusCode::OK,
        ),
        Err(e) => json_err(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR, "DB_ERROR"),
    }
}

pub async fn get_sharding(State(state): State<AppState>) -> Response {
    let cfg = state.db.get_sharding_config(
        state.settings.experimental_shard_enabled,
        state.settings.experimental_shard_pages,
    );
    json_ok(
        json!({ "enabled": cfg.enabled, "shard_pages": cfg.shard_pages }),
        StatusCode::OK,
    )
}

pub async fn update_sharding(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let current = state.db.get_sharding_config(
        state.settings.experimental_shard_enabled,
        state.settings.experimental_shard_pages,
    );
    let enabled = match body.get("enabled") {
        None | Some(Value::Null) => current.enabled,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return json_err(
                "enabled 必须是布尔值",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };
    let shard_pages = match body.get("shard_pages") {
        None | Some(Value::Null) => current.shard_pages,
        Some(Value::Number(n)) => match n.as_u64() {
            Some(v) if v <= 64 => v as usize,
            _ => {
                return json_err(
                    "shard_pages 必须是 0 到 64 之间的整数（0 为自动切分）",
                    StatusCode::BAD_REQUEST,
                    "BAD_REQUEST",
                )
            }
        },
        Some(_) => {
            return json_err(
                "shard_pages 必须是 0 到 64 之间的整数",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };
    match state.db.set_sharding_config(enabled, shard_pages) {
        Ok(cfg) => json_ok(
            json!({ "enabled": cfg.enabled, "shard_pages": cfg.shard_pages }),
            StatusCode::OK,
        ),
        Err(e) => json_err(e.to_string(), StatusCode::BAD_REQUEST, "BAD_REQUEST"),
    }
}

pub async fn create_node(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let name = body
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let caps: Vec<String> = match body.get("capabilities") {
        None | Some(Value::Null) => vec!["jmcomic", "exhentai", "ehentai", "nhentai"]
            .into_iter()
            .map(String::from)
            .collect(),
        Some(Value::Array(a)) => {
            let mut parsed = Vec::with_capacity(a.len());
            for item in a {
                let Some(s) = item.as_str() else {
                    return json_err(
                        "capabilities 元素必须是字符串",
                        StatusCode::BAD_REQUEST,
                        "BAD_REQUEST",
                    );
                };
                parsed.push(s.to_string());
            }
            if parsed.is_empty() {
                return json_err(
                    "capabilities 至少包含一个图源",
                    StatusCode::BAD_REQUEST,
                    "BAD_REQUEST",
                );
            }
            parsed
        }
        Some(_) => {
            return json_err(
                "capabilities 必须是字符串数组",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };
    let priority = match body.get("priority") {
        None => 0,
        Some(v) => match v.as_i64() {
            Some(p) => p,
            None => {
                return json_err(
                    "priority 必须是整数",
                    StatusCode::BAD_REQUEST,
                    "BAD_REQUEST",
                )
            }
        },
    };
    match state.db.create_worker_node(name, &caps, None, priority) {
        Ok((row, token)) => json_ok(
            json!({ "node": state.inspector.format_worker_node(&row, None), "token": token }),
            StatusCode::CREATED,
        ),
        Err(e) => json_err(e.to_string(), StatusCode::BAD_REQUEST, "BAD_REQUEST"),
    }
}

pub async fn update_node(
    State(state): State<AppState>,
    Path(node_id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    if node_id == "local" {
        let _ = state.inspector.collect_local_snapshot().await;
    }
    let drain_requested = match body.get("drain_requested") {
        None => None,
        Some(v) => match v.as_bool() {
            Some(b) => Some(b),
            None => {
                return json_err(
                    "drain_requested 必须是布尔值",
                    StatusCode::BAD_REQUEST,
                    "BAD_REQUEST",
                )
            }
        },
    };
    let enabled = match body.get("enabled") {
        None => None,
        Some(v) => match v.as_bool() {
            Some(b) => Some(b),
            None => {
                return json_err(
                    "enabled 必须是布尔值",
                    StatusCode::BAD_REQUEST,
                    "BAD_REQUEST",
                )
            }
        },
    };
    let priority = match body.get("priority") {
        None => None,
        Some(v) => match v.as_i64() {
            Some(p) => Some(p),
            None => {
                return json_err(
                    "priority 必须是整数",
                    StatusCode::BAD_REQUEST,
                    "BAD_REQUEST",
                )
            }
        },
    };
    let compress_enabled = match body.get("compress_enabled") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::Bool(b)) => Some(Some(*b)),
        Some(_) => {
            return json_err(
                "compress_enabled 必须是布尔值或 null",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };
    let compress_threads = match body.get("compress_threads") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(v) => match v.as_i64() {
            Some(n) if (1..=16).contains(&n) => Some(Some(n)),
            _ => {
                return json_err(
                    "compress_threads 必须是 1 到 16 之间的整数或 null",
                    StatusCode::BAD_REQUEST,
                    "BAD_REQUEST",
                )
            }
        },
    };
    let capabilities = match body.get("capabilities") {
        None => None,
        Some(Value::Array(a)) => {
            let mut parsed = Vec::with_capacity(a.len());
            for item in a {
                let Some(s) = item.as_str() else {
                    return json_err(
                        "capabilities 元素必须是字符串",
                        StatusCode::BAD_REQUEST,
                        "BAD_REQUEST",
                    );
                };
                parsed.push(s.to_string());
            }
            Some(parsed)
        }
        Some(_) => {
            return json_err(
                "capabilities 必须是字符串数组",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };
    let name = match body.get("name") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return json_err("name 必须是字符串", StatusCode::BAD_REQUEST, "BAD_REQUEST")
        }
    };
    let affinity_mode = match body.get("affinity_mode") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return json_err(
                "affinity_mode 必须是字符串",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };
    let patch = NodeConfigPatch {
        name,
        capabilities,
        drain_requested,
        enabled,
        affinity_mode,
        priority,
        compress_enabled,
        compress_threads,
    };
    let row = match state.db.update_node_config(&node_id, patch) {
        Ok(r) => r,
        Err(e) => {
            let msg = e.to_string();
            if matches!(e.code(), "DB_ERROR" | "DB_LOCK") {
                return json_err(msg, StatusCode::INTERNAL_SERVER_ERROR, e.code());
            }
            let (status, code) = if msg.contains("不存在") {
                (StatusCode::NOT_FOUND, "NOT_FOUND")
            } else {
                (StatusCode::BAD_REQUEST, "BAD_REQUEST")
            };
            return json_err(msg, status, code);
        }
    };
    let payload = if node_id == "local" {
        state.inspector.collect_local_snapshot().await
    } else {
        let active = state.db.get_node_active_tasks().unwrap_or_default();
        state.inspector.format_worker_node(&row, Some(&active))
    };
    json_ok(json!({ "node": payload }), StatusCode::OK)
}

pub async fn rotate_node_token(
    State(state): State<AppState>,
    Path(node_id): Path<String>,
) -> Response {
    match state.db.rotate_node_token(&node_id) {
        Ok((row, token)) => {
            let active = state.db.get_node_active_tasks().unwrap_or_default();
            json_ok(
                json!({ "node": state.inspector.format_worker_node(&row, Some(&active)), "token": token }),
                StatusCode::OK,
            )
        }
        Err(e) => {
            let msg = e.to_string();
            if matches!(e.code(), "DB_ERROR" | "DB_LOCK") {
                return json_err(msg, StatusCode::INTERNAL_SERVER_ERROR, e.code());
            }
            let (status, code) = if msg.contains("不存在") {
                (StatusCode::NOT_FOUND, "NOT_FOUND")
            } else {
                (StatusCode::BAD_REQUEST, "BAD_REQUEST")
            };
            json_err(msg, status, code)
        }
    }
}

pub async fn delete_node(State(state): State<AppState>, Path(node_id): Path<String>) -> Response {
    match state.db.delete_node(&node_id) {
        Ok(()) => json_ok(
            json!({ "deleted": true, "node_id": node_id }),
            StatusCode::OK,
        ),
        Err(e) => {
            let msg = e.to_string();
            if matches!(e.code(), "DB_ERROR" | "DB_LOCK") {
                return json_err(msg, StatusCode::INTERNAL_SERVER_ERROR, e.code());
            }
            let (status, code) = if msg.contains("不存在") {
                (StatusCode::NOT_FOUND, "NOT_FOUND")
            } else if msg.contains("进行中") || msg.contains("未结束") || msg.contains("活动")
            {
                (StatusCode::CONFLICT, "CONFLICT")
            } else {
                (StatusCode::BAD_REQUEST, "BAD_REQUEST")
            };
            json_err(msg, status, code)
        }
    }
}

pub async fn run_node_probes(State(state): State<AppState>, body: Option<Json<Value>>) -> Response {
    let force = body
        .and_then(|b| b.0.get("force").and_then(|v| v.as_bool()))
        .unwrap_or(true);
    json_ok(state.inspector.run_probes(force).await, StatusCode::OK)
}

#[derive(Deserialize)]
pub struct LogsQuery {
    level: Option<String>,
    q: Option<String>,
}

pub async fn get_logs(State(state): State<AppState>, Query(q): Query<LogsQuery>) -> Response {
    let level = q
        .level
        .unwrap_or_else(|| "ALL".to_string())
        .trim()
        .to_ascii_uppercase();
    let keyword = q.q.unwrap_or_default().trim().to_ascii_lowercase();
    let all = state.diagnostics.logs.lines();
    let filtered: Vec<String> = all
        .into_iter()
        .filter(|line| {
            if level.is_empty() || level == "ALL" {
                return true;
            }
            if level == "WARNING" || level == "WARN" {
                line.contains("\"level\":\"WARN\"")
                    || line.contains("\"level\":\"WARNING\"")
                    || line.contains(" WARN ")
                    || line.contains(" WARNING ")
            } else {
                line.contains(&format!("\"level\":\"{level}\""))
                    || line.contains(&format!(" {level} "))
            }
        })
        .filter(|line| keyword.is_empty() || line.to_ascii_lowercase().contains(&keyword))
        .collect();
    let total = filtered.len();
    let start = total.saturating_sub(100);
    json_ok(
        json!({ "lines": &filtered[start..], "total": total }),
        StatusCode::OK,
    )
}

#[derive(Deserialize)]
pub struct MangaListQuery {
    q: Option<String>,
    source: Option<String>,
    status: Option<String>,
    sort: Option<String>,
    page: Option<i64>,
    page_size: Option<i64>,
}

pub async fn list_manga(
    State(state): State<AppState>,
    Query(q): Query<MangaListQuery>,
) -> Response {
    let mut data = match state.db.search_manga(
        q.q.as_deref().unwrap_or(""),
        q.source.as_deref().unwrap_or(""),
        q.status.as_deref().unwrap_or(""),
        q.sort.as_deref().unwrap_or("newest"),
        q.page.unwrap_or(1).clamp(1, 1_000_000),
        q.page_size.unwrap_or(20).clamp(1, 100),
    ) {
        Ok(d) => d,
        Err(e) => return json_err(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR, "DB_ERROR"),
    };
    let ch_id = state.settings.telegram_channel_id.trim();
    for item in &mut data.items {
        if let Some(obj) = item.as_object_mut() {
            let link = obj
                .get("channel_message_id")
                .and_then(|v| v.as_i64())
                .filter(|_| !ch_id.is_empty())
                .map(|mid| channel_post_link(ch_id, mid));
            let src = obj
                .get("source")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let sid = obj
                .get("source_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            obj.insert("channel_link".to_string(), json!(link));
            obj.insert(
                "source_url".to_string(),
                json!(original_work_url(&src, &sid, &[])),
            );
        }
    }
    json_ok(
        serde_json::to_value(data).unwrap_or(json!({})),
        StatusCode::OK,
    )
}

pub async fn get_manga_detail(
    State(state): State<AppState>,
    Path((raw_src, source_id)): Path<(String, String)>,
) -> Response {
    let Some(source) = normalize_source_alias(&raw_src) else {
        return json_err(
            format!("不支持的图源: {raw_src}"),
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
        );
    };
    let detail = match state.db.get_manga_with_details(source, source_id.trim()) {
        Ok(Some(d)) => d,
        Ok(None) => return json_err("漫画不存在", StatusCode::NOT_FOUND, "NOT_FOUND"),
        Err(e) => return json_err(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR, "DB_ERROR"),
    };
    let ch_id = state.settings.telegram_channel_id.trim();
    let ch_sids: Vec<String> = detail
        .chapters
        .iter()
        .map(|c| c.source_id.clone())
        .collect();
    let chapters: Vec<Value> = detail
        .chapters
        .iter()
        .map(|ch| {
            let page_cnt = ch
                .pages
                .as_deref()
                .and_then(|s| serde_json::from_str::<Vec<Value>>(s).ok())
                .map(|a| a.len())
                .unwrap_or(0);
            let mut tg_urls: Vec<String> = ch
                .telegraph_urls
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default();
            if let Some(ref single) = ch.telegraph_url {
                if !single.is_empty() && !tg_urls.contains(single) {
                    tg_urls.insert(0, single.clone());
                }
            }
            json!({
                "id": ch.id, "source_id": ch.source_id, "ordinal": ch.ordinal, "title": ch.title,
                "page_count": page_cnt, "status": ch.status,
                "telegraph_url": ch.telegraph_url, "telegraph_urls": tg_urls,
            })
        })
        .collect();
    let tasks: Vec<Value> = detail
        .tasks
        .iter()
        .map(|t| format_task_summary(t, ch_id))
        .collect();
    let c_mid = detail.tasks.iter().find_map(|t| t.channel_message_id);
    let preview = detail
        .manga
        .index_url
        .clone()
        .or_else(|| detail.chapters.iter().find_map(|c| c.telegraph_url.clone()));

    json_ok(
        json!({
            "id": detail.manga.id,
            "source": detail.manga.source,
            "source_id": detail.manga.source_id,
            "display_id": manga_display_id(&detail.manga.source, &detail.manga.source_id),
            "title": detail.manga.title,
            "authors": serde_json::from_str::<Value>(&detail.manga.authors).unwrap_or_else(|_| json!([])),
            "tags": serde_json::from_str::<Value>(&detail.manga.tags).unwrap_or_else(|_| json!([])),
            "cover_url": detail.manga.cover_url,
            "index_url": detail.manga.index_url,
            "telegraph_preview_url": preview,
            "source_url": original_work_url(&detail.manga.source, &detail.manga.source_id, &ch_sids),
            "channel_message_id": c_mid,
            "channel_link": c_mid.filter(|_| !ch_id.is_empty()).map(|id| channel_post_link(ch_id, id)),
            "created_at": detail.manga.created_at,
            "chapters": chapters,
            "tasks": tasks,
        }),
        StatusCode::OK,
    )
}

pub async fn patch_manga(
    State(state): State<AppState>,
    Path((raw_src, source_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let Some(source) = normalize_source_alias(&raw_src) else {
        return json_err(
            format!("不支持的图源: {raw_src}"),
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
        );
    };
    let existing = match state.db.get_manga(source, source_id.trim()) {
        Ok(Some(m)) => m,
        Ok(None) => return json_err("漫画不存在", StatusCode::NOT_FOUND, "NOT_FOUND"),
        Err(e) => return json_err(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR, "DB_ERROR"),
    };
    let mut patch = MangaPatch::default();
    if let Some(t) = body.get("title") {
        let title: String = t
            .as_str()
            .unwrap_or("")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(200)
            .collect();
        if title.is_empty() {
            return json_err("漫画标题不能为空", StatusCode::BAD_REQUEST, "BAD_REQUEST");
        }
        patch.title = Some(title);
    }
    if let Some(a) = body.get("authors") {
        let list: Vec<String> = match a {
            Value::String(s) => s
                .split([',', '，', '、', '\n'])
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(|x| x.chars().take(100).collect())
                .take(30)
                .collect(),
            Value::Array(arr) => arr
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(|x| x.chars().take(100).collect())
                .take(30)
                .collect(),
            _ => {
                return json_err(
                    "authors 字段格式无效",
                    StatusCode::BAD_REQUEST,
                    "BAD_REQUEST",
                )
            }
        };
        patch.authors = Some(serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string()));
    }
    if let Some(t) = body.get("tags") {
        let list: Vec<String> = match t {
            Value::String(s) => normalize_tags(s.split([',', '，', '、', '\n'])),
            Value::Array(arr) => normalize_tags(arr.iter().filter_map(|v| v.as_str())),
            _ => return json_err("tags 字段格式无效", StatusCode::BAD_REQUEST, "BAD_REQUEST"),
        };
        patch.tags = Some(serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string()));
    }
    if patch.title.is_none() && patch.authors.is_none() && patch.tags.is_none() {
        return json_err(
            "未提供需要修改的字段",
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
        );
    }
    if let Err(e) = state.db.update_manga(existing.id, patch) {
        return json_err(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR, "DB_ERROR");
    }
    let syncer = state.syncer.clone();
    let db = state.db.clone();
    tokio::spawn(async move {
        syncer.sync_to_r2(&db).await;
    });
    get_manga_detail(State(state), Path((raw_src, source_id))).await
}

pub async fn republish_manga(
    State(state): State<AppState>,
    Extension(sess): Extension<TgSession>,
    Path((raw_src, source_id)): Path<(String, String)>,
) -> Response {
    let Some(source) = normalize_source_alias(&raw_src) else {
        return json_err(
            format!("不支持的图源: {raw_src}"),
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
        );
    };
    match state.db.get_manga(source, source_id.trim()) {
        Ok(Some(_)) => {}
        Ok(None) => return json_err("漫画不存在", StatusCode::NOT_FOUND, "NOT_FOUND"),
        Err(e) => return json_err(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR, "DB_ERROR"),
    }
    let Some(publisher) = state.publisher.clone() else {
        return json_err("未配置频道发布器", StatusCode::BAD_REQUEST, "BAD_REQUEST");
    };
    let target = manga_display_id(source, source_id.trim());
    let Some(job) = state.jobs.try_create_exclusive(
        &format!("republish:{target}"),
        sess.user_id,
        &format!("正在准备重新生成 {target} 的 Telegraph 页面..."),
    ) else {
        return json_err(
            "该漫画正在重新生成 Telegraph 页面，请稍候",
            StatusCode::CONFLICT,
            "CONFLICT",
        );
    };
    let jid = job.id.clone();
    let st = state.clone();
    let uid = sess.user_id;
    tokio::spawn(async move {
        let jobs = st.jobs.clone();
        let jid2 = jid.clone();
        let res = st
            .service
            .republish_telegraph(
                &target,
                uid,
                &publisher,
                st.settings.telegraph_publish_delay,
                Some(uid),
                move |msg| {
                    jobs.update_progress(&jid2, msg);
                },
            )
            .await;
        match res {
            Ok(r) => {
                let mut val = serde_json::to_value(&r).unwrap_or(json!({}));
                let ch_id = st.settings.telegram_channel_id.trim();
                if !ch_id.is_empty() {
                    val["new_channel_link"] =
                        json!(channel_post_link(ch_id, r.new_channel_message_id));
                }
                st.jobs
                    .finish_ok(&jid, "Telegraph 页面已重新生成并发布", val);
            }
            Err(e) => st.jobs.finish_err(&jid, "重新生成失败", &e.to_string()),
        }
    });
    json_ok(
        serde_json::to_value(job).unwrap_or(json!({})),
        StatusCode::ACCEPTED,
    )
}

pub async fn redownload_manga(
    State(state): State<AppState>,
    Extension(sess): Extension<TgSession>,
    Path((raw_src, source_id)): Path<(String, String)>,
) -> Response {
    let Some(source) = normalize_source_alias(&raw_src) else {
        return json_err(
            format!("不支持的图源: {raw_src}"),
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
        );
    };
    let detail = match state.db.get_manga_with_details(source, source_id.trim()) {
        Ok(Some(d)) => d,
        Ok(None) => return json_err("漫画不存在", StatusCode::NOT_FOUND, "NOT_FOUND"),
        Err(e) => return json_err(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR, "DB_ERROR"),
    };
    let ch_sids: Vec<String> = detail
        .chapters
        .iter()
        .map(|c| c.source_id.clone())
        .collect();
    let reference = if matches!(source, "ehentai" | "exhentai") {
        match original_work_url(source, &detail.manga.source_id, &ch_sids) {
            Some(u) => u,
            None => {
                return json_err(
                    "缺少原始画廊链接（含 Token），无法直接重新抓取",
                    StatusCode::BAD_REQUEST,
                    "BAD_REQUEST",
                )
            }
        }
    } else if source == "nhentai" {
        format!("https://nhentai.net/g/{}/", detail.manga.source_id)
    } else {
        detail.manga.source_id.clone()
    };
    let res = if GALLERY_SOURCES.contains(&source) {
        state
            .service
            .download_gallery(&reference, source, sess.user_id, sess.user_id, None, true)
            .await
    } else {
        state
            .service
            .download(&reference, sess.user_id, sess.user_id, None, true)
            .await
    };
    match res {
        Ok(t) => json_ok(
            format_task_summary(&t, &state.settings.telegram_channel_id),
            StatusCode::OK,
        ),
        Err(e) => {
            let status = match e.code() {
                "DB_ERROR" | "DB_LOCK" => StatusCode::INTERNAL_SERVER_ERROR,
                "NOT_FOUND" => StatusCode::NOT_FOUND,
                "LEASE_CONFLICT" | "CONFLICT" => StatusCode::CONFLICT,
                _ => StatusCode::BAD_REQUEST,
            };
            json_err(e.to_string(), status, e.code())
        }
    }
}

pub async fn delete_manga(
    State(state): State<AppState>,
    Extension(sess): Extension<TgSession>,
    Path((raw_src, source_id)): Path<(String, String)>,
) -> Response {
    let Some(source) = normalize_source_alias(&raw_src) else {
        return json_err(
            format!("不支持的图源: {raw_src}"),
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
        );
    };
    let target = manga_display_id(source, source_id.trim());
    match state
        .service
        .delete(
            &target,
            sess.user_id,
            state.tg.as_ref(),
            &state.settings.telegram_channel_id,
        )
        .await
    {
        Ok(res) => json_ok(
            serde_json::to_value(res).unwrap_or(json!({})),
            StatusCode::OK,
        ),
        Err(e) => {
            let status = match e.code() {
                "DB_ERROR" | "DB_LOCK" => StatusCode::INTERNAL_SERVER_ERROR,
                "NOT_FOUND" => StatusCode::NOT_FOUND,
                "LEASE_CONFLICT" | "CONFLICT" => StatusCode::CONFLICT,
                _ => StatusCode::BAD_REQUEST,
            };
            json_err(e.to_string(), status, e.code())
        }
    }
}

pub async fn export_manga_excel(
    State(state): State<AppState>,
    Extension(sess): Extension<TgSession>,
) -> Response {
    let Some(ref tg) = state.tg else {
        return json_err(
            "Bot 实例未就绪，无法发送导出文件",
            StatusCode::SERVICE_UNAVAILABLE,
            "BOT_UNAVAILABLE",
        );
    };
    let svc = state.service.clone();
    let uid = sess.user_id;
    let mangas = match tokio::task::spawn_blocking(move || svc.list_library(uid)).await {
        Ok(Ok(m)) => m,
        Ok(Err(e)) => return json_err(e.to_string(), StatusCode::BAD_REQUEST, "BAD_REQUEST"),
        Err(e) => {
            return json_err(
                format!("读取漫画库线程异常: {e}"),
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL",
            )
        }
    };
    if mangas.is_empty() {
        return json_ok(
            json!({ "sent": false, "count": 0, "message": "当前在库暂无任何漫画" }),
            StatusCode::OK,
        );
    }
    let ch_id = state.settings.telegram_channel_id.clone();
    let count = mangas.len();
    let caption = format_library_summary(&mangas);
    let bytes =
        match tokio::task::spawn_blocking(move || build_library_excel(&mangas, &ch_id)).await {
            Ok(Ok(b)) => b,
            Ok(Err(e)) => {
                tracing::error!(error = %e, "export_manga_excel_failed");
                return json_err(
                    "生成导出表格失败",
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "EXPORT_FAILED",
                );
            }
            Err(e) => {
                tracing::error!(error = %e, "export_manga_excel_join_failed");
                return json_err(
                    "生成导出表格失败",
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "EXPORT_FAILED",
                );
            }
        };
    let filename = format!(
        "manga_library_{}.xlsx",
        Local::now().format("%Y%m%d_%H%M%S")
    );
    match tg
        .send_document(sess.user_id, &filename, bytes, &caption, Some("HTML"))
        .await
    {
        Ok(_) => json_ok(
            json!({ "sent": true, "count": count, "filename": filename }),
            StatusCode::OK,
        ),
        Err(e) => json_err(
            format!("通过 Bot 发送导出文件失败: {e}"),
            StatusCode::BAD_GATEWAY,
            "BOT_SEND_FAILED",
        ),
    }
}

pub async fn backup_r2(
    State(state): State<AppState>,
    Extension(sess): Extension<TgSession>,
) -> Response {
    match state.service.backup_library(sess.user_id).await {
        Ok(v) => json_ok(v, StatusCode::OK),
        Err(e) => json_err(e.to_string(), StatusCode::BAD_REQUEST, "BAD_REQUEST"),
    }
}

pub async fn restore_library(
    State(state): State<AppState>,
    Extension(sess): Extension<TgSession>,
    body: Option<Json<Value>>,
) -> Response {
    let val = body.map(|b| b.0).unwrap_or_else(|| json!({}));
    let overwrite = match val.get("overwrite") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return json_err(
                "overwrite 必须是布尔值",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };
    let raw_target = val
        .get("target")
        .and_then(|v| v.as_str())
        .unwrap_or("auto")
        .trim()
        .to_ascii_lowercase();
    let preferred = if raw_target.is_empty() || raw_target == "auto" {
        None
    } else {
        match StorageTarget::parse_alias(&raw_target) {
            Ok(t) => Some(t),
            Err(e) => return json_err(e, StatusCode::BAD_REQUEST, "BAD_REQUEST"),
        }
    };
    match state
        .service
        .restore_library(sess.user_id, overwrite, preferred)
        .await
    {
        Ok(v) => json_ok(v, StatusCode::OK),
        Err(e) => json_err(e.to_string(), StatusCode::BAD_REQUEST, "BAD_REQUEST"),
    }
}

fn storage_status_payload(state: &AppState) -> Value {
    let status = state.syncer.storage().status();
    let mut val = serde_json::to_value(status).unwrap_or_else(|_| json!({}));
    let disk = match read_disk_usage(&state.service.storage_root) {
        Some((free, total)) if total > 0 => {
            let used = total.saturating_sub(free);
            json!({
                "free_bytes": free,
                "total_bytes": total,
                "used_bytes": used,
                "free_gb": ((free as f64 / 1_073_741_824.0) * 100.0).round() / 100.0,
                "total_gb": ((total as f64 / 1_073_741_824.0) * 100.0).round() / 100.0,
                "used_percent": ((used as f64 / total as f64) * 1000.0).round() / 10.0,
            })
        }
        _ => json!({
            "free_bytes": Value::Null,
            "total_bytes": Value::Null,
            "used_bytes": Value::Null,
            "free_gb": Value::Null,
            "total_gb": Value::Null,
            "used_percent": Value::Null,
        }),
    };
    if let Some(obj) = val.as_object_mut() {
        obj.insert("disk".to_string(), disk);
    }
    val
}

pub async fn get_storage(State(state): State<AppState>) -> Response {
    let st = state.clone();
    let payload = tokio::task::spawn_blocking(move || storage_status_payload(&st))
        .await
        .unwrap_or_else(|_| json!({}));
    json_ok(payload, StatusCode::OK)
}

pub async fn scan_storage(State(state): State<AppState>, body: Option<Json<Value>>) -> Response {
    let include_cloud = match body.as_ref().and_then(|b| b.0.get("include_cloud")) {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return json_err(
                "include_cloud 必须是布尔值",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };
    let report = state.syncer.storage().scan_inventory(include_cloud).await;
    json_ok(
        serde_json::to_value(report).unwrap_or_else(|_| json!({})),
        StatusCode::OK,
    )
}

pub async fn sync_library_job(
    State(state): State<AppState>,
    Extension(sess): Extension<TgSession>,
    body: Option<Json<Value>>,
) -> Response {
    let val = body.map(|b| b.0).unwrap_or_else(|| json!({}));
    let include_media = match val.get("include_media") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return json_err(
                "include_media 必须是布尔值",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };
    let raw_dir = val
        .get("direction")
        .and_then(|v| v.as_str())
        .unwrap_or("primary_to_backup");
    let direction = match SyncDirection::parse_alias(raw_dir) {
        Ok(d) => d,
        Err(e) => return json_err(e, StatusCode::BAD_REQUEST, "BAD_REQUEST"),
    };

    let Some(job) = state.jobs.try_create_exclusive(
        "sync_library",
        sess.user_id,
        "正在准备同步漫画库...",
    ) else {
        return json_err(
            "已有同步任务正在运行中，请稍候",
            StatusCode::CONFLICT,
            "CONFLICT",
        );
    };
    let jid = job.id.clone();
    let st = state.clone();
    let uid = sess.user_id;
    tokio::spawn(async move {
        let jobs = st.jobs.clone();
        let jid2 = jid.clone();
        let res = st
            .service
            .sync_library_full(uid, include_media, direction, move |msg| {
                jobs.update_progress(&jid2, msg);
            })
            .await;
        match res {
            Ok(v) => {
                let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
                if ok {
                    st.jobs.finish_ok(&jid, "漫画库同步完成", v);
                } else {
                    let detail = v
                        .get("media")
                        .and_then(|m| m.get("errors"))
                        .and_then(|e| e.as_array())
                        .and_then(|a| a.first())
                        .and_then(|x| x.as_str())
                        .unwrap_or("部分条目同步失败");
                    st.jobs
                        .finish_err(&jid, "漫画库同步完成（部分条目失败）", detail);
                }
            }
            Err(e) => st.jobs.finish_err(&jid, "同步失败", &e.to_string()),
        }
    });
    json_ok(
        serde_json::to_value(job).unwrap_or(json!({})),
        StatusCode::ACCEPTED,
    )
}

pub async fn pull_cloud_job(
    State(state): State<AppState>,
    Extension(sess): Extension<TgSession>,
    body: Option<Json<Value>>,
) -> Response {
    if !state.syncer.storage().is_cloud_available() {
        return json_err(
            "未配置 S3/R2/B2 云端对象存储，无法拉取",
            StatusCode::BAD_REQUEST,
            "S3_NOT_CONFIGURED",
        );
    }
    let val = body.map(|b| b.0).unwrap_or_else(|| json!({}));
    let opt_bool = |key: &str, default: bool| -> Result<bool, &'static str> {
        match val.get(key) {
            None | Some(Value::Null) => Ok(default),
            Some(Value::Bool(b)) => Ok(*b),
            Some(_) => Err("布尔参数类型无效"),
        }
    };
    let overwrite = match opt_bool("overwrite", false) {
        Ok(v) => v,
        Err(_) => {
            return json_err(
                "overwrite 必须是布尔值",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };
    let include_backup = match opt_bool("include_backup", true) {
        Ok(v) => v,
        Err(_) => {
            return json_err(
                "include_backup 必须是布尔值",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };
    let restore_db = match opt_bool("restore_db", false) {
        Ok(v) => v,
        Err(_) => {
            return json_err(
                "restore_db 必须是布尔值",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };

    let Some(job) = state.jobs.try_create_exclusive(
        "pull_cloud",
        sess.user_id,
        "正在准备从云端拉取全部漫画文件...",
    ) else {
        return json_err(
            "已有云端拉取任务正在运行中，请稍候",
            StatusCode::CONFLICT,
            "CONFLICT",
        );
    };
    let jid = job.id.clone();
    let st = state.clone();
    let uid = sess.user_id;
    tokio::spawn(async move {
        let jobs = st.jobs.clone();
        let jid2 = jid.clone();
        let res = st
            .service
            .pull_all_from_cloud(uid, overwrite, include_backup, restore_db, move |msg| {
                jobs.update_progress(&jid2, msg);
            })
            .await;
        match res {
            Ok(v) => {
                let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
                if ok {
                    st.jobs.finish_ok(&jid, "云端全部漫画文件拉取完成", v);
                } else {
                    let detail = v
                        .get("errors")
                        .and_then(|e| e.as_array())
                        .and_then(|a| a.first())
                        .and_then(|x| x.as_str())
                        .unwrap_or("部分文件拉取失败");
                    st.jobs
                        .finish_err(&jid, "云端拉取完成（部分文件失败）", detail);
                }
            }
            Err(e) => st.jobs.finish_err(&jid, "拉取失败", &e.to_string()),
        }
    });
    json_ok(
        serde_json::to_value(job).unwrap_or(json!({})),
        StatusCode::ACCEPTED,
    )
}

pub async fn cleanup_staging(
    State(state): State<AppState>,
    Extension(sess): Extension<TgSession>,
) -> Response {
    let svc = state.service.clone();
    let uid = sess.user_id;
    match tokio::task::spawn_blocking(move || svc.cleanup_orphaned_staging(uid)).await {
        Ok(Ok(v)) => json_ok(v, StatusCode::OK),
        Ok(Err(e)) => {
            let status = if matches!(e.code(), "DB_ERROR" | "DB_LOCK") {
                StatusCode::INTERNAL_SERVER_ERROR
            } else {
                StatusCode::BAD_REQUEST
            };
            json_err(e.to_string(), status, e.code())
        }
        Err(e) => json_err(
            format!("清理缓存线程异常: {e}"),
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL",
        ),
    }
}

pub async fn update_storage(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let opt_bool = |key: &str| -> Result<Option<bool>, &'static str> {
        match body.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Bool(b)) => Ok(Some(*b)),
            Some(_) => Err("布尔配置项类型无效"),
        }
    };
    let local_enabled = match opt_bool("local_enabled") {
        Ok(v) => v,
        Err(_) => {
            return json_err(
                "local_enabled 必须是布尔值",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };
    let cloud_enabled = match opt_bool("cloud_enabled") {
        Ok(v) => v,
        Err(_) => {
            return json_err(
                "cloud_enabled 必须是布尔值",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };
    let backup_enabled = match opt_bool("backup_enabled") {
        Ok(v) => v,
        Err(_) => {
            return json_err(
                "backup_enabled 必须是布尔值",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };
    let backup_media = match opt_bool("backup_media") {
        Ok(v) => v,
        Err(_) => {
            return json_err(
                "backup_media 必须是布尔值",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };
    let primary = match body.get("primary") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return json_err(
                "primary 必须是字符串",
                StatusCode::BAD_REQUEST,
                "BAD_REQUEST",
            )
        }
    };
    let patch = StorageConfigPatch {
        local_enabled,
        cloud_enabled,
        primary,
        backup_enabled,
        backup_media,
    };
    if let Err(e) = state.syncer.storage().update_config(patch, Some(&state.db)) {
        let status = if matches!(e.code(), "DB_ERROR" | "DB_LOCK") {
            StatusCode::INTERNAL_SERVER_ERROR
        } else {
            StatusCode::BAD_REQUEST
        };
        return json_err(e.to_string(), status, e.code());
    }
    let st = state.clone();
    let payload = tokio::task::spawn_blocking(move || storage_status_payload(&st))
        .await
        .unwrap_or_else(|_| json!({}));
    json_ok(payload, StatusCode::OK)
}

pub async fn trigger_update(
    State(state): State<AppState>,
    Extension(sess): Extension<TgSession>,
    body: Option<Json<Value>>,
) -> Response {
    let Some(updater) = state.updater.clone() else {
        return json_err(
            "当前运行模式未启用自动更新服务",
            StatusCode::BAD_REQUEST,
            "BAD_REQUEST",
        );
    };
    let force = body
        .and_then(|b| b.0.get("force").and_then(|v| v.as_bool()))
        .unwrap_or(false);
    let Some(job) = state.jobs.try_create_exclusive(
        "update",
        sess.user_id,
        "正在检查更新...",
    ) else {
        return json_err(
            "已有更新任务正在运行中，请稍候",
            StatusCode::CONFLICT,
            "CONFLICT",
        );
    };
    let jid = job.id.clone();
    let st = state.clone();
    let uid = sess.user_id;
    tokio::spawn(async move {
        let jobs = st.jobs.clone();
        let jid2 = jid.clone();
        let res = updater
            .run_update(uid, None, force, move |msg| {
                jobs.update_progress(&jid2, msg);
            })
            .await;
        match res {
            Ok(v) => {
                let updated = v.get("updated").and_then(|x| x.as_bool()).unwrap_or(false);
                let restarting = v
                    .get("restarting")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false);
                if updated && restarting {
                    st.jobs
                        .finish_ok(&jid, "代码更新完成，正在重启机器人...", v.clone());
                    if let Some(ref tg) = st.tg {
                        let rev: String = v["new_commit"]
                            .as_str()
                            .unwrap_or("")
                            .chars()
                            .take(7)
                            .collect();
                        let _ = tg.send_message(&json!(uid), &format!("🔄 <b>已通过管理面板触发更新重启</b>\n• 目标版本：<code>{}</code>", html_escape(&rev)), Some("HTML"), None, None, false).await;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
                    updater.trigger_restart();
                } else {
                    let msg = if !updated {
                        "当前已是最新版本"
                    } else {
                        "宿主机更新已完成"
                    };
                    st.jobs.finish_ok(&jid, msg, v);
                }
            }
            Err(e) => st.jobs.finish_err(&jid, "更新失败", &e),
        }
    });
    json_ok(
        serde_json::to_value(job).unwrap_or(json!({})),
        StatusCode::ACCEPTED,
    )
}

pub async fn delete_all(
    State(state): State<AppState>,
    Extension(sess): Extension<TgSession>,
    Json(body): Json<Value>,
) -> Response {
    if body
        .get("confirm_phrase")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        != "DELETE ALL"
    {
        return json_err(
            "请输入确认口令 \"DELETE ALL\" 以清空全部内容",
            StatusCode::BAD_REQUEST,
            "CONFIRM_REQUIRED",
        );
    }
    let Some(job) = state.jobs.try_create_exclusive(
        "delete_all",
        sess.user_id,
        "正在清理全部漫画、缓存、R2 对象、Telegraph 页面与频道消息...",
    ) else {
        return json_err(
            "已有清空任务正在运行中，请稍候",
            StatusCode::CONFLICT,
            "CONFLICT",
        );
    };
    let jid = job.id.clone();
    let st = state.clone();
    let uid = sess.user_id;
    tokio::spawn(async move {
        match st
            .service
            .delete_all(uid, st.tg.as_ref(), &st.settings.telegram_channel_id)
            .await
        {
            Ok(res) => st.jobs.finish_ok(&jid, "全部内容已清理", res),
            Err(e) => st.jobs.finish_err(&jid, "清空失败", &e.to_string()),
        }
    });
    json_ok(
        serde_json::to_value(job).unwrap_or(json!({})),
        StatusCode::ACCEPTED,
    )
}

pub async fn get_job(State(state): State<AppState>, Path(job_id): Path<String>) -> Response {
    match state.jobs.get(&job_id) {
        Some(j) => json_ok(serde_json::to_value(j).unwrap_or(json!({})), StatusCode::OK),
        None => json_err("作业不存在或已过期", StatusCode::NOT_FOUND, "NOT_FOUND"),
    }
}
