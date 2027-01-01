use crate::nodes::refresh_node_active_count_tx;
use crate::types::*;
use crate::{db_err, Db};
use chrono::Local;
use ht_core::security::unix_now;
use ht_core::{encode_manga, JobError, Manga, GALLERY_SOURCES};
use regex::Regex;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};
use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;
use uuid::Uuid;

fn hex_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-fA-F]{4,32}$").unwrap())
}

pub(crate) fn row_to_task(r: &Row<'_>) -> rusqlite::Result<TaskRow> {
    Ok(TaskRow {
        id: r.get("id")?,
        manga_id: r.get("manga_id")?,
        snapshot: r.get("snapshot")?,
        user_id: r.get("user_id")?,
        chat_id: r.get("chat_id")?,
        message_id: r.get("message_id")?,
        channel_message_id: r.get("channel_message_id")?,
        status: r.get("status")?,
        phase: r.get("phase")?,
        attempts: r.get("attempts")?,
        next_at: r.get("next_at")?,
        cancel_requested: r.get::<_, i64>("cancel_requested")? != 0,
        error_code: r.get("error_code")?,
        error: r.get("error")?,
        progress: r.get("progress")?,
        assigned_node_id: r.get("assigned_node_id")?,
        assigned_node_name: r.get("assigned_node_name").ok().flatten(),
        lease_token: r.get("lease_token")?,
        lease_expires_at: r.get("lease_expires_at")?,
        started_at: r.get("started_at")?,
        uploaded_at: r.get("uploaded_at")?,
        is_sharded: r.get::<_, i64>("is_sharded").unwrap_or(0) != 0,
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
        title: r.get("title").ok().flatten(),
        source: r.get("source").ok().flatten(),
        jm_id: r.get("jm_id").ok().flatten(),
    })
}

pub(crate) fn row_to_chapter(r: &Row<'_>) -> rusqlite::Result<ChapterRow> {
    Ok(ChapterRow {
        id: r.get("id")?,
        manga_id: r.get("manga_id")?,
        source_id: r.get("source_id")?,
        ordinal: r.get("ordinal")?,
        title: r.get("title")?,
        pages: r.get("pages")?,
        image_urls: r.get("image_urls")?,
        telegraph_url: r.get("telegraph_url")?,
        telegraph_urls: r.get("telegraph_urls")?,
        status: r.get("status")?,
    })
}

pub(crate) fn row_to_manga(r: &Row<'_>) -> rusqlite::Result<MangaRow> {
    Ok(MangaRow {
        id: r.get("id")?,
        source: r.get("source")?,
        source_id: r.get("source_id")?,
        title: r.get("title")?,
        authors: r.get("authors")?,
        tags: r.get("tags")?,
        cover_url: r.get("cover_url")?,
        index_url: r.get("index_url")?,
        created_at: r.get("created_at")?,
    })
}

fn row_to_batch(r: &Row<'_>) -> rusqlite::Result<BatchRow> {
    Ok(BatchRow {
        id: r.get("id")?,
        user_id: r.get("user_id")?,
        chat_id: r.get("chat_id")?,
        message_id: r.get("message_id")?,
        items: r.get("items")?,
        completed: r.get::<_, i64>("completed")? != 0,
        submit_state: r.get("submit_state")?,
        submit_progress: r.get("submit_progress")?,
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
    })
}

fn resolve_task_tx(db: &Connection, task_id: &str) -> Result<Option<TaskRow>, JobError> {
    let clean = task_id.trim();
    if clean.is_empty() {
        return Ok(None);
    }
    let exact = db
        .query_row("SELECT * FROM tasks WHERE id=?", [clean], row_to_task)
        .optional()
        .map_err(db_err)?;
    if exact.is_some() {
        return Ok(exact);
    }
    if !hex_prefix_re().is_match(clean) {
        return Ok(None);
    }
    let prefix = format!("{}*", clean.to_ascii_lowercase());
    let mut stmt = db
        .prepare("SELECT * FROM tasks WHERE id GLOB ? ORDER BY created_at DESC LIMIT 2")
        .map_err(db_err)?;
    let matches = stmt
        .query_map([prefix], row_to_task)
        .map_err(db_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_err)?;
    if matches.len() > 1 {
        return Err(JobError::validation("任务 ID 前缀不唯一，请输入更长的 ID"));
    }
    Ok(matches.into_iter().next())
}

impl Db {
    pub fn get_task(&self, task_id: &str) -> Result<Option<TaskRow>, JobError> {
        self.with_conn(|db| {
            db.query_row("SELECT * FROM tasks WHERE id=?", [task_id], row_to_task)
                .optional()
                .map_err(db_err)
        })
    }

    pub fn resolve_task(&self, task_id: &str) -> Result<Option<TaskRow>, JobError> {
        self.with_conn(|db| resolve_task_tx(db, task_id))
    }

    pub fn check_submission(
        &self,
        source: &str,
        source_id: &str,
        force: bool,
    ) -> Result<(), JobError> {
        self.with_conn(|db| {
            let row: Option<(String, String)> = db
                .query_row(
                    "SELECT t.id, t.status FROM tasks t \
                     JOIN manga m ON m.id = t.manga_id \
                     WHERE m.source = ? AND m.source_id = ? \
                     AND t.status NOT IN ('FAILED', 'CANCELLED') \
                     ORDER BY t.created_at DESC LIMIT 1",
                    [source, source_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(db_err)?;
            if let Some((_, status)) = row {
                if status == "COMPLETED" {
                    if !force {
                        let cmd = if source == "nhentai" {
                            format!("/nh {source_id} force")
                        } else if GALLERY_SOURCES.contains(&source) {
                            let prefix = match source {
                                "ehentai" => "eh",
                                "exhentai" => "ex",
                                _ => "nh",
                            };
                            format!("/{prefix} <链接> force")
                        } else {
                            "/jm <ID> force".to_string()
                        };
                        return Err(JobError::skipped(format!(
                            "该漫画已完成并发布到频道。如需强制重新抓取发布，请使用：{cmd}"
                        )));
                    }
                    return Ok(());
                }
                return Err(JobError::skipped(format!(
                    "该漫画已有正在处理的任务 (状态: {status})"
                )));
            }
            Ok(())
        })
    }

    pub fn submit_task(
        &self,
        manga: &Manga,
        user_id: i64,
        chat_id: i64,
        message_id: Option<i64>,
        force: bool,
    ) -> Result<TaskRow, JobError> {
        let now = unix_now();
        let authors_json =
            serde_json::to_string(&manga.authors).unwrap_or_else(|_| "[]".to_string());
        let tags_json = serde_json::to_string(&manga.tags).unwrap_or_else(|_| "[]".to_string());
        let snapshot = encode_manga(manga);

        self.with_tx(|db| {
            let existing_id: Option<i64> = db
                .query_row(
                    "SELECT id FROM manga WHERE source=? AND source_id=?",
                    [manga.source.as_str(), manga.source_id.as_str()],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;

            let manga_id = if let Some(mid) = existing_id {
                let active: Option<String> = db
                    .query_row(
                        "SELECT status FROM tasks WHERE manga_id=? AND status NOT IN ('COMPLETED','FAILED','CANCELLED') LIMIT 1",
                        [mid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(db_err)?;
                if let Some(status) = active {
                    return Err(JobError::skipped(format!(
                        "该漫画已有正在处理的任务 (状态: {status})"
                    )));
                }
                if force {
                    db.execute(
                        "UPDATE manga SET title=?, authors=?, tags=?, cover_url=?, index_url=NULL WHERE id=?",
                        params![manga.title, authors_json, tags_json, manga.cover_url, mid],
                    )
                    .map_err(db_err)?;
                    db.execute(
                        "UPDATE chapters SET telegraph_url=NULL, telegraph_urls=NULL, image_urls=NULL, pages=NULL, status='PENDING' WHERE manga_id=?",
                        [mid],
                    )
                    .map_err(db_err)?;
                } else {
                    db.execute(
                        "UPDATE manga SET title=?, authors=?, tags=?, cover_url=? WHERE id=?",
                        params![manga.title, authors_json, tags_json, manga.cover_url, mid],
                    )
                    .map_err(db_err)?;
                }
                mid
            } else {
                db.execute(
                    "INSERT INTO manga(source, source_id, title, authors, tags, cover_url, created_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?)",
                    params![
                        manga.source,
                        manga.source_id,
                        manga.title,
                        authors_json,
                        tags_json,
                        manga.cover_url,
                        now
                    ],
                )
                .map_err(db_err)?;
                db.last_insert_rowid()
            };

            if !manga.chapters.is_empty() {
                if manga.chapters.len() <= 500 {
                    let mut sql_params: Vec<rusqlite::types::Value> = vec![manga_id.into()];
                    let placeholders: Vec<&str> = manga
                        .chapters
                        .iter()
                        .map(|ch| {
                            sql_params.push(ch.source_id.clone().into());
                            "?"
                        })
                        .collect();
                    let sql = format!(
                        "DELETE FROM chapters WHERE manga_id=? AND source_id NOT IN ({})",
                        placeholders.join(",")
                    );
                    db.execute(&sql, params_from_iter(sql_params))
                        .map_err(db_err)?;
                } else {
                    let wanted: HashSet<&str> =
                        manga.chapters.iter().map(|c| c.source_id.as_str()).collect();
                    let mut stmt = db
                        .prepare("SELECT source_id FROM chapters WHERE manga_id=?")
                        .map_err(db_err)?;
                    let stale: Vec<String> = stmt
                        .query_map([manga_id], |r| r.get::<_, String>(0))
                        .map_err(db_err)?
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(db_err)?
                        .into_iter()
                        .filter(|sid| !wanted.contains(sid.as_str()))
                        .collect();
                    drop(stmt);
                    for chunk in stale.chunks(500) {
                        let ph = vec!["?"; chunk.len()].join(",");
                        let mut sql_params: Vec<rusqlite::types::Value> = vec![manga_id.into()];
                        sql_params.extend(chunk.iter().cloned().map(Into::into));
                        db.execute(
                            &format!(
                                "DELETE FROM chapters WHERE manga_id=? AND source_id IN ({ph})"
                            ),
                            params_from_iter(sql_params),
                        )
                        .map_err(db_err)?;
                    }
                }
            }

            for ch in &manga.chapters {
                db.execute(
                    "INSERT INTO chapters(manga_id, source_id, ordinal, title) VALUES (?, ?, ?, ?) \
                     ON CONFLICT(manga_id, source_id) DO UPDATE SET ordinal=excluded.ordinal, title=excluded.title",
                    params![manga_id, ch.source_id, ch.ordinal, ch.title],
                )
                .map_err(db_err)?;
            }

            let task_id = Uuid::new_v4().simple().to_string();
            db.execute(
                "INSERT INTO tasks(id, manga_id, snapshot, user_id, chat_id, message_id, status, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, 'QUEUED', ?, ?)",
                params![task_id, manga_id, snapshot, user_id, chat_id, message_id, now, now],
            )
            .map_err(db_err)?;
            db.query_row("SELECT * FROM tasks WHERE id=?", [&task_id], row_to_task)
                .map_err(db_err)
        })
    }

    pub fn update_task(&self, task_id: &str, patch: TaskPatch) -> Result<(), JobError> {
        let now = unix_now();
        self.with_tx(|db| {
            let mut sets: Vec<&str> = Vec::new();
            let mut vals: Vec<rusqlite::types::Value> = Vec::new();
            if let Some(v) = patch.status {
                sets.push("status=?");
                vals.push(v.into());
            }
            if let Some(v) = patch.phase {
                sets.push("phase=?");
                vals.push(v.into());
            }
            if let Some(v) = patch.attempts {
                sets.push("attempts=?");
                vals.push(v.into());
            }
            if let Some(v) = patch.next_at {
                sets.push("next_at=?");
                vals.push(v.into());
            }
            if let Some(v) = patch.cancel_requested {
                sets.push("cancel_requested=?");
                vals.push((i64::from(v)).into());
            }
            if let Some(v) = patch.error_code {
                sets.push("error_code=?");
                vals.push(v.into());
            }
            if let Some(v) = patch.error {
                sets.push("error=?");
                vals.push(v.into());
            }
            if let Some(v) = patch.progress {
                sets.push("progress=?");
                vals.push(v.into());
            }
            if let Some(v) = patch.channel_message_id {
                sets.push("channel_message_id=?");
                vals.push(v.into());
            }
            if let Some(v) = patch.message_id {
                sets.push("message_id=?");
                vals.push(v.into());
            }
            if sets.is_empty() {
                return Ok(());
            }
            sets.push("updated_at=?");
            vals.push(now.into());
            vals.push(task_id.to_string().into());
            let sql = format!("UPDATE tasks SET {} WHERE id=?", sets.join(", "));
            db.execute(&sql, params_from_iter(vals)).map_err(db_err)?;
            Ok(())
        })
    }

    pub fn finish_task(
        &self,
        task_id: &str,
        status: &str,
        error_code: Option<&str>,
        error: Option<&str>,
    ) -> Result<(), JobError> {
        let now = unix_now();
        self.with_tx(|db| {
            let assigned: Option<String> = db
                .query_row(
                    "SELECT assigned_node_id FROM tasks WHERE id=?",
                    [task_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?
                .flatten();
            let changed = db
                .execute(
                    "UPDATE tasks SET status=?, error_code=?, error=?, assigned_node_id=NULL, \
                     lease_token=NULL, lease_expires_at=NULL, updated_at=? \
                     WHERE id=? AND status NOT IN ('COMPLETED','FAILED','CANCELLED')",
                    params![status, error_code, error, now, task_id],
                )
                .map_err(db_err)?;
            if changed > 0 {
                if let Some(nid) = assigned {
                    refresh_node_active_count_tx(db, &nid, now)?;
                }
            }
            if matches!(status, "COMPLETED" | "FAILED" | "CANCELLED") {
                let mut sn_stmt = db
                    .prepare(
                        "SELECT DISTINCT assigned_node_id FROM task_shards \
                         WHERE task_id=? AND status='RUNNING' AND assigned_node_id IS NOT NULL",
                    )
                    .map_err(db_err)?;
                let shard_nodes = sn_stmt
                    .query_map([task_id], |r| r.get::<_, String>(0))
                    .map_err(db_err)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(db_err)?;
                drop(sn_stmt);
                db.execute(
                    "UPDATE task_shards SET status='CANCELLED', assigned_node_id=NULL, \
                     lease_token=NULL, lease_expires_at=NULL, updated_at=? \
                     WHERE task_id=? AND status IN ('PENDING','RUNNING')",
                    params![now, task_id],
                )
                .map_err(db_err)?;
                for nid in shard_nodes {
                    refresh_node_active_count_tx(db, &nid, now)?;
                }
            }
            Ok(())
        })
    }

    pub fn fail_unsharded_queued_task(
        &self,
        task_id: &str,
        error_code: &str,
        error: &str,
    ) -> Result<bool, JobError> {
        let now = unix_now();
        self.with_tx(|db| {
            let changed = db
                .execute(
                    "UPDATE tasks SET status='FAILED', phase='plan', error_code=?, error=?, \
                     updated_at=? \
                     WHERE id=? AND status='QUEUED' AND is_sharded=0 \
                     AND assigned_node_id IS NULL AND cancel_requested=0",
                    params![error_code, error, now, task_id],
                )
                .map_err(db_err)?;
            Ok(changed > 0)
        })
    }

    pub fn request_cancel(&self, task_id: &str) -> Result<(), JobError> {
        let now = unix_now();
        self.with_tx(|db| {
            let row = resolve_task_tx(db, task_id)?
                .ok_or_else(|| JobError::validation("任务不存在"))?;
            if TERMINAL_STATUSES.contains(&row.status.as_str()) {
                return Err(JobError::validation("任务已经结束，无法取消"));
            }
            if matches!(
                row.status.as_str(),
                "QUEUED" | "RETRY_WAIT" | "PAUSED_DISK" | "READY_TO_PUBLISH"
            ) || (row.is_sharded && row.status != "PUBLISHING")
            {
                db.execute(
                    "UPDATE tasks SET cancel_requested=1, status='CANCELLED', error_code='CANCELLED', \
                     error='任务已取消', assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, \
                     updated_at=? WHERE id=? AND status NOT IN ('COMPLETED','FAILED','CANCELLED','PUBLISHING')",
                    params![now, row.id],
                )
                .map_err(db_err)?;
            } else {
                db.execute(
                    "UPDATE tasks SET cancel_requested=1, status='CANCEL_REQUESTED', updated_at=? \
                     WHERE id=? AND status NOT IN ('COMPLETED','FAILED','CANCELLED','CANCEL_REQUESTED')",
                    params![now, row.id],
                )
                .map_err(db_err)?;
            }
            if let Some(nid) = row.assigned_node_id {
                refresh_node_active_count_tx(db, &nid, now)?;
            }
            let mut shard_nodes = HashSet::new();
            let mut s_stmt = db
                .prepare("SELECT DISTINCT assigned_node_id FROM task_shards WHERE task_id=? AND assigned_node_id IS NOT NULL")
                .map_err(db_err)?;
            for nid in s_stmt
                .query_map([&row.id], |r| r.get::<_, String>(0))
                .map_err(db_err)?
            {
                shard_nodes.insert(nid.map_err(db_err)?);
            }
            drop(s_stmt);
            db.execute(
                "UPDATE task_shards SET status='CANCELLED', assigned_node_id=NULL, \
                 lease_token=NULL, lease_expires_at=NULL, updated_at=? \
                 WHERE task_id=? AND status IN ('PENDING','RUNNING')",
                params![now, row.id],
            )
            .map_err(db_err)?;
            for nid in shard_nodes {
                refresh_node_active_count_tx(db, &nid, now)?;
            }
            Ok(())
        })
    }

    pub fn cancel_tasks(&self, task_ids: &[String]) -> Result<usize, JobError> {
        let mut seen = HashSet::new();
        let clean: Vec<String> = task_ids
            .iter()
            .filter(|id| !id.is_empty() && seen.insert((*id).clone()))
            .cloned()
            .collect();
        if clean.is_empty() {
            return Ok(0);
        }
        let now = unix_now();
        self.with_tx(|db| {
            let mut node_ids = HashSet::new();
            let mut total_cancelled = 0usize;
            for chunk in clean.chunks(500) {
                let ph = vec!["?"; chunk.len()].join(",");
                let node_sql = format!(
                    "SELECT DISTINCT assigned_node_id FROM tasks WHERE id IN ({ph}) AND assigned_node_id IS NOT NULL"
                );
                let mut stmt = db.prepare(&node_sql).map_err(db_err)?;
                for nid in stmt
                    .query_map(
                        params_from_iter(chunk.iter().cloned().map(rusqlite::types::Value::from)),
                        |r| r.get::<_, String>(0),
                    )
                    .map_err(db_err)?
                {
                    node_ids.insert(nid.map_err(db_err)?);
                }
                drop(stmt);

                let mut p1: Vec<rusqlite::types::Value> = vec![now.into()];
                p1.extend(chunk.iter().cloned().map(Into::into));
                let c1 = db
                    .execute(
                        &format!(
                            "UPDATE tasks SET cancel_requested=1, status='CANCELLED', error_code='CANCELLED', \
                             error='任务已取消', assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? \
                             WHERE id IN ({ph}) AND (status IN ('QUEUED','RETRY_WAIT','PAUSED_DISK','READY_TO_PUBLISH') \
                             OR (is_sharded=1 AND status NOT IN ('COMPLETED','FAILED','CANCELLED','PUBLISHING')))"
                        ),
                        params_from_iter(p1),
                    )
                    .map_err(db_err)?;

                let mut p2: Vec<rusqlite::types::Value> = vec![now.into()];
                p2.extend(chunk.iter().cloned().map(Into::into));
                let c2 = db
                    .execute(
                        &format!(
                            "UPDATE tasks SET cancel_requested=1, status='CANCEL_REQUESTED', updated_at=? \
                             WHERE id IN ({ph}) AND status NOT IN ('COMPLETED','FAILED','CANCELLED','CANCEL_REQUESTED')"
                        ),
                        params_from_iter(p2),
                    )
                    .map_err(db_err)?;
                let mut sp_stmt = db
                    .prepare(&format!(
                        "SELECT DISTINCT assigned_node_id FROM task_shards WHERE task_id IN ({ph}) AND assigned_node_id IS NOT NULL"
                    ))
                    .map_err(db_err)?;
                for nid in sp_stmt
                    .query_map(
                        params_from_iter(chunk.iter().cloned().map(rusqlite::types::Value::from)),
                        |r| r.get::<_, String>(0),
                    )
                    .map_err(db_err)?
                {
                    node_ids.insert(nid.map_err(db_err)?);
                }
                drop(sp_stmt);
                let mut ps: Vec<rusqlite::types::Value> = vec![now.into()];
                ps.extend(chunk.iter().cloned().map(Into::into));
                db.execute(
                    &format!(
                        "UPDATE task_shards SET status='CANCELLED', assigned_node_id=NULL, \
                         lease_token=NULL, lease_expires_at=NULL, updated_at=? \
                         WHERE task_id IN ({ph}) AND status IN ('PENDING','RUNNING')"
                    ),
                    params_from_iter(ps),
                )
                .map_err(db_err)?;
                total_cancelled += c1 + c2;
            }

            for nid in node_ids {
                refresh_node_active_count_tx(db, &nid, now)?;
            }
            Ok(total_cancelled)
        })
    }

    pub fn next_task(&self) -> Result<Option<TaskRow>, JobError> {
        let now = unix_now();
        self.with_conn(|db| {
            db.query_row(
                "SELECT * FROM tasks WHERE (status='QUEUED' OR (status='RETRY_WAIT' AND next_at <= ?)) \
                 AND cancel_requested=0 AND assigned_node_id IS NULL \
                 ORDER BY created_at ASC, rowid ASC LIMIT 1",
                [now],
                row_to_task,
            )
            .optional()
            .map_err(db_err)
        })
    }

    pub fn resume_paused_disk(&self) -> Result<usize, JobError> {
        let now = unix_now();
        self.with_tx(|db| {
            db.execute(
                "UPDATE tasks SET status='QUEUED', phase='queued', error_code=NULL, error=NULL, \
                 progress='磁盘空间已恢复，重新排队', updated_at=? \
                 WHERE status='PAUSED_DISK' AND cancel_requested=0",
                [now],
            )
            .map_err(db_err)
        })
    }

    pub fn recover(&self, multi_node: bool) -> Result<(), JobError> {
        let now = unix_now();
        self.with_tx(|db| {
            if !multi_node {
                db.execute(
                    "UPDATE tasks SET status='CANCELLED', error_code='CANCELLED', \
                     error='任务已取消；已发布的文件保留', assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? \
                     WHERE cancel_requested=1 AND status NOT IN ('COMPLETED','FAILED','CANCELLED')",
                    [now],
                )
                .map_err(db_err)?;
                db.execute(
                    "UPDATE tasks SET status='QUEUED', phase='queued', progress='正在准备重新处理', \
                     is_sharded=0, assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? \
                     WHERE status IN ('DOWNLOADING','UPLOADING','READY_TO_PUBLISH','PUBLISHING','CANCEL_REQUESTED')",
                    [now],
                )
                .map_err(db_err)?;
                db.execute(
                    "UPDATE task_shards SET status='CANCELLED', assigned_node_id=NULL, \
                     lease_token=NULL, lease_expires_at=NULL, updated_at=? \
                     WHERE status IN ('PENDING','RUNNING')",
                    [now],
                )
                .map_err(db_err)?;
                db.execute(
                    "UPDATE nodes SET active_tasks=0, updated_at=? WHERE active_tasks != 0",
                    [now],
                )
                .map_err(db_err)?;
            } else {
                db.execute(
                    "UPDATE tasks SET status='CANCELLED', error_code='CANCELLED', \
                     error='任务已取消；已发布的文件保留', assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? \
                     WHERE cancel_requested=1 AND status NOT IN ('COMPLETED','FAILED','CANCELLED') \
                     AND (assigned_node_id IS NULL OR assigned_node_id='local' OR lease_expires_at IS NULL OR lease_expires_at <= ?)",
                    params![now, now],
                )
                .map_err(db_err)?;
                db.execute(
                    "UPDATE tasks SET status='READY_TO_PUBLISH', phase='publish', \
                     progress='主节点已重启，等待重新发布', assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? \
                     WHERE status='PUBLISHING'",
                    [now],
                )
                .map_err(db_err)?;
                db.execute(
                    "UPDATE tasks SET status='QUEUED', phase='queued', progress='正在准备重新处理', \
                     assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? \
                     WHERE status IN ('DOWNLOADING','UPLOADING','CANCEL_REQUESTED') \
                     AND is_sharded=0 \
                     AND (assigned_node_id IS NULL OR assigned_node_id='local' OR lease_expires_at IS NULL OR lease_expires_at <= ?)",
                    params![now, now],
                )
                .map_err(db_err)?;
                db.execute(
                    "UPDATE task_shards SET status='PENDING', assigned_node_id=NULL, \
                     lease_token=NULL, lease_expires_at=NULL, updated_at=? \
                     WHERE status='RUNNING' \
                     AND (assigned_node_id IS NULL OR assigned_node_id='local' OR lease_expires_at IS NULL OR lease_expires_at <= ?)",
                    params![now, now],
                )
                .map_err(db_err)?;
                db.execute(
                    "UPDATE task_shards SET lease_expires_at=MAX(lease_expires_at, ?), updated_at=? \
                     WHERE status='RUNNING' \
                     AND assigned_node_id IS NOT NULL AND assigned_node_id != 'local' AND lease_expires_at > ?",
                    params![now + 30.0, now, now],
                )
                .map_err(db_err)?;
                db.execute(
                    "UPDATE tasks SET lease_expires_at=MAX(lease_expires_at, ?), updated_at=? \
                     WHERE status IN ('DOWNLOADING','UPLOADING','CANCEL_REQUESTED') \
                     AND assigned_node_id IS NOT NULL AND assigned_node_id != 'local' AND lease_expires_at > ?",
                    params![now + 30.0, now, now],
                )
                .map_err(db_err)?;
                db.execute(
                    "UPDATE nodes SET active_tasks=( \
                     (SELECT COUNT(*) FROM tasks WHERE tasks.assigned_node_id=nodes.id \
                     AND tasks.status IN ('DOWNLOADING','UPLOADING','CANCEL_REQUESTED')) + \
                     (SELECT COUNT(*) FROM task_shards WHERE task_shards.assigned_node_id=nodes.id \
                     AND task_shards.status='RUNNING')), updated_at=?",
                    [now],
                )
                .map_err(db_err)?;
            }
            db.execute(
                "UPDATE batches SET submit_state='READY', updated_at=? WHERE submit_state='SUBMITTING'",
                [now],
            )
            .map_err(db_err)?;
            Ok(())
        })
    }

    pub fn list_tasks(&self, limit: i64, active_only: bool) -> Result<Vec<TaskRow>, JobError> {
        let safe_limit = limit.clamp(1, 500);
        let where_sql = if active_only {
            "WHERE t.status NOT IN ('COMPLETED','FAILED','CANCELLED')"
        } else {
            ""
        };
        let sql = format!(
            "SELECT t.*, m.title, m.source, m.source_id AS jm_id, n.name AS assigned_node_name \
             FROM tasks t \
             JOIN manga m ON m.id = t.manga_id \
             LEFT JOIN nodes n ON n.id = t.assigned_node_id \
             {where_sql} \
             ORDER BY t.created_at DESC, t.rowid DESC LIMIT ?"
        );
        self.with_conn(|db| {
            let mut stmt = db.prepare(&sql).map_err(db_err)?;
            let rows = stmt
                .query_map([safe_limit], row_to_task)
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            Ok(rows)
        })
    }

    pub fn get_tasks_by_ids(
        &self,
        task_ids: &[String],
    ) -> Result<BTreeMap<String, TaskRow>, JobError> {
        let mut seen = HashSet::new();
        let clean: Vec<String> = task_ids
            .iter()
            .filter(|id| !id.is_empty() && seen.insert((*id).clone()))
            .cloned()
            .collect();
        if clean.is_empty() {
            return Ok(BTreeMap::new());
        }
        self.with_conn(|db| {
            let mut out = BTreeMap::new();
            for chunk in clean.chunks(500) {
                let ph = vec!["?"; chunk.len()].join(",");
                let sql = format!(
                    "SELECT t.*, m.title, m.source, m.source_id AS jm_id, n.name AS assigned_node_name \
                     FROM tasks t \
                     LEFT JOIN manga m ON m.id = t.manga_id \
                     LEFT JOIN nodes n ON n.id = t.assigned_node_id \
                     WHERE t.id IN ({ph})"
                );
                let mut stmt = db.prepare(&sql).map_err(db_err)?;
                let rows = stmt
                    .query_map(
                        params_from_iter(chunk.iter().cloned().map(rusqlite::types::Value::from)),
                        row_to_task,
                    )
                    .map_err(db_err)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(db_err)?;
                for t in rows {
                    out.insert(t.id.clone(), t);
                }
            }
            Ok(out)
        })
    }

    pub fn chapters(&self, manga_id: i64) -> Result<Vec<ChapterRow>, JobError> {
        self.with_conn(|db| {
            let mut stmt = db
                .prepare("SELECT * FROM chapters WHERE manga_id=? ORDER BY ordinal ASC, id ASC")
                .map_err(db_err)?;
            let rows = stmt
                .query_map([manga_id], row_to_chapter)
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            Ok(rows)
        })
    }

    pub fn update_chapter(&self, chapter_id: i64, patch: ChapterPatch) -> Result<(), JobError> {
        self.with_tx(|db| {
            let mut sets: Vec<&str> = Vec::new();
            let mut vals: Vec<rusqlite::types::Value> = Vec::new();
            if let Some(v) = patch.ordinal {
                sets.push("ordinal=?");
                vals.push(v.into());
            }
            if let Some(v) = patch.title {
                sets.push("title=?");
                vals.push(v.into());
            }
            if let Some(v) = patch.pages {
                sets.push("pages=?");
                vals.push(v.into());
            }
            if let Some(v) = patch.image_urls {
                sets.push("image_urls=?");
                vals.push(v.into());
            }
            if let Some(v) = patch.telegraph_url {
                sets.push("telegraph_url=?");
                vals.push(v.into());
            }
            if let Some(v) = patch.telegraph_urls {
                sets.push("telegraph_urls=?");
                vals.push(v.into());
            }
            if let Some(v) = patch.status {
                sets.push("status=?");
                vals.push(v.into());
            }
            if sets.is_empty() {
                return Ok(());
            }
            vals.push(chapter_id.into());
            let sql = format!("UPDATE chapters SET {} WHERE id=?", sets.join(", "));
            db.execute(&sql, params_from_iter(vals)).map_err(db_err)?;
            Ok(())
        })
    }

    pub fn update_manga(&self, manga_id: i64, patch: MangaPatch) -> Result<(), JobError> {
        self.with_tx(|db| {
            let mut sets: Vec<&str> = Vec::new();
            let mut vals: Vec<rusqlite::types::Value> = Vec::new();
            if let Some(v) = patch.title {
                sets.push("title=?");
                vals.push(v.into());
            }
            if let Some(v) = patch.authors {
                sets.push("authors=?");
                vals.push(v.into());
            }
            if let Some(v) = patch.tags {
                sets.push("tags=?");
                vals.push(v.into());
            }
            if let Some(v) = patch.cover_url {
                sets.push("cover_url=?");
                vals.push(v.into());
            }
            if let Some(v) = patch.index_url {
                sets.push("index_url=?");
                vals.push(v.into());
            }
            if sets.is_empty() {
                return Ok(());
            }
            vals.push(manga_id.into());
            let sql = format!("UPDATE manga SET {} WHERE id=?", sets.join(", "));
            db.execute(&sql, params_from_iter(vals)).map_err(db_err)?;
            Ok(())
        })
    }

    pub fn apply_republish_updates(
        &self,
        manga_id: i64,
        chapter_updates: &[(i64, String, Vec<String>)],
        new_index_url: Option<&str>,
        target_task_id: Option<&str>,
        new_msg_id: i64,
    ) -> Result<(), JobError> {
        let now = unix_now();
        self.with_tx(|db| {
            for (cid, primary, all) in chapter_updates {
                let tg_urls_json = if all.len() > 1 {
                    Some(serde_json::to_string(all).unwrap_or_default())
                } else {
                    None
                };
                db.execute(
                    "UPDATE chapters SET telegraph_url=?, telegraph_urls=?, status='COMPLETED' \
                     WHERE id=? AND manga_id=?",
                    params![primary, tg_urls_json, cid, manga_id],
                )
                .map_err(db_err)?;
            }
            db.execute(
                "UPDATE manga SET index_url=? WHERE id=?",
                params![new_index_url, manga_id],
            )
            .map_err(db_err)?;
            if let Some(tid) = target_task_id {
                db.execute(
                    "UPDATE tasks SET channel_message_id=?, updated_at=? WHERE id=? AND manga_id=?",
                    params![new_msg_id, now, tid, manga_id],
                )
                .map_err(db_err)?;
            }
            Ok(())
        })
    }

    pub fn count_manga(&self) -> Result<i64, JobError> {
        self.with_conn(|db| {
            db.query_row("SELECT COUNT(*) FROM manga", [], |r| r.get(0))
                .map_err(db_err)
        })
    }

    pub fn count_active_tasks(&self) -> Result<i64, JobError> {
        self.with_conn(|db| {
            db.query_row(
                "SELECT COUNT(*) FROM tasks WHERE status NOT IN ('COMPLETED','FAILED','CANCELLED')",
                [],
                |r| r.get(0),
            )
            .map_err(db_err)
        })
    }

    pub fn get_manga(&self, source: &str, source_id: &str) -> Result<Option<MangaRow>, JobError> {
        self.with_conn(|db| {
            db.query_row(
                "SELECT * FROM manga WHERE source=? AND source_id=?",
                [source, source_id],
                row_to_manga,
            )
            .optional()
            .map_err(db_err)
        })
    }

    pub fn get_manga_with_details(
        &self,
        source: &str,
        source_id: &str,
    ) -> Result<Option<MangaWithDetails>, JobError> {
        self.with_conn(|db| {
            let manga = match db
                .query_row(
                    "SELECT * FROM manga WHERE source=? AND source_id=?",
                    [source, source_id],
                    row_to_manga,
                )
                .optional()
                .map_err(db_err)?
            {
                Some(m) => m,
                None => return Ok(None),
            };
            let mut ch_stmt = db
                .prepare("SELECT * FROM chapters WHERE manga_id=? ORDER BY ordinal ASC, id ASC")
                .map_err(db_err)?;
            let chapters = ch_stmt
                .query_map([manga.id], row_to_chapter)
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            let mut t_stmt = db
                .prepare("SELECT * FROM tasks WHERE manga_id=? ORDER BY created_at DESC, id DESC")
                .map_err(db_err)?;
            let tasks = t_stmt
                .query_map([manga.id], row_to_task)
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            Ok(Some(MangaWithDetails {
                manga,
                chapters,
                tasks,
            }))
        })
    }

    pub fn list_manga_with_details(&self) -> Result<Vec<MangaWithDetails>, JobError> {
        self.with_conn(|db| {
            let mut m_stmt = db
                .prepare("SELECT * FROM manga ORDER BY created_at DESC, id DESC")
                .map_err(db_err)?;
            let mangas = m_stmt
                .query_map([], row_to_manga)
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            if mangas.is_empty() {
                return Ok(Vec::new());
            }

            let mut chapters_map: BTreeMap<i64, Vec<ChapterRow>> = BTreeMap::new();
            let mut ch_stmt = db
                .prepare("SELECT * FROM chapters ORDER BY manga_id ASC, ordinal ASC, id ASC")
                .map_err(db_err)?;
            for row in ch_stmt.query_map([], row_to_chapter).map_err(db_err)? {
                let ch = row.map_err(db_err)?;
                chapters_map.entry(ch.manga_id).or_default().push(ch);
            }

            let mut tasks_map: BTreeMap<i64, Vec<TaskRow>> = BTreeMap::new();
            let mut t_stmt = db
                .prepare("SELECT * FROM tasks ORDER BY created_at DESC, id DESC")
                .map_err(db_err)?;
            for row in t_stmt.query_map([], row_to_task).map_err(db_err)? {
                let t = row.map_err(db_err)?;
                tasks_map.entry(t.manga_id).or_default().push(t);
            }

            Ok(mangas
                .into_iter()
                .map(|m| {
                    let mid = m.id;
                    MangaWithDetails {
                        manga: m,
                        chapters: chapters_map.remove(&mid).unwrap_or_default(),
                        tasks: tasks_map.remove(&mid).unwrap_or_default(),
                    }
                })
                .collect())
        })
    }

    pub fn delete_manga(
        &self,
        source: &str,
        source_id: &str,
    ) -> Result<Option<MangaWithDetails>, JobError> {
        self.with_tx(|db| {
            let manga = match db
                .query_row(
                    "SELECT * FROM manga WHERE source=? AND source_id=?",
                    [source, source_id],
                    row_to_manga,
                )
                .optional()
                .map_err(db_err)?
            {
                Some(m) => m,
                None => return Ok(None),
            };
            let active_cnt: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM tasks WHERE manga_id=? \
                     AND status NOT IN ('COMPLETED','FAILED','CANCELLED')",
                    [manga.id],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            if active_cnt > 0 {
                return Err(JobError::validation(
                    "该漫画存在未结束的下载或发布任务，请先取消后再删除",
                ));
            }
            let mut ch_stmt = db
                .prepare("SELECT * FROM chapters WHERE manga_id=?")
                .map_err(db_err)?;
            let chapters = ch_stmt
                .query_map([manga.id], row_to_chapter)
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            drop(ch_stmt);

            let mut t_stmt = db
                .prepare("SELECT * FROM tasks WHERE manga_id=?")
                .map_err(db_err)?;
            let tasks = t_stmt
                .query_map([manga.id], row_to_task)
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            drop(t_stmt);

            db.execute("DELETE FROM tasks WHERE manga_id=?", [manga.id])
                .map_err(db_err)?;
            db.execute("DELETE FROM chapters WHERE manga_id=?", [manga.id])
                .map_err(db_err)?;
            db.execute("DELETE FROM manga WHERE id=?", [manga.id])
                .map_err(db_err)?;

            Ok(Some(MangaWithDetails {
                manga,
                chapters,
                tasks,
            }))
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_batch(
        &self,
        user_id: i64,
        chat_id: i64,
        message_id: Option<i64>,
        items_json: &str,
        completed: bool,
        submit_state: &str,
        submit_progress: &str,
    ) -> Result<BatchRow, JobError> {
        let id = Uuid::new_v4().simple().to_string();
        let now = unix_now();
        self.with_tx(|db| {
            db.execute(
                "INSERT INTO batches(id, user_id, chat_id, message_id, items, completed, submit_state, submit_progress, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![id, user_id, chat_id, message_id, items_json, i64::from(completed), submit_state, submit_progress, now, now],
            )
            .map_err(db_err)?;
            db.query_row("SELECT * FROM batches WHERE id=?", [&id], row_to_batch)
                .map_err(db_err)
        })
    }

    pub fn update_batch(
        &self,
        batch_id: &str,
        message_id: Option<i64>,
        items_json: Option<&str>,
        completed: Option<bool>,
        submit_state: Option<&str>,
        submit_progress: Option<&str>,
    ) -> Result<(), JobError> {
        let now = unix_now();
        self.with_tx(|db| {
            let mut sets: Vec<&str> = Vec::new();
            let mut vals: Vec<rusqlite::types::Value> = Vec::new();
            if let Some(v) = message_id {
                sets.push("message_id=?");
                vals.push(v.into());
            }
            if let Some(v) = items_json {
                sets.push("items=?");
                vals.push(v.to_string().into());
            }
            if let Some(v) = completed {
                sets.push("completed=?");
                vals.push(i64::from(v).into());
            }
            if let Some(v) = submit_state {
                sets.push("submit_state=?");
                vals.push(v.to_string().into());
            }
            if let Some(v) = submit_progress {
                sets.push("submit_progress=?");
                vals.push(v.to_string().into());
            }
            if sets.is_empty() {
                return Ok(());
            }
            sets.push("updated_at=?");
            vals.push(now.into());
            vals.push(batch_id.to_string().into());
            let sql = format!("UPDATE batches SET {} WHERE id=?", sets.join(", "));
            db.execute(&sql, params_from_iter(vals)).map_err(db_err)?;
            Ok(())
        })
    }

    pub fn get_batch(&self, batch_id: &str) -> Result<Option<BatchRow>, JobError> {
        self.with_conn(|db| {
            db.query_row("SELECT * FROM batches WHERE id=?", [batch_id], row_to_batch)
                .optional()
                .map_err(db_err)
        })
    }

    pub fn active_batches(&self, limit: i64) -> Result<Vec<BatchRow>, JobError> {
        let safe_limit = limit.clamp(1, 500);
        self.with_conn(|db| {
            let mut stmt = db
                .prepare("SELECT * FROM batches WHERE completed=0 ORDER BY created_at ASC, rowid ASC LIMIT ?")
                .map_err(db_err)?;
            let rows = stmt
                .query_map([safe_limit], row_to_batch)
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            Ok(rows)
        })
    }

    pub fn list_batches(
        &self,
        active_only: Option<bool>,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<BatchRow>, i64), JobError> {
        let where_sql = match active_only {
            Some(true) => "WHERE completed=0",
            Some(false) => "WHERE completed=1",
            None => "",
        };
        let lim = limit.clamp(1, 100);
        let off = offset.max(0);
        self.with_conn(|db| {
            let total: i64 = db
                .query_row(&format!("SELECT COUNT(*) FROM batches {where_sql}"), [], |r| r.get(0))
                .map_err(db_err)?;
            let mut stmt = db
                .prepare(&format!(
                    "SELECT * FROM batches {where_sql} ORDER BY created_at DESC, rowid DESC LIMIT ? OFFSET ?"
                ))
                .map_err(db_err)?;
            let rows = stmt
                .query_map([lim, off], row_to_batch)
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            Ok((rows, total))
        })
    }

    pub fn mark_batch_completed(&self, batch_id: &str) -> Result<(), JobError> {
        let now = unix_now();
        self.with_tx(|db| {
            db.execute(
                "UPDATE batches SET completed=1, updated_at=? WHERE id=?",
                params![now, batch_id],
            )
            .map_err(db_err)?;
            Ok(())
        })
    }

    pub fn clear_batches(&self) -> Result<usize, JobError> {
        self.with_tx(|db| db.execute("DELETE FROM batches", []).map_err(db_err))
    }

    pub fn latest_task_statuses(
        &self,
        pairs: &[(String, String)],
    ) -> Result<BTreeMap<(String, String), String>, JobError> {
        let mut out = BTreeMap::new();
        if pairs.is_empty() {
            return Ok(out);
        }
        self.with_conn(|db| {
            for chunk in pairs.chunks(200) {
                let clauses = vec!["(m.source = ? AND m.source_id = ?)"; chunk.len()].join(" OR ");
                let mut params_v: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() * 2);
                for (s, sid) in chunk {
                    params_v.push(s.clone().into());
                    params_v.push(sid.clone().into());
                }
                let sql = format!(
                    "SELECT m.source, m.source_id, t.status FROM manga m \
                     JOIN tasks t ON t.id = ( \
                         SELECT t2.id FROM tasks t2 WHERE t2.manga_id = m.id \
                         ORDER BY t2.created_at DESC, t2.rowid DESC LIMIT 1 \
                     ) WHERE {clauses}"
                );
                let mut stmt = db.prepare(&sql).map_err(db_err)?;
                for row in stmt
                    .query_map(params_from_iter(params_v), |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    })
                    .map_err(db_err)?
                {
                    let (src, sid, st) = row.map_err(db_err)?;
                    out.insert((src, sid), st);
                }
            }
            Ok(out)
        })
    }

    pub fn overview_stats(&self) -> Result<OverviewStats, JobError> {
        let midnight_ts = Local::now()
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .and_then(|dt| {
                let res = dt.and_local_timezone(Local);
                res.earliest().or_else(|| res.latest())
            })
            .map(|dt| dt.timestamp() as f64)
            .unwrap_or(0.0);

        self.with_conn(|db| {
            let chapter_total: i64 = db
                .query_row("SELECT COUNT(*) FROM chapters", [], |r| r.get(0))
                .map_err(db_err)?;
            let mut manga_by_source = BTreeMap::new();
            let mut stmt = db
                .prepare("SELECT source, COUNT(*) FROM manga GROUP BY source")
                .map_err(db_err)?;
            for row in stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .map_err(db_err)?
            {
                let (s, c) = row.map_err(db_err)?;
                manga_by_source.insert(s, c);
            }
            drop(stmt);
            let manga_total: i64 = manga_by_source.values().sum();

            let mut task_counts = BTreeMap::new();
            let mut stmt = db
                .prepare("SELECT status, COUNT(*) FROM tasks GROUP BY status")
                .map_err(db_err)?;
            for row in stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .map_err(db_err)?
            {
                let (s, c) = row.map_err(db_err)?;
                task_counts.insert(s, c);
            }
            drop(stmt);

            let completed_today: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM tasks WHERE status='COMPLETED' AND updated_at >= ?",
                    [midnight_ts],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            let active_batches: i64 = db
                .query_row("SELECT COUNT(*) FROM batches WHERE completed=0", [], |r| {
                    r.get(0)
                })
                .map_err(db_err)?;

            let queued_tasks = ["QUEUED", "RETRY_WAIT", "PAUSED_DISK"]
                .iter()
                .map(|k| *task_counts.get(*k).unwrap_or(&0))
                .sum();
            let running_tasks = [
                "DOWNLOADING",
                "UPLOADING",
                "READY_TO_PUBLISH",
                "PUBLISHING",
                "CANCEL_REQUESTED",
            ]
            .iter()
            .map(|k| *task_counts.get(*k).unwrap_or(&0))
            .sum();

            Ok(OverviewStats {
                manga_total,
                chapter_total,
                manga_by_source,
                completed_tasks: *task_counts.get("COMPLETED").unwrap_or(&0),
                failed_tasks: *task_counts.get("FAILED").unwrap_or(&0),
                cancelled_tasks: *task_counts.get("CANCELLED").unwrap_or(&0),
                task_counts,
                active_tasks: queued_tasks + running_tasks,
                queued_tasks,
                running_tasks,
                completed_today,
                active_batches,
            })
        })
    }
}
