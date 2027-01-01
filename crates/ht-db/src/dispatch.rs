use crate::nodes::{effective_node_capabilities, refresh_node_active_count_tx, row_to_node};
use crate::tasks::{row_to_chapter, row_to_task};
use crate::types::{
    ClaimedTaskBundle, CompleteChapterInput, LeaseRenewalResult, TaskRow, ACTIVE_LEASE_STATUSES,
};
use crate::{db_err, decode_json_value, Db};
use ht_core::security::unix_now;
use ht_core::{JobError, ALL_SOURCES};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use subtle::ConstantTimeEq;
use uuid::Uuid;

pub(crate) fn reclaim_expired_leases_tx(db: &Connection, now: f64) -> Result<usize, JobError> {
    let mut stmt = db
        .prepare(
            "SELECT id, assigned_node_id, cancel_requested FROM tasks \
             WHERE status IN ('DOWNLOADING','UPLOADING','CANCEL_REQUESTED') \
             AND lease_expires_at IS NOT NULL AND lease_expires_at <= ?",
        )
        .map_err(db_err)?;
    let expired = stmt
        .query_map([now], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, i64>(2)? != 0,
            ))
        })
        .map_err(db_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_err)?;
    drop(stmt);

    if !expired.is_empty() {
        let mut affected = BTreeSet::new();
        for (tid, nid, cancel_req) in &expired {
            if let Some(n) = nid {
                affected.insert(n.clone());
            }
            if *cancel_req {
                db.execute(
                    "UPDATE tasks SET status='CANCELLED', error_code='CANCELLED', \
                     error='任务已取消（节点租约超时）', assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                    params![now, tid],
                )
                .map_err(db_err)?;
            } else {
                db.execute(
                    "UPDATE tasks SET \
                     attempts = attempts + 1, \
                     status = CASE WHEN attempts + 1 >= 5 THEN 'FAILED' ELSE 'QUEUED' END, \
                     phase = CASE WHEN attempts + 1 >= 5 THEN phase ELSE 'queued' END, \
                     error_code = CASE WHEN attempts + 1 >= 5 THEN 'LEASE_TIMEOUT' ELSE error_code END, \
                     error = CASE WHEN attempts + 1 >= 5 THEN '节点租约多次超时，任务已失败' ELSE error END, \
                     progress = CASE WHEN attempts + 1 >= 5 THEN '节点租约多次超时，任务失败' ELSE '节点租约超时，已重新排队' END, \
                     assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                    params![now, tid],
                )
                .map_err(db_err)?;
            }
        }
        for nid in affected {
            refresh_node_active_count_tx(db, &nid, now)?;
        }
    }
    let shard_reclaimed = crate::shards::reclaim_expired_shards_tx(db, now)?;
    Ok(expired.len() + shard_reclaimed)
}

fn verify_lease_tx(
    db: &Connection,
    task_id: &str,
    node_id: &str,
    lease_token: &str,
) -> Result<TaskRow, JobError> {
    let now = unix_now();
    let row = db
        .query_row("SELECT * FROM tasks WHERE id=?", [task_id], row_to_task)
        .optional()
        .map_err(db_err)?;
    let row = match row {
        Some(r) => r,
        None => return Err(JobError::lease_conflict("任务租约已失效或已被其他节点接管")),
    };
    let expired = row.lease_expires_at.map(|exp| exp <= now).unwrap_or(true);
    let stored = row.lease_token.as_deref().unwrap_or("");
    let tok_match: bool = !lease_token.is_empty()
        && stored.len() == lease_token.len()
        && stored.as_bytes().ct_eq(lease_token.as_bytes()).into();
    if row.assigned_node_id.as_deref() != Some(node_id)
        || !tok_match
        || !ACTIVE_LEASE_STATUSES.contains(&row.status.as_str())
        || expired
    {
        return Err(JobError::lease_conflict("任务租约已失效或已被其他节点接管"));
    }
    Ok(row)
}

impl Db {
    pub fn reclaim_expired_leases(&self) -> Result<usize, JobError> {
        let now = unix_now();
        self.with_tx(|db| reclaim_expired_leases_tx(db, now))
    }

    pub fn claim_task(
        &self,
        node_id: &str,
        worker_capabilities: Option<&[String]>,
        lease_seconds: f64,
        dispatch_policy: &str,
        stale_seconds: f64,
        affinity_grace_seconds: f64,
    ) -> Result<Option<ClaimedTaskBundle>, JobError> {
        self.claim_task_with_shard_grace(
            node_id,
            worker_capabilities,
            lease_seconds,
            dispatch_policy,
            stale_seconds,
            affinity_grace_seconds,
            0.0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn claim_task_with_shard_grace(
        &self,
        node_id: &str,
        worker_capabilities: Option<&[String]>,
        lease_seconds: f64,
        dispatch_policy: &str,
        stale_seconds: f64,
        affinity_grace_seconds: f64,
        shard_grace_seconds: f64,
    ) -> Result<Option<ClaimedTaskBundle>, JobError> {
        let now = unix_now();
        let lease_ttl = lease_seconds.max(30.0);
        let policy = dispatch_policy.trim().to_ascii_lowercase();
        let policy = if policy.is_empty() {
            "affinity"
        } else {
            policy.as_str()
        };

        let has_work = self.with_conn(|db| {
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
            let ready: Option<i64> = db
                .query_row(
                    "SELECT 1 FROM tasks \
                     WHERE (status='QUEUED' OR (status='RETRY_WAIT' AND phase!='publish' AND next_at <= ?)) \
                     AND is_sharded=0 AND assigned_node_id IS NULL AND cancel_requested=0 LIMIT 1",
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
            reclaim_expired_leases_tx(db, now)?;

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

            let is_full_node = my_caps.len() >= ALL_SOURCES.len();
            let check_affinity = matches!(policy, "affinity" | "strict") && is_full_node;
            let my_priority = node.priority;

            let mut peer_active: BTreeMap<String, i64> = BTreeMap::new();
            let mut pa_stmt = db
                .prepare(
                    "SELECT assigned_node_id, COUNT(*) FROM ( \
                       SELECT assigned_node_id FROM tasks \
                         WHERE assigned_node_id IS NOT NULL AND status IN ('DOWNLOADING','UPLOADING','CANCEL_REQUESTED') \
                       UNION ALL \
                       SELECT assigned_node_id FROM task_shards \
                         WHERE assigned_node_id IS NOT NULL AND status='RUNNING' \
                     ) GROUP BY assigned_node_id",
                )
                .map_err(db_err)?;
            for item in pa_stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .map_err(db_err)?
            {
                let (nid, cnt) = item.map_err(db_err)?;
                peer_active.insert(nid, cnt);
            }
            drop(pa_stmt);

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

            let mut all_specialized_online: BTreeSet<String> = if is_full_node {
                BTreeSet::new()
            } else {
                my_caps.clone()
            };
            let mut online_peers: Vec<(BTreeSet<String>, bool, i64)> = Vec::new();
            for peer in all_nodes {
                if peer.id == node_id {
                    continue;
                }
                if peer.last_heartbeat_at <= 0.0 || (now - peer.last_heartbeat_at) > stale_seconds {
                    continue;
                }
                let p_caps = effective_node_capabilities(&peer, None);
                if p_caps.is_empty() {
                    continue;
                }
                let p_idle =
                    peer_active.get(&peer.id).copied().unwrap_or(0) < peer.concurrency_limit;
                if p_caps.len() < ALL_SOURCES.len() {
                    all_specialized_online.extend(p_caps.iter().cloned());
                }
                online_peers.push((p_caps, p_idle, peer.priority));
            }

            let mut specialized_online = BTreeSet::new();
            let mut specialized_idle = BTreeSet::new();
            let mut higher_priority_idle = BTreeSet::new();
            for (p_caps, p_idle, p_prio) in online_peers {
                if p_idle && p_prio > my_priority {
                    let p_full = p_caps.len() >= ALL_SOURCES.len();
                    for cap in &p_caps {
                        if policy == "strict" && p_full && all_specialized_online.contains(cap) {
                            continue;
                        }
                        higher_priority_idle.insert(cap.clone());
                    }
                }
                if check_affinity && p_caps.len() < ALL_SOURCES.len() {
                    specialized_online.extend(p_caps.iter().cloned());
                    if p_idle && (policy == "strict" || p_prio >= my_priority) {
                        specialized_idle.extend(p_caps.iter().cloned());
                    }
                }
            }

            let cap_list: Vec<String> = my_caps
                .iter()
                .filter(|src| {
                    !(policy == "strict" && is_full_node && specialized_online.contains(*src))
                })
                .cloned()
                .collect();
            if cap_list.is_empty() {
                return Ok(None);
            }
            let ph = vec!["?"; cap_list.len()].join(",");
            let mut sql_params: Vec<rusqlite::types::Value> = vec![now.into()];
            sql_params.extend(cap_list.iter().cloned().map(Into::into));

            let cand_sql = format!(
                "SELECT t.id, m.source, t.created_at, t.status, t.attempts \
                 FROM tasks t JOIN manga m ON m.id = t.manga_id \
                 WHERE (t.status='QUEUED' OR (t.status='RETRY_WAIT' AND t.phase!='publish' AND t.next_at <= ?)) \
                 AND t.is_sharded = 0 \
                 AND t.assigned_node_id IS NULL AND t.cancel_requested = 0 \
                 AND LOWER(m.source) IN ({ph}) \
                 ORDER BY t.created_at ASC, t.rowid ASC LIMIT 100"
            );
            let mut stmt = db.prepare(&cand_sql).map_err(db_err)?;
            let candidates = stmt
                .query_map(params_from_iter(sql_params), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?.to_ascii_lowercase(),
                        r.get::<_, f64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                })
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            drop(stmt);

            if candidates.is_empty() {
                return Ok(None);
            }

            let mut chosen: Option<String> = None;
            let mut fallback: Option<String> = None;
            for (tid, src, created_at, status, attempts) in candidates {
                if !my_caps.contains(&src) {
                    continue;
                }
                if policy == "strict" && is_full_node && specialized_online.contains(&src) {
                    continue;
                }
                let task_age = (now - created_at).max(0.0);
                // When experimental sharding is enabled, hold freshly queued tasks
                // briefly so the shard planner always splits them before any worker
                // can steal them as an unsharded whole-book task.
                if shard_grace_seconds > 0.0
                    && status == "QUEUED"
                    && attempts == 0
                    && task_age < shard_grace_seconds
                {
                    continue;
                }
                if higher_priority_idle.contains(&src) {
                    if task_age < affinity_grace_seconds {
                        continue;
                    }
                    if fallback.is_none() {
                        fallback = Some(tid);
                    }
                    continue;
                }
                if policy == "affinity" && is_full_node && specialized_idle.contains(&src) {
                    if task_age < affinity_grace_seconds {
                        continue;
                    }
                    if fallback.is_none() {
                        fallback = Some(tid);
                    }
                    continue;
                }
                chosen = Some(tid);
                break;
            }

            let target_id = match chosen.or(fallback) {
                Some(id) => id,
                None => return Ok(None),
            };

            let lease_token = Uuid::new_v4().simple().to_string();
            let lease_expires_at = now + lease_ttl;
            let progress = format!("已分配节点 {}，准备下载", node.name);
            db.execute(
                "UPDATE tasks SET status='DOWNLOADING', phase='download', assigned_node_id=?, lease_token=?, \
                 lease_expires_at=?, started_at=COALESCE(started_at, ?), progress=?, updated_at=? \
                 WHERE id=? AND assigned_node_id IS NULL AND status IN ('QUEUED','RETRY_WAIT')",
                params![node_id, lease_token, lease_expires_at, now, progress, now, target_id],
            )
            .map_err(db_err)?;

            let claimed = db
                .query_row(
                    "SELECT t.*, m.source, m.source_id AS jm_id, m.title FROM tasks t \
                     JOIN manga m ON m.id = t.manga_id WHERE t.id=?",
                    [&target_id],
                    row_to_task,
                )
                .optional()
                .map_err(db_err)?;
            let claimed = match claimed {
                Some(r) if r.lease_token.as_deref() == Some(lease_token.as_str()) => r,
                _ => return Ok(None),
            };
            refresh_node_active_count_tx(db, node_id, now)?;
            let mut ch_stmt = db
                .prepare("SELECT * FROM chapters WHERE manga_id=? ORDER BY ordinal ASC, id ASC")
                .map_err(db_err)?;
            let chapters = ch_stmt
                .query_map([claimed.manga_id], row_to_chapter)
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            Ok(Some(ClaimedTaskBundle {
                task: claimed,
                chapters,
            }))
        })
    }

    pub fn verify_task_lease(
        &self,
        task_id: &str,
        node_id: &str,
        lease_token: &str,
    ) -> Result<TaskRow, JobError> {
        self.with_conn(|db| verify_lease_tx(db, task_id, node_id, lease_token))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn renew_task_lease(
        &self,
        task_id: &str,
        node_id: &str,
        lease_token: &str,
        lease_seconds: f64,
        status: Option<&str>,
        phase: Option<&str>,
        progress: Option<&str>,
    ) -> Result<LeaseRenewalResult, JobError> {
        let now = unix_now();
        let lease_ttl = lease_seconds.max(30.0);
        self.with_tx(|db| {
            let row = verify_lease_tx(db, task_id, node_id, lease_token)?;
            let lease_expires_at = now + lease_ttl;
            let mut sets = vec!["lease_expires_at=?", "updated_at=?"];
            let mut vals: Vec<rusqlite::types::Value> = vec![lease_expires_at.into(), now.into()];
            if !row.cancel_requested {
                if let Some(st) = status {
                    if matches!(st, "DOWNLOADING" | "UPLOADING") {
                        sets.push("status=?");
                        vals.push(st.to_string().into());
                    }
                }
                if let Some(ph) = phase {
                    if matches!(ph, "download" | "upload") {
                        sets.push("phase=?");
                        vals.push(ph.to_string().into());
                    }
                }
                if let Some(prog) = progress {
                    sets.push("progress=?");
                    let truncated: String = prog.chars().take(300).collect();
                    vals.push(truncated.into());
                }
            }
            vals.push(task_id.to_string().into());
            let sql = format!("UPDATE tasks SET {} WHERE id=?", sets.join(", "));
            db.execute(&sql, params_from_iter(vals)).map_err(db_err)?;
            db.execute(
                "UPDATE nodes SET last_heartbeat_at=?, updated_at=? WHERE id=?",
                params![now, now, node_id],
            )
            .map_err(db_err)?;
            Ok(LeaseRenewalResult {
                lease_expires_at,
                cancel_requested: row.cancel_requested,
            })
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn save_chapter_checkpoint(
        &self,
        task_id: &str,
        node_id: &str,
        lease_token: &str,
        chapter_id: i64,
        pages_json: Option<&str>,
        image_urls_json: Option<&str>,
        lease_seconds: f64,
    ) -> Result<LeaseRenewalResult, JobError> {
        let now = unix_now();
        let lease_ttl = lease_seconds.max(30.0);
        self.with_tx(|db| {
            let row = verify_lease_tx(db, task_id, node_id, lease_token)?;
            let ch_exists: Option<i64> = db
                .query_row(
                    "SELECT id FROM chapters WHERE id=? AND manga_id=?",
                    params![chapter_id, row.manga_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            if ch_exists.is_none() {
                return Err(JobError::validation("章节不属于当前任务"));
            }
            let mut sets: Vec<&str> = Vec::new();
            let mut vals: Vec<rusqlite::types::Value> = Vec::new();
            if let Some(p) = pages_json {
                sets.push("pages=?");
                vals.push(p.to_string().into());
            }
            if let Some(u) = image_urls_json {
                sets.push("image_urls=?");
                vals.push(u.to_string().into());
            }
            if !sets.is_empty() {
                vals.push(chapter_id.into());
                db.execute(
                    &format!("UPDATE chapters SET {} WHERE id=?", sets.join(", ")),
                    params_from_iter(vals),
                )
                .map_err(db_err)?;
            }
            let lease_expires_at = now + lease_ttl;
            db.execute(
                "UPDATE tasks SET lease_expires_at=?, updated_at=? WHERE id=?",
                params![lease_expires_at, now, task_id],
            )
            .map_err(db_err)?;
            db.execute(
                "UPDATE nodes SET last_heartbeat_at=?, updated_at=? WHERE id=?",
                params![now, now, node_id],
            )
            .map_err(db_err)?;
            Ok(LeaseRenewalResult {
                lease_expires_at,
                cancel_requested: row.cancel_requested,
            })
        })
    }

    pub fn complete_task_download(
        &self,
        task_id: &str,
        node_id: &str,
        lease_token: &str,
        chapters_payload: Option<&[CompleteChapterInput]>,
    ) -> Result<TaskRow, JobError> {
        let now = unix_now();
        self.with_tx(|db| {
            let row = verify_lease_tx(db, task_id, node_id, lease_token)?;
            if row.cancel_requested {
                db.execute(
                    "UPDATE tasks SET status='CANCELLED', error_code='CANCELLED', \
                     error='任务已取消；已发布的文件保留', assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                    params![now, task_id],
                )
                .map_err(db_err)?;
                refresh_node_active_count_tx(db, node_id, now)?;
                return db
                    .query_row("SELECT * FROM tasks WHERE id=?", [task_id], row_to_task)
                    .map_err(db_err);
            }

            if let Some(entries) = chapters_payload {
                for entry in entries {
                    let mut sets: Vec<&str> = Vec::new();
                    let mut vals: Vec<rusqlite::types::Value> = Vec::new();
                    if let Some(ref p) = entry.pages {
                        sets.push("pages=?");
                        vals.push(serde_json::to_string(p).unwrap_or_else(|_| "[]".to_string()).into());
                    }
                    if let Some(ref u) = entry.image_urls {
                        sets.push("image_urls=?");
                        vals.push(serde_json::to_string(u).unwrap_or_else(|_| "[]".to_string()).into());
                    }
                    if !sets.is_empty() {
                        vals.push(entry.chapter_id.into());
                        vals.push(row.manga_id.into());
                        let changed = db
                            .execute(
                                &format!("UPDATE chapters SET {} WHERE id=? AND manga_id=?", sets.join(", ")),
                                params_from_iter(vals),
                            )
                            .map_err(db_err)?;
                        if changed == 0 {
                            return Err(JobError::validation(format!("章节 {} 不属于当前任务", entry.chapter_id)));
                        }
                    }
                }
            }

            let mut stmt = db
                .prepare("SELECT ordinal, telegraph_url, image_urls FROM chapters WHERE manga_id=?")
                .map_err(db_err)?;
            let ch_checks = stmt
                .query_map([row.manga_id], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                })
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            drop(stmt);

            for (ord, tg_url, img_urls) in ch_checks {
                if tg_url.as_deref().map(|s| !s.is_empty()).unwrap_or(false) {
                    continue;
                }
                let urls = decode_json_value(img_urls, json!([]));
                let nonempty = urls.as_array().map(|a| !a.is_empty()).unwrap_or(false);
                if !nonempty {
                    return Err(JobError::validation(format!("第 {ord} 话尚未完成图片上传")));
                }
            }

            db.execute(
                "UPDATE tasks SET status='READY_TO_PUBLISH', phase='publish', assigned_node_id=NULL, \
                 lease_token=NULL, lease_expires_at=NULL, uploaded_at=?, \
                 progress='图片已上传，等待主节点生成 Telegraph 并发布', updated_at=? WHERE id=?",
                params![now, now, task_id],
            )
            .map_err(db_err)?;
            refresh_node_active_count_tx(db, node_id, now)?;
            db.query_row("SELECT * FROM tasks WHERE id=?", [task_id], row_to_task)
                .map_err(db_err)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn fail_task_lease(
        &self,
        task_id: &str,
        node_id: &str,
        lease_token: &str,
        error_code: &str,
        error: &str,
        retryable: bool,
        delay: f64,
        cancelled: bool,
        retry_max_attempts: u32,
        pause_on_disk_low: bool,
    ) -> Result<TaskRow, JobError> {
        let now = unix_now();
        let clean_code: String = {
            let c = if error_code.trim().is_empty() {
                "INTERNAL"
            } else {
                error_code.trim()
            };
            c.chars().take(64).collect()
        };
        let clean_err: String = {
            let e = if error.trim().is_empty() {
                "节点执行失败"
            } else {
                error.trim()
            };
            e.chars().take(500).collect()
        };
        let safe_delay = if delay.is_finite() {
            delay.clamp(0.0, 3600.0)
        } else {
            0.0
        };

        self.with_tx(|db| {
            let row = verify_lease_tx(db, task_id, node_id, lease_token)?;
            let attempts = row.attempts.saturating_add(1);
            let is_cancel = cancelled || row.cancel_requested || clean_code == "CANCELLED";

            if is_cancel {
                db.execute(
                    "UPDATE tasks SET status='CANCELLED', error_code='CANCELLED', error=?, \
                     assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                    params![clean_err, now, task_id],
                )
                .map_err(db_err)?;
            } else if clean_code == "DISK_LOW"
                && (pause_on_disk_low || attempts >= i64::from(retry_max_attempts.max(5)))
            {
                db.execute(
                    "UPDATE tasks SET status='PAUSED_DISK', attempts=?, error_code=?, error=?, \
                     assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                    params![attempts, clean_code, clean_err, now, task_id],
                )
                .map_err(db_err)?;
            } else if clean_code == "DISK_LOW" {
                let wait = (5.0 * (2f64.powi((attempts - 1).clamp(0, 4) as i32))).min(60.0);
                let prog: String = format!("节点磁盘空间不足，等待重新调度: {clean_err}")
                    .chars()
                    .take(300)
                    .collect();
                db.execute(
                    "UPDATE tasks SET status='RETRY_WAIT', phase='queued', attempts=?, next_at=?, \
                     error_code=?, error=?, progress=?, assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                    params![attempts, now + wait, clean_code, clean_err, prog, now, task_id],
                )
                .map_err(db_err)?;
            } else if retryable && attempts < i64::from(retry_max_attempts) {
                let backoff = (2f64.powi(attempts.clamp(0, 10) as i32)).min(300.0);
                let wait = safe_delay.max(backoff);
                let prog: String = format!("重试等待中 (第 {attempts}/{retry_max_attempts} 次): {clean_err}")
                    .chars()
                    .take(300)
                    .collect();
                db.execute(
                    "UPDATE tasks SET status='RETRY_WAIT', phase='queued', attempts=?, next_at=?, \
                     error_code=?, error=?, progress=?, assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                    params![attempts, now + wait, clean_code, clean_err, prog, now, task_id],
                )
                .map_err(db_err)?;
            } else {
                db.execute(
                    "UPDATE tasks SET status='FAILED', attempts=?, error_code=?, error=?, \
                     assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                    params![attempts, clean_code, clean_err, now, task_id],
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
            refresh_node_active_count_tx(db, node_id, now)?;
            db.query_row("SELECT * FROM tasks WHERE id=?", [task_id], row_to_task)
                .map_err(db_err)
        })
    }

    pub fn claim_publish_task(&self) -> Result<Option<TaskRow>, JobError> {
        let now = unix_now();
        let has_work = self.with_conn(|db| {
            let ready: Option<i64> = db
                .query_row(
                    "SELECT 1 FROM tasks WHERE (status='READY_TO_PUBLISH' OR (status='RETRY_WAIT' AND phase='publish' AND next_at <= ?)) \
                     AND cancel_requested=0 LIMIT 1",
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
            let row = db
                .query_row(
                    "SELECT * FROM tasks WHERE (status='READY_TO_PUBLISH' OR (status='RETRY_WAIT' AND phase='publish' AND next_at <= ?)) \
                     AND cancel_requested=0 ORDER BY COALESCE(uploaded_at, updated_at) ASC, rowid ASC LIMIT 1",
                    [now],
                    row_to_task,
                )
                .optional()
                .map_err(db_err)?;
            let row = match row {
                Some(r) => r,
                None => return Ok(None),
            };
            db.execute(
                "UPDATE tasks SET status='PUBLISHING', phase='publish', \
                 progress='正在生成 Telegraph 页面并发布到频道', updated_at=? \
                 WHERE id=? AND status IN ('READY_TO_PUBLISH','RETRY_WAIT')",
                params![now, row.id],
            )
            .map_err(db_err)?;
            db.query_row("SELECT * FROM tasks WHERE id=?", [&row.id], row_to_task)
                .optional()
                .map_err(db_err)
        })
    }
}
