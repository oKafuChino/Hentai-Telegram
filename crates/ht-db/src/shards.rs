use crate::nodes::{effective_node_capabilities, refresh_node_active_count_tx, row_to_node};
use crate::tasks::{row_to_chapter, row_to_task};
use crate::types::{
    ClaimedShardBundle, LeaseRenewalResult, ShardPlanChapter, ShardingConfig, TaskShardRow,
    SHARDING_CONFIG_DB_KEY,
};
use crate::{db_err, Db};
use ht_core::security::unix_now;
use ht_core::{JobError, Page};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};
use std::collections::{BTreeMap, BTreeSet};
use subtle::ConstantTimeEq;
use uuid::Uuid;

fn row_to_shard(r: &Row<'_>) -> rusqlite::Result<TaskShardRow> {
    Ok(TaskShardRow {
        id: r.get("id")?,
        task_id: r.get("task_id")?,
        manga_id: r.get("manga_id")?,
        chapter_id: r.get("chapter_id")?,
        chapter_ordinal: r.get("chapter_ordinal")?,
        shard_index: r.get("shard_index")?,
        start_page: r.get("start_page")?,
        end_page: r.get("end_page")?,
        pages: r.get("pages")?,
        result_urls: r.get("result_urls")?,
        status: r.get("status")?,
        assigned_node_id: r.get("assigned_node_id")?,
        lease_token: r.get("lease_token")?,
        lease_expires_at: r.get("lease_expires_at")?,
        attempts: r.get("attempts")?,
        next_at: r.get("next_at")?,
        error_code: r.get("error_code")?,
        error: r.get("error")?,
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
    })
}

pub const MAX_SHARDS_PER_CHAPTER: usize = 64;
pub const SHARD_CLAIM_GRACE_SECONDS: f64 = 15.0;

/// Compute contiguous inclusive page index chunks `[start, end)` (0-based offsets) for `page_count`.
/// When `shard_pages == 0` (auto), target `online_nodes * 2` shards per chapter for balanced work stealing.
/// Enforces an adaptive cap `clamp(online_nodes * 4, 16, 64)` shards per chapter so huge books
/// (e.g. 194+ pages) with small `shard_pages` do not overwhelm `task_shards` or the scheduler.
pub fn compute_shard_chunk_size(page_count: usize, shard_pages: usize, online_nodes: usize) -> usize {
    if page_count == 0 {
        return 1;
    }
    let max_shards = (online_nodes.max(1) * 4).clamp(16, MAX_SHARDS_PER_CHAPTER);
    let base = if shard_pages > 0 {
        shard_pages.clamp(1, 64)
    } else {
        let target_shards = (online_nodes.max(1) * 2).min(page_count).max(1);
        page_count.div_ceil(target_shards).max(1)
    };
    let min_chunk_for_cap = page_count.div_ceil(max_shards).max(1);
    base.max(min_chunk_for_cap)
}

pub(crate) fn reclaim_expired_shards_tx(db: &Connection, now: f64) -> Result<usize, JobError> {
    let mut stmt = db
        .prepare(
            "SELECT s.id, s.task_id, s.assigned_node_id, s.attempts, \
             (t.cancel_requested != 0 OR t.status IN ('COMPLETED','FAILED','CANCELLED')) \
             FROM task_shards s JOIN tasks t ON t.id = s.task_id \
             WHERE s.status='RUNNING' AND s.lease_expires_at IS NOT NULL AND s.lease_expires_at <= ?",
        )
        .map_err(db_err)?;
    let expired = stmt
        .query_map([now], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)? != 0,
            ))
        })
        .map_err(db_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_err)?;
    drop(stmt);

    if expired.is_empty() {
        return Ok(0);
    }

    let mut affected_nodes = BTreeSet::new();
    let mut failed_tasks = BTreeSet::new();
    for (sid, tid, nid, attempts, cancel_req) in &expired {
        if let Some(n) = nid {
            affected_nodes.insert(n.clone());
        }
        if *cancel_req {
            db.execute(
                "UPDATE task_shards SET status='CANCELLED', assigned_node_id=NULL, \
                 lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                params![now, sid],
            )
            .map_err(db_err)?;
        } else if attempts + 1 >= 5 {
            db.execute(
                "UPDATE task_shards SET status='FAILED', attempts=attempts+1, \
                 error_code='LEASE_TIMEOUT', error='分片节点租约多次超时', \
                 assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                params![now, sid],
            )
            .map_err(db_err)?;
            failed_tasks.insert(tid.clone());
        } else {
            db.execute(
                "UPDATE task_shards SET status='PENDING', attempts=attempts+1, next_at=?, \
                 assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                params![now + 2.0, now, sid],
            )
            .map_err(db_err)?;
        }
    }

    for tid in failed_tasks {
        let mut s_stmt = db
            .prepare(
                "SELECT DISTINCT assigned_node_id FROM task_shards \
                 WHERE task_id=? AND status='RUNNING' AND assigned_node_id IS NOT NULL",
            )
            .map_err(db_err)?;
        for nid in s_stmt
            .query_map([&tid], |r| r.get::<_, String>(0))
            .map_err(db_err)?
        {
            affected_nodes.insert(nid.map_err(db_err)?);
        }
        drop(s_stmt);
        db.execute(
            "UPDATE task_shards SET status='CANCELLED', assigned_node_id=NULL, \
             lease_token=NULL, lease_expires_at=NULL, updated_at=? \
             WHERE task_id=? AND status IN ('PENDING','RUNNING')",
            params![now, tid],
        )
        .map_err(db_err)?;
        db.execute(
            "UPDATE tasks SET status='FAILED', error_code='LEASE_TIMEOUT', \
             error='分片下载多次超时，任务已失败', progress='分片超时，任务失败', updated_at=? \
             WHERE id=? AND status NOT IN ('COMPLETED','FAILED','CANCELLED')",
            params![now, tid],
        )
        .map_err(db_err)?;
    }

    for nid in affected_nodes {
        refresh_node_active_count_tx(db, &nid, now)?;
    }
    Ok(expired.len())
}

fn verify_shard_lease_tx(
    db: &Connection,
    shard_id: &str,
    node_id: &str,
    lease_token: &str,
) -> Result<(TaskShardRow, bool), JobError> {
    let now = unix_now();
    let row = db
        .query_row(
            "SELECT * FROM task_shards WHERE id=?",
            [shard_id],
            row_to_shard,
        )
        .optional()
        .map_err(db_err)?;
    let row = match row {
        Some(r) => r,
        None => return Err(JobError::lease_conflict("分片租约已失效或已被其他节点接管")),
    };
    let expired = row.lease_expires_at.map(|exp| exp <= now).unwrap_or(true);
    let stored = row.lease_token.as_deref().unwrap_or("");
    let tok_match: bool = !lease_token.is_empty()
        && stored.len() == lease_token.len()
        && stored.as_bytes().ct_eq(lease_token.as_bytes()).into();
    if row.assigned_node_id.as_deref() != Some(node_id)
        || !tok_match
        || row.status != "RUNNING"
        || expired
    {
        return Err(JobError::lease_conflict("分片租约已失效或已被其他节点接管"));
    }
    let cancel_req: bool = db
        .query_row(
            "SELECT cancel_requested != 0 OR status IN ('COMPLETED','FAILED','CANCELLED') \
             FROM tasks WHERE id=?",
            [&row.task_id],
            |r| r.get::<_, bool>(0),
        )
        .optional()
        .map_err(db_err)?
        .unwrap_or(true);
    Ok((row, cancel_req))
}

fn update_task_shard_progress_tx(db: &Connection, task_id: &str, now: f64) -> Result<(i64, i64), JobError> {
    let (done_cnt, total_cnt): (i64, i64) = db
        .query_row(
            "SELECT COALESCE(SUM(CASE WHEN status='COMPLETED' THEN 1 ELSE 0 END), 0), COUNT(*) \
             FROM task_shards WHERE task_id=?",
            [task_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(db_err)?;
    if total_cnt > 0 && done_cnt < total_cnt {
        let prog = format!("并行下载中：已完成 {done_cnt}/{total_cnt} 个子任务");
        db.execute(
            "UPDATE tasks SET status='DOWNLOADING', phase='download', progress=?, updated_at=? \
             WHERE id=? AND cancel_requested=0 AND status NOT IN ('COMPLETED','FAILED','CANCELLED','READY_TO_PUBLISH','PUBLISHING')",
            params![prog, now, task_id],
        )
        .map_err(db_err)?;
    }
    Ok((done_cnt, total_cnt))
}

impl Db {
    pub fn get_sharding_config(&self, default_enabled: bool, default_pages: usize) -> ShardingConfig {
        let raw = self.get_setting(SHARDING_CONFIG_DB_KEY).unwrap_or_default();
        if !raw.trim().is_empty() {
            if let Ok(mut cfg) = serde_json::from_str::<ShardingConfig>(&raw) {
                cfg.shard_pages = cfg.shard_pages.min(64);
                return cfg;
            }
        }
        ShardingConfig {
            enabled: default_enabled,
            shard_pages: default_pages.min(64),
        }
    }

    pub fn set_sharding_config(&self, enabled: bool, shard_pages: usize) -> Result<ShardingConfig, JobError> {
        let cfg = ShardingConfig {
            enabled,
            shard_pages: shard_pages.min(64),
        };
        let raw = serde_json::to_string(&cfg).map_err(|e| JobError::job("INTERNAL", e.to_string(), false))?;
        self.set_setting(SHARDING_CONFIG_DB_KEY, &raw)?;
        Ok(cfg)
    }

    pub fn count_online_capable_nodes(&self, source: &str, stale_seconds: f64) -> Result<usize, JobError> {
        let now = unix_now();
        let src_lower = source.trim().to_ascii_lowercase();
        self.with_conn(|db| {
            let mut stmt = db
                .prepare(
                    "SELECT * FROM nodes WHERE enabled=1 AND drain_requested=0 \
                     AND concurrency_limit > 0 AND status NOT IN ('DISABLED','OFFLINE')",
                )
                .map_err(db_err)?;
            let nodes = stmt
                .query_map([], row_to_node)
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            let count = nodes
                .into_iter()
                .filter(|n| {
                    n.last_heartbeat_at > 0.0
                        && (now - n.last_heartbeat_at) <= stale_seconds
                        && effective_node_capabilities(n, None).contains(&src_lower)
                })
                .count();
            Ok(count)
        })
    }

    /// Return all active (non-terminal) task IDs and running shard IDs (uncapped)
    /// so staging cleanup never deletes in-flight downloads.
    pub fn active_staging_ids(&self) -> Result<Vec<String>, JobError> {
        self.with_conn(|db| {
            let mut ids = Vec::new();
            let mut t_stmt = db
                .prepare("SELECT id FROM tasks WHERE status NOT IN ('COMPLETED','FAILED','CANCELLED')")
                .map_err(db_err)?;
            for row in t_stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(db_err)?
            {
                ids.push(row.map_err(db_err)?);
            }
            drop(t_stmt);
            let mut s_stmt = db
                .prepare("SELECT id FROM task_shards WHERE status='RUNNING'")
                .map_err(db_err)?;
            for row in s_stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(db_err)?
            {
                ids.push(row.map_err(db_err)?);
            }
            Ok(ids)
        })
    }

    pub fn get_shard_status(&self, shard_id: &str) -> Result<Option<String>, JobError> {
        self.with_conn(|db| {
            db.query_row(
                "SELECT status FROM task_shards WHERE id=?",
                [shard_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)
        })
    }

    /// Find the oldest `QUEUED` unsharded task eligible for shard planning, skipping `exclude_ids`.
    pub fn next_task_to_shard(
        &self,
        exclude_ids: &[String],
    ) -> Result<Option<crate::types::TaskRow>, JobError> {
        self.with_conn(|db| {
            let sql_excludes = if exclude_ids.len() <= 500 {
                exclude_ids
            } else {
                &exclude_ids[..500]
            };
            let not_in = if sql_excludes.is_empty() {
                String::new()
            } else {
                let ph = vec!["?"; sql_excludes.len()].join(",");
                format!("AND t.id NOT IN ({ph}) ")
            };
            let sql = format!(
                "SELECT t.*, m.source, m.source_id AS jm_id, m.title \
                 FROM tasks t JOIN manga m ON m.id = t.manga_id \
                 WHERE t.status='QUEUED' AND t.is_sharded=0 AND t.assigned_node_id IS NULL \
                 AND t.cancel_requested=0 {not_in}\
                 ORDER BY t.created_at ASC, t.rowid ASC LIMIT 50"
            );
            let mut stmt = db.prepare(&sql).map_err(db_err)?;
            let params_vec: Vec<rusqlite::types::Value> =
                sql_excludes.iter().cloned().map(Into::into).collect();
            let rows = stmt
                .query_map(params_from_iter(params_vec), row_to_task)
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            Ok(rows
                .into_iter()
                .find(|t| !exclude_ids.iter().any(|ex| ex == &t.id)))
        })
    }

    /// Atomically convert a `QUEUED` unsharded task into page-level `task_shards`.
    /// Returns the total number of created shards (0 if the task was already claimed/cancelled).
    pub fn create_task_shards(
        &self,
        task_id: &str,
        chapters: &[ShardPlanChapter],
        shard_pages: usize,
        online_nodes: usize,
    ) -> Result<usize, JobError> {
        let now = unix_now();
        self.with_tx(|db| {
            let task = db
                .query_row("SELECT * FROM tasks WHERE id=?", [task_id], row_to_task)
                .optional()
                .map_err(db_err)?;
            let Some(task) = task else {
                return Ok(0);
            };
            if task.is_sharded
                || task.status != "QUEUED"
                || task.assigned_node_id.is_some()
                || task.cancel_requested
            {
                return Ok(0);
            }
            if chapters.is_empty() {
                return Err(JobError::job("PAGE_LIMIT", "章节清单为空", false));
            }

            let mut total_shards = 0usize;
            let mut total_pages = 0usize;
            for ch in chapters {
                if ch.pages.is_empty() {
                    return Err(JobError::job("PAGE_LIMIT", "章节为空", false));
                }
                let pages_json =
                    serde_json::to_string(&ch.pages).unwrap_or_else(|_| "[]".to_string());
                let updated = db
                    .execute(
                        "UPDATE chapters SET pages=? WHERE id=? AND manga_id=?",
                        params![pages_json, ch.chapter_id, task.manga_id],
                    )
                    .map_err(db_err)?;
                if updated != 1 {
                    return Err(JobError::validation(format!(
                        "章节 {} 不属于当前任务",
                        ch.chapter_id
                    )));
                }

                total_pages += ch.pages.len();
                let chunk_size =
                    compute_shard_chunk_size(ch.pages.len(), shard_pages, online_nodes);
                for (shard_idx, slice) in ch.pages.chunks(chunk_size).enumerate() {
                    let start_page = slice.first().map(|p| p.number as i64).unwrap_or(1);
                    let end_page = slice.last().map(|p| p.number as i64).unwrap_or(start_page);
                    let shard_id = format!("sh-{}", &Uuid::new_v4().simple().to_string()[..16]);
                    let slice_json =
                        serde_json::to_string(slice).unwrap_or_else(|_| "[]".to_string());
                    db.execute(
                        "INSERT INTO task_shards(id, task_id, manga_id, chapter_id, chapter_ordinal, \
                         shard_index, start_page, end_page, pages, status, created_at, updated_at) \
                         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'PENDING', ?, ?)",
                        params![
                            shard_id,
                            task.id,
                            task.manga_id,
                            ch.chapter_id,
                            ch.chapter_ordinal,
                            shard_idx as i64,
                            start_page,
                            end_page,
                            slice_json,
                            now,
                            now
                        ],
                    )
                    .map_err(db_err)?;
                    total_shards += 1;
                }
            }

            let progress = format!(
                "已切分为 {total_shards} 个子任务（共 {total_pages} 页），等待各节点并行下载"
            );
            db.execute(
                "UPDATE tasks SET is_sharded=1, status='DOWNLOADING', phase='download', \
                 started_at=COALESCE(started_at, ?), progress=?, updated_at=? \
                 WHERE id=? AND status='QUEUED' AND assigned_node_id IS NULL",
                params![now, progress, now, task.id],
            )
            .map_err(db_err)?;
            Ok(total_shards)
        })
    }

    pub fn claim_shard(
        &self,
        node_id: &str,
        worker_capabilities: Option<&[String]>,
        lease_seconds: f64,
        stale_seconds: f64,
        affinity_grace_seconds: f64,
    ) -> Result<Option<ClaimedShardBundle>, JobError> {
        let now = unix_now();
        let lease_ttl = lease_seconds.max(30.0);
        let has_work = self.with_conn(|db| {
            let expired_shard: Option<i64> = db
                .query_row(
                    "SELECT 1 FROM task_shards WHERE status='RUNNING' \
                     AND lease_expires_at IS NOT NULL AND lease_expires_at <= ? LIMIT 1",
                    [now],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            if expired_shard.is_some() {
                return Ok(true);
            }
            let expired_task: Option<i64> = db
                .query_row(
                    "SELECT 1 FROM tasks WHERE status IN ('DOWNLOADING','UPLOADING','CANCEL_REQUESTED') \
                     AND lease_expires_at IS NOT NULL AND lease_expires_at <= ? LIMIT 1",
                    [now],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            if expired_task.is_some() {
                return Ok(true);
            }
            let ready: Option<i64> = db
                .query_row(
                    "SELECT 1 FROM task_shards s JOIN tasks t ON t.id = s.task_id \
                     WHERE s.status='PENDING' AND s.next_at <= ? AND t.cancel_requested=0 \
                     AND t.status NOT IN ('COMPLETED','FAILED','CANCELLED') LIMIT 1",
                    [now],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            Ok(ready.is_some())
        })?;
        if !has_work {
            return Ok(None);
        }

        self.with_tx(|db| {
            crate::dispatch::reclaim_expired_leases_tx(db, now)?;

            let node = match db
                .query_row("SELECT * FROM nodes WHERE id=?", [node_id], row_to_node)
                .optional()
                .map_err(db_err)?
            {
                Some(n) if n.enabled && !n.drain_requested && n.concurrency_limit > 0 => n,
                _ => return Ok(None),
            };

            let active_cnt = refresh_node_active_count_tx(db, node_id, now)?;
            if active_cnt >= node.concurrency_limit {
                return Ok(None);
            }

            let my_caps = effective_node_capabilities(&node, worker_capabilities);
            if my_caps.is_empty() {
                return Ok(None);
            }

            // Respect higher-priority idle peers (same anti-starvation grace window as claim_task).
            let mut peer_active: BTreeMap<String, i64> = BTreeMap::new();
            for sql in [
                "SELECT assigned_node_id, COUNT(*) FROM tasks WHERE assigned_node_id IS NOT NULL \
                 AND status IN ('DOWNLOADING','UPLOADING','CANCEL_REQUESTED') GROUP BY assigned_node_id",
                "SELECT assigned_node_id, COUNT(*) FROM task_shards WHERE assigned_node_id IS NOT NULL \
                 AND status='RUNNING' GROUP BY assigned_node_id",
            ] {
                let mut pa_stmt = db.prepare(sql).map_err(db_err)?;
                for item in pa_stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                    .map_err(db_err)?
                {
                    let (nid, cnt) = item.map_err(db_err)?;
                    *peer_active.entry(nid).or_insert(0) += cnt;
                }
            }

            let mut all_stmt = db
                .prepare(
                    "SELECT * FROM nodes WHERE enabled=1 AND drain_requested=0 \
                     AND concurrency_limit > 0 AND status NOT IN ('DISABLED','OFFLINE')",
                )
                .map_err(db_err)?;
            let all_nodes = all_stmt
                .query_map([], row_to_node)
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            drop(all_stmt);

            let mut higher_priority_idle = BTreeSet::new();
            for peer in all_nodes {
                if peer.id == node_id {
                    continue;
                }
                if peer.last_heartbeat_at <= 0.0 || (now - peer.last_heartbeat_at) > stale_seconds {
                    continue;
                }
                let p_idle =
                    peer_active.get(&peer.id).copied().unwrap_or(0) < peer.concurrency_limit;
                if p_idle && peer.priority > node.priority {
                    higher_priority_idle.extend(effective_node_capabilities(&peer, None));
                }
            }

            let cap_list: Vec<String> = my_caps.iter().cloned().collect();
            let ph = vec!["?"; cap_list.len()].join(",");
            let mut sql_params: Vec<rusqlite::types::Value> = vec![now.into()];
            sql_params.extend(cap_list.iter().cloned().map(Into::into));

            let sql = format!(
                "SELECT s.id, m.source, s.created_at \
                 FROM task_shards s \
                 JOIN tasks t ON t.id = s.task_id \
                 JOIN manga m ON m.id = s.manga_id \
                 WHERE s.status='PENDING' AND s.next_at <= ? AND t.cancel_requested=0 \
                 AND t.status NOT IN ('COMPLETED','FAILED','CANCELLED') \
                 AND LOWER(m.source) IN ({ph}) \
                 ORDER BY t.created_at ASC, s.chapter_ordinal ASC, s.shard_index ASC LIMIT 100"
            );
            let mut stmt = db.prepare(&sql).map_err(db_err)?;
            let cands = stmt
                .query_map(params_from_iter(sql_params), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?.to_ascii_lowercase(),
                        r.get::<_, f64>(2)?,
                    ))
                })
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            drop(stmt);

            if cands.is_empty() {
                return Ok(None);
            }

            let mut chosen: Option<String> = None;
            let mut fallback: Option<String> = None;
            for (sid, src, created_at) in cands {
                let age = (now - created_at).max(0.0);
                if higher_priority_idle.contains(&src) {
                    if age < affinity_grace_seconds {
                        continue;
                    }
                    if fallback.is_none() {
                        fallback = Some(sid);
                    }
                    continue;
                }
                chosen = Some(sid);
                break;
            }
            let Some(target_sid) = chosen.or(fallback) else {
                return Ok(None);
            };

            let lease_token = Uuid::new_v4().simple().to_string();
            let lease_expires_at = now + lease_ttl;
            let changed = db
                .execute(
                    "UPDATE task_shards SET status='RUNNING', assigned_node_id=?, lease_token=?, \
                     lease_expires_at=?, updated_at=? WHERE id=? AND status='PENDING'",
                    params![node_id, lease_token, lease_expires_at, now, target_sid],
                )
                .map_err(db_err)?;
            if changed == 0 {
                return Ok(None);
            }

            let shard = db
                .query_row(
                    "SELECT * FROM task_shards WHERE id=?",
                    [&target_sid],
                    row_to_shard,
                )
                .map_err(db_err)?;
            let total_shards: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM task_shards WHERE task_id=?",
                    [&shard.task_id],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            let task = db
                .query_row(
                    "SELECT t.*, m.source, m.source_id AS jm_id, m.title FROM tasks t \
                     JOIN manga m ON m.id = t.manga_id WHERE t.id=?",
                    [&shard.task_id],
                    row_to_task,
                )
                .map_err(db_err)?;
            let chapter = db
                .query_row(
                    "SELECT * FROM chapters WHERE id=?",
                    [shard.chapter_id],
                    row_to_chapter,
                )
                .map_err(db_err)?;
            refresh_node_active_count_tx(db, node_id, now)?;
            Ok(Some(ClaimedShardBundle {
                shard,
                total_shards,
                task,
                chapter,
            }))
        })
    }

    pub fn verify_shard_lease(
        &self,
        shard_id: &str,
        node_id: &str,
        lease_token: &str,
    ) -> Result<(TaskShardRow, crate::types::TaskRow), JobError> {
        self.with_conn(|db| {
            let (shard, cancel_req) = verify_shard_lease_tx(db, shard_id, node_id, lease_token)?;
            if cancel_req {
                return Err(JobError::lease_conflict("任务已取消"));
            }
            let task = db
                .query_row(
                    "SELECT * FROM tasks WHERE id=?",
                    [&shard.task_id],
                    row_to_task,
                )
                .map_err(db_err)?;
            Ok((shard, task))
        })
    }

    pub fn renew_shard_lease(
        &self,
        shard_id: &str,
        node_id: &str,
        lease_token: &str,
        lease_seconds: f64,
    ) -> Result<LeaseRenewalResult, JobError> {
        let now = unix_now();
        let lease_ttl = lease_seconds.max(30.0);
        self.with_tx(|db| {
            let (_shard, cancel_req) = verify_shard_lease_tx(db, shard_id, node_id, lease_token)?;
            let lease_expires_at = now + lease_ttl;
            db.execute(
                "UPDATE task_shards SET lease_expires_at=?, updated_at=? WHERE id=?",
                params![lease_expires_at, now, shard_id],
            )
            .map_err(db_err)?;
            db.execute(
                "UPDATE nodes SET last_heartbeat_at=?, updated_at=? WHERE id=?",
                params![now, now, node_id],
            )
            .map_err(db_err)?;
            Ok(LeaseRenewalResult {
                lease_expires_at,
                cancel_requested: cancel_req,
            })
        })
    }

    /// Complete one shard, record per-page image URLs, and if ALL shards of the parent task
    /// are now completed, atomically merge all chapter URLs in strict page order and flip
    /// the parent task to `READY_TO_PUBLISH` so `MasterPublisher` generates Telegraph pages.
    pub fn complete_shard(
        &self,
        shard_id: &str,
        node_id: &str,
        lease_token: &str,
        page_urls: &BTreeMap<u32, Vec<String>>,
    ) -> Result<(TaskShardRow, bool), JobError> {
        let now = unix_now();
        self.with_tx(|db| {
            let (shard, cancel_req) = verify_shard_lease_tx(db, shard_id, node_id, lease_token)?;
            if cancel_req {
                db.execute(
                    "UPDATE task_shards SET status='CANCELLED', assigned_node_id=NULL, \
                     lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                    params![now, shard_id],
                )
                .map_err(db_err)?;
                refresh_node_active_count_tx(db, node_id, now)?;
                let updated = db
                    .query_row("SELECT * FROM task_shards WHERE id=?", [shard_id], row_to_shard)
                    .map_err(db_err)?;
                return Ok((updated, false));
            }

            let expected_pages: Vec<Page> =
                serde_json::from_str(&shard.pages).unwrap_or_default();
            if expected_pages.is_empty() {
                return Err(JobError::validation("分片缺少页清单"));
            }
            let expected_set: BTreeSet<u32> = expected_pages.iter().map(|p| p.number).collect();
            if page_urls.len() != expected_set.len() {
                return Err(JobError::validation("分片提交的页码数量与分配范围不匹配"));
            }
            for (pg, urls) in page_urls {
                if !expected_set.contains(pg) {
                    return Err(JobError::validation(format!("分片包含越界页码: {pg}")));
                }
                if urls.is_empty() {
                    return Err(JobError::validation(format!("分片缺少第 {pg} 页上传链接")));
                }
            }
            let result_json =
                serde_json::to_string(page_urls).unwrap_or_else(|_| "{}".to_string());
            db.execute(
                "UPDATE task_shards SET status='COMPLETED', result_urls=?, assigned_node_id=NULL, \
                 lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                params![result_json, now, shard_id],
            )
            .map_err(db_err)?;
            refresh_node_active_count_tx(db, node_id, now)?;

            let (done_cnt, total_cnt) = update_task_shard_progress_tx(db, &shard.task_id, now)?;
            let mut all_ready = false;
            if total_cnt > 0 && done_cnt == total_cnt {
                // Gather all shards for this task ordered by chapter_ordinal, shard_index.
                let mut stmt = db
                    .prepare(
                        "SELECT chapter_id, result_urls FROM task_shards \
                         WHERE task_id=? AND status='COMPLETED' \
                         ORDER BY chapter_ordinal ASC, shard_index ASC",
                    )
                    .map_err(db_err)?;
                let rows = stmt
                    .query_map([&shard.task_id], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
                    })
                    .map_err(db_err)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(db_err)?;
                drop(stmt);

                let mut merged_by_chapter: BTreeMap<i64, BTreeMap<u32, Vec<String>>> =
                    BTreeMap::new();
                for (cid, raw_opt) in rows {
                    let raw = raw_opt.ok_or_else(|| {
                        JobError::job("INTERNAL", format!("分片结果缺失 (chapter_id={cid})"), false)
                    })?;
                    let map: BTreeMap<u32, Vec<String>> =
                        serde_json::from_str(&raw).map_err(|e| {
                            JobError::job(
                                "INTERNAL",
                                format!("分片结果解析失败 (chapter_id={cid}): {e}"),
                                false,
                            )
                        })?;
                    let entry = merged_by_chapter.entry(cid).or_default();
                    for (pg, urls) in map {
                        entry.insert(pg, urls);
                    }
                }

                for (cid, pages_map) in merged_by_chapter {
                    let mut flat_urls: Vec<String> = Vec::new();
                    for (_pg, urls) in pages_map {
                        flat_urls.extend(urls);
                    }
                    let urls_json =
                        serde_json::to_string(&flat_urls).unwrap_or_else(|_| "[]".to_string());
                    db.execute(
                        "UPDATE chapters SET image_urls=?, status='UPLOADED' WHERE id=? AND manga_id=?",
                        params![urls_json, cid, shard.manga_id],
                    )
                    .map_err(db_err)?;
                }

                let changed = db
                    .execute(
                        "UPDATE tasks SET status='READY_TO_PUBLISH', phase='publish', \
                         assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, \
                         uploaded_at=?, progress='全部分片图片已下载压缩到位，等待主节点生成 Telegraph 并发布', \
                         updated_at=? WHERE id=? AND cancel_requested=0 \
                         AND status NOT IN ('COMPLETED','FAILED','CANCELLED','READY_TO_PUBLISH','PUBLISHING')",
                        params![now, now, shard.task_id],
                    )
                    .map_err(db_err)?;
                all_ready = changed > 0;
            }

            let updated = db
                .query_row("SELECT * FROM task_shards WHERE id=?", [shard_id], row_to_shard)
                .map_err(db_err)?;
            Ok((updated, all_ready))
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn fail_shard_lease(
        &self,
        shard_id: &str,
        node_id: &str,
        lease_token: &str,
        error_code: &str,
        error: &str,
        retryable: bool,
        delay: f64,
        cancelled: bool,
        retry_max_attempts: u32,
    ) -> Result<TaskShardRow, JobError> {
        let now = unix_now();
        let clean_code: String = if error_code.trim().is_empty() {
            "INTERNAL"
        } else {
            error_code.trim()
        }
        .chars()
        .take(64)
        .collect();
        let clean_err: String = if error.trim().is_empty() {
            "分片执行失败"
        } else {
            error.trim()
        }
        .chars()
        .take(500)
        .collect();
        let safe_delay = if delay.is_finite() {
            delay.clamp(0.0, 300.0)
        } else {
            0.0
        };

        self.with_tx(|db| {
            let (shard, cancel_req) = verify_shard_lease_tx(db, shard_id, node_id, lease_token)?;
            let attempts = shard.attempts.saturating_add(1);
            let is_cancel = cancelled || cancel_req || clean_code == "CANCELLED";

            let mut affected_nodes = BTreeSet::new();
            affected_nodes.insert(node_id.to_string());
            if is_cancel {
                db.execute(
                    "UPDATE task_shards SET status='CANCELLED', error_code='CANCELLED', error=?, \
                     assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                    params![clean_err, now, shard_id],
                )
                .map_err(db_err)?;
            } else if (retryable || clean_code == "DISK_LOW")
                && attempts < i64::from(retry_max_attempts)
            {
                let backoff = (2f64.powi(attempts.clamp(0, 8) as i32)).min(120.0);
                let wait = safe_delay.max(backoff);
                db.execute(
                    "UPDATE task_shards SET status='PENDING', attempts=?, next_at=?, \
                     error_code=?, error=?, assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                    params![attempts, now + wait, clean_code, clean_err, now, shard_id],
                )
                .map_err(db_err)?;
            } else {
                db.execute(
                    "UPDATE task_shards SET status='FAILED', attempts=?, error_code=?, error=?, \
                     assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                    params![attempts, clean_code, clean_err, now, shard_id],
                )
                .map_err(db_err)?;
                // Cancel remaining pending AND running sibling shards and fail parent task.
                let mut sib_stmt = db
                    .prepare(
                        "SELECT DISTINCT assigned_node_id FROM task_shards \
                         WHERE task_id=? AND status='RUNNING' AND assigned_node_id IS NOT NULL",
                    )
                    .map_err(db_err)?;
                for nid in sib_stmt
                    .query_map([&shard.task_id], |r| r.get::<_, String>(0))
                    .map_err(db_err)?
                {
                    affected_nodes.insert(nid.map_err(db_err)?);
                }
                drop(sib_stmt);
                db.execute(
                    "UPDATE task_shards SET status='CANCELLED', assigned_node_id=NULL, \
                     lease_token=NULL, lease_expires_at=NULL, updated_at=? \
                     WHERE task_id=? AND status IN ('PENDING','RUNNING')",
                    params![now, shard.task_id],
                )
                .map_err(db_err)?;
                db.execute(
                    "UPDATE tasks SET status='FAILED', error_code=?, error=?, \
                     progress=?, updated_at=? \
                     WHERE id=? AND status NOT IN ('COMPLETED','FAILED','CANCELLED')",
                    params![
                        clean_code,
                        clean_err,
                        format!("分片失败 (P{}-{}): {clean_err}", shard.start_page, shard.end_page),
                        now,
                        shard.task_id
                    ],
                )
                .map_err(db_err)?;
            }

            if !is_cancel {
                let node_err: String = format!("[{clean_code}] {clean_err}")
                    .chars()
                    .take(500)
                    .collect();
                db.execute(
                    "UPDATE nodes SET last_error=?, updated_at=? WHERE id=?",
                    params![node_err, now, node_id],
                )
                .map_err(db_err)?;
            }
            for nid in affected_nodes {
                refresh_node_active_count_tx(db, &nid, now)?;
            }
            db.query_row("SELECT * FROM task_shards WHERE id=?", [shard_id], row_to_shard)
                .map_err(db_err)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ht_core::{Chapter, Manga};

    #[test]
    fn shard_chunk_sizing_and_full_merge_order() {
        assert_eq!(compute_shard_chunk_size(9, 0, 2), 3);
        assert_eq!(compute_shard_chunk_size(10, 4, 3), 4);
        assert_eq!(compute_shard_chunk_size(5, 10, 2), 10);
        // Adaptive cap prevents huge books from creating ~100 tiny shards while
        // preserving exact shard_pages for small/medium books.
        assert_eq!(compute_shard_chunk_size(52, 2, 13), 2);
        assert_eq!(compute_shard_chunk_size(194, 2, 13), 4);
        assert_eq!(compute_shard_chunk_size(194, 2, 3), 13);

        let db = Db::open_in_memory().unwrap();
        let caps = vec!["jmcomic".to_string()];
        db.upsert_node(
            "local",
            "Master",
            "master",
            "ONLINE",
            &caps,
            1,
            0,
            None,
            &serde_json::json!({}),
            None,
        )
        .unwrap();
        let (n1, _) = db.create_worker_node("W1", &caps, None, 0).unwrap();
        let (n2, _) = db.create_worker_node("W2", &caps, None, 0).unwrap();
        db.record_node_heartbeat(&n1.id, "ONLINE", Some(&caps), None, None, None)
            .unwrap();
        db.record_node_heartbeat(&n2.id, "ONLINE", Some(&caps), None, None, None)
            .unwrap();

        let manga = Manga {
            source: "jmcomic".to_string(),
            source_id: "999".to_string(),
            title: "Shard Test".to_string(),
            authors: vec![],
            chapters: vec![Chapter {
                source_id: "999".to_string(),
                ordinal: 1,
                title: "第1话".to_string(),
                pages: vec![],
                telegraph_url: None,
            }],
            cover_url: None,
            tags: vec![],
            index_url: None,
        };
        let task = db.submit_task(&manga, 1, 1, None, false).unwrap();
        let ch = db.chapters(task.manga_id).unwrap().pop().unwrap();
        let pages: Vec<Page> = (1..=6)
            .map(|n| Page {
                number: n,
                url: format!("jm:999:{}", n - 1),
                expected_name: None,
            })
            .collect();
        let created = db
            .create_task_shards(
                &task.id,
                &[ShardPlanChapter {
                    chapter_id: ch.id,
                    chapter_ordinal: 1,
                    pages,
                }],
                2,
                3,
            )
            .unwrap();
        assert_eq!(created, 3);

        // All 3 nodes claim different shards of the SAME book simultaneously!
        let b1 = db
            .claim_shard("local", Some(&caps), 120.0, 90.0, 10.0)
            .unwrap()
            .unwrap();
        let b2 = db
            .claim_shard(&n1.id, Some(&caps), 120.0, 90.0, 10.0)
            .unwrap()
            .unwrap();
        let b3 = db
            .claim_shard(&n2.id, Some(&caps), 120.0, 90.0, 10.0)
            .unwrap()
            .unwrap();
        assert_eq!(b1.shard.start_page, 1);
        assert_eq!(b2.shard.start_page, 3);
        assert_eq!(b3.shard.start_page, 5);
        // Each node is capped at 1 active shard
        assert!(db
            .claim_shard("local", Some(&caps), 120.0, 90.0, 10.0)
            .unwrap()
            .is_none());

        // Complete out of order (shard 3, shard 1, shard 2)
        let (_, ready3) = db
            .complete_shard(
                &b3.shard.id,
                &n2.id,
                b3.shard.lease_token.as_deref().unwrap(),
                &BTreeMap::from([
                    (5, vec!["https://img/5.webp".to_string()]),
                    (6, vec!["https://img/6a.webp".to_string(), "https://img/6b.webp".to_string()]),
                ]),
            )
            .unwrap();
        assert!(!ready3);

        let (_, ready1) = db
            .complete_shard(
                &b1.shard.id,
                "local",
                b1.shard.lease_token.as_deref().unwrap(),
                &BTreeMap::from([
                    (1, vec!["https://img/1.jpg".to_string()]),
                    (2, vec!["https://img/2.webp".to_string()]),
                ]),
            )
            .unwrap();
        assert!(!ready1);

        let (_, ready2) = db
            .complete_shard(
                &b2.shard.id,
                &n1.id,
                b2.shard.lease_token.as_deref().unwrap(),
                &BTreeMap::from([
                    (3, vec!["https://img/3.webp".to_string()]),
                    (4, vec!["https://img/4.webp".to_string()]),
                ]),
            )
            .unwrap();
        assert!(ready2);

        // Parent task is now READY_TO_PUBLISH with URLs strictly ordered 1, 2, 3, 4, 5, 6a, 6b!
        let final_task = db.get_task(&task.id).unwrap().unwrap();
        assert_eq!(final_task.status, "READY_TO_PUBLISH");
        let final_ch = db.chapters(task.manga_id).unwrap().pop().unwrap();
        let merged: Vec<String> = serde_json::from_str(final_ch.image_urls.as_deref().unwrap()).unwrap();
        assert_eq!(
            merged,
            vec![
                "https://img/1.jpg",
                "https://img/2.webp",
                "https://img/3.webp",
                "https://img/4.webp",
                "https://img/5.webp",
                "https://img/6a.webp",
                "https://img/6b.webp",
            ]
        );
    }

    #[test]
    fn claim_task_respects_shard_grace_window() {
        let db = Db::open_in_memory().unwrap();
        let caps = vec!["nhentai".to_string()];
        let (w, _) = db.create_worker_node("SG", &caps, None, 0).unwrap();
        db.record_node_heartbeat(&w.id, "ONLINE", Some(&caps), None, None, None)
            .unwrap();

        let manga = Manga {
            source: "nhentai".to_string(),
            source_id: "677317".to_string(),
            title: "Race Test".to_string(),
            authors: vec![],
            chapters: vec![Chapter {
                source_id: "677317".to_string(),
                ordinal: 1,
                title: "ch1".to_string(),
                pages: vec![],
                telegraph_url: None,
            }],
            cover_url: None,
            tags: vec![],
            index_url: None,
        };
        let task = db.submit_task(&manga, 1, 1, None, false).unwrap();

        // While sharding is enabled, a freshly queued task is held back for the planner.
        let skipped = db
            .claim_task_with_shard_grace(&w.id, Some(&caps), 120.0, "affinity", 90.0, 10.0, 15.0)
            .unwrap();
        assert!(skipped.is_none());

        // Without grace (sharding disabled or fallback), it can be claimed immediately.
        let claimed = db
            .claim_task_with_shard_grace(&w.id, Some(&caps), 120.0, "affinity", 90.0, 10.0, 0.0)
            .unwrap();
        assert!(claimed.is_some());
        assert_eq!(claimed.unwrap().task.id, task.id);
    }
}
