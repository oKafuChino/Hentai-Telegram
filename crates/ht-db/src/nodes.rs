use crate::dispatch::reclaim_expired_leases_tx;
use crate::types::{NodeActiveTask, NodeConfigPatch, NodeRow, WORKER_COMPRESS_DB_KEY};
use crate::{db_err, decode_json_value, sha256_hex, Db};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ht_core::security::unix_now;
use ht_core::{JobError, ALL_SOURCES};
use rand::RngCore;
use regex::Regex;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;
use subtle::ConstantTimeEq;
use uuid::Uuid;

fn node_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_-]{2,48}$").unwrap())
}

pub(crate) fn row_to_node(r: &Row<'_>) -> rusqlite::Result<NodeRow> {
    Ok(NodeRow {
        id: r.get("id")?,
        name: r.get("name")?,
        role: r.get("role")?,
        endpoint_url: r.get("endpoint_url")?,
        token_hash: r.get("token_hash")?,
        token_prefix: r.get("token_prefix")?,
        status: r.get("status")?,
        capabilities: r.get("capabilities")?,
        concurrency_limit: r.get("concurrency_limit")?,
        active_tasks: r.get("active_tasks")?,
        last_heartbeat_at: r.get("last_heartbeat_at")?,
        drain_requested: r.get::<_, i64>("drain_requested")? != 0,
        enabled: r.get::<_, i64>("enabled")? != 0,
        last_error: r.get("last_error")?,
        affinity_mode: r.get("affinity_mode")?,
        priority: r.get("priority")?,
        compress_enabled: r.get::<_, Option<i64>>("compress_enabled")?.map(|v| v != 0),
        compress_threads: r.get("compress_threads")?,
        meta: r.get("meta")?,
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
        cancel_requested: false,
    })
}

pub(crate) fn refresh_node_active_count_tx(
    db: &Connection,
    node_id: &str,
    now: f64,
) -> Result<i64, JobError> {
    let task_cnt: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE assigned_node_id=? \
             AND status IN ('DOWNLOADING','UPLOADING','CANCEL_REQUESTED')",
            [node_id],
            |r| r.get(0),
        )
        .map_err(db_err)?;
    let shard_cnt: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM task_shards WHERE assigned_node_id=? \
             AND status='RUNNING'",
            [node_id],
            |r| r.get(0),
        )
        .map_err(db_err)?;
    let cnt = task_cnt + shard_cnt;
    db.execute(
        "UPDATE nodes SET active_tasks=?, updated_at=? WHERE id=? AND active_tasks != ?",
        params![cnt, now, node_id, cnt],
    )
    .map_err(db_err)?;
    Ok(cnt)
}

pub(crate) fn effective_node_capabilities(
    node: &NodeRow,
    override_caps: Option<&[String]>,
) -> BTreeSet<String> {
    let admin_raw: Vec<String> = serde_json::from_str(&node.capabilities)
        .unwrap_or_else(|_| ALL_SOURCES.iter().map(|s| (*s).to_string()).collect());
    let admin_caps: BTreeSet<String> = admin_raw
        .into_iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| ALL_SOURCES.contains(&s.as_str()))
        .collect();

    if let Some(ov) = override_caps {
        let worker_caps: BTreeSet<String> = ov
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| ALL_SOURCES.contains(&s.as_str()))
            .collect();
        return admin_caps.intersection(&worker_caps).cloned().collect();
    }

    let meta_val = decode_json_value(Some(node.meta.clone()), json!({}));
    if let Some(arr) = meta_val
        .get("worker_capabilities")
        .and_then(|v| v.as_array())
    {
        let worker_caps: BTreeSet<String> = arr
            .iter()
            .filter_map(|v| v.as_str())
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| ALL_SOURCES.contains(&s.as_str()))
            .collect();
        return admin_caps.intersection(&worker_caps).cloned().collect();
    }
    admin_caps
}

fn generate_worker_token() -> String {
    let mut buf = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

fn normalize_priority(p: i64) -> Result<i64, JobError> {
    if !(-100..=100).contains(&p) {
        return Err(JobError::validation("priority 必须在 -100 到 100 之间"));
    }
    Ok(p)
}

fn normalize_compress_threads(t: i64) -> Result<i64, JobError> {
    if !(1..=16).contains(&t) {
        return Err(JobError::validation("compress_threads 必须在 1 到 16 之间"));
    }
    Ok(t)
}

fn clean_capabilities(caps: &[String]) -> Result<Vec<String>, JobError> {
    let mut out = Vec::new();
    for raw in caps {
        let c = raw.trim().to_ascii_lowercase();
        if c.is_empty() {
            continue;
        }
        if !ALL_SOURCES.contains(&c.as_str()) {
            return Err(JobError::validation(format!("不支持的图源: {c}")));
        }
        if !out.contains(&c) {
            out.push(c);
        }
    }
    Ok(out)
}

impl Db {
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_node(
        &self,
        node_id: &str,
        name: &str,
        role: &str,
        status: &str,
        capabilities: &[String],
        concurrency_limit: i64,
        active_tasks: i64,
        last_heartbeat_at: Option<f64>,
        meta: &Value,
        endpoint_url: Option<&str>,
    ) -> Result<NodeRow, JobError> {
        let now = unix_now();
        let hb = last_heartbeat_at.unwrap_or(now);
        let caps_json = serde_json::to_string(capabilities).unwrap_or_else(|_| "[]".to_string());
        let meta_json = serde_json::to_string(meta).unwrap_or_else(|_| "{}".to_string());
        self.with_tx(|db| {
            db.execute(
                "INSERT INTO nodes(id, name, role, endpoint_url, status, capabilities, concurrency_limit, active_tasks, last_heartbeat_at, meta, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT(id) DO UPDATE SET \
                 name=excluded.name, role=excluded.role, endpoint_url=COALESCE(excluded.endpoint_url, nodes.endpoint_url), \
                 status=excluded.status, capabilities=excluded.capabilities, concurrency_limit=excluded.concurrency_limit, \
                 active_tasks=excluded.active_tasks, last_heartbeat_at=excluded.last_heartbeat_at, meta=excluded.meta, updated_at=excluded.updated_at",
                params![node_id, name, role, endpoint_url, status, caps_json, concurrency_limit, active_tasks, hb, meta_json, now, now],
            )
            .map_err(db_err)?;
            db.query_row("SELECT * FROM nodes WHERE id=?", [node_id], row_to_node)
                .map_err(db_err)
        })
    }

    pub fn get_node(&self, node_id: &str) -> Result<Option<NodeRow>, JobError> {
        self.with_conn(|db| {
            db.query_row("SELECT * FROM nodes WHERE id=?", [node_id], row_to_node)
                .optional()
                .map_err(db_err)
        })
    }

    pub fn list_nodes(&self) -> Result<Vec<NodeRow>, JobError> {
        self.with_conn(|db| {
            let mut stmt = db
                .prepare("SELECT * FROM nodes ORDER BY priority DESC, CASE WHEN role='master' THEN 0 ELSE 1 END, created_at ASC")
                .map_err(db_err)?;
            let rows = stmt
                .query_map([], row_to_node)
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            Ok(rows)
        })
    }

    pub fn create_worker_node(
        &self,
        name: &str,
        capabilities: &[String],
        node_id: Option<&str>,
        priority: i64,
    ) -> Result<(NodeRow, String), JobError> {
        let clean_priority = normalize_priority(priority)?;
        let clean_name: String = name
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(64)
            .collect();
        if clean_name.is_empty() {
            return Err(JobError::validation("节点名称不能为空"));
        }
        let nid = match node_id {
            Some(id) if !id.trim().is_empty() => id.trim().to_string(),
            _ => format!("node-{}", &Uuid::new_v4().simple().to_string()[..12]),
        };
        if nid == "local" || !node_id_re().is_match(&nid) {
            return Err(JobError::validation("节点 ID 格式无效"));
        }
        let mut caps = clean_capabilities(capabilities)?;
        if caps.is_empty() {
            caps = ALL_SOURCES.iter().map(|s| (*s).to_string()).collect();
        }
        let raw_token = generate_worker_token();
        let token_hash = sha256_hex(&raw_token);
        let token_prefix: String = raw_token.chars().take(8).collect();
        let now = unix_now();
        let caps_json = serde_json::to_string(&caps).unwrap_or_else(|_| "[]".to_string());

        self.with_tx(|db| {
            let exists: Option<i64> = db
                .query_row("SELECT 1 FROM nodes WHERE id=?", [&nid], |r| r.get(0))
                .optional()
                .map_err(db_err)?;
            if exists.is_some() {
                return Err(JobError::validation(format!("节点 ID 已存在: {nid}")));
            }
            db.execute(
                "INSERT INTO nodes(id, name, role, token_hash, token_prefix, status, capabilities, concurrency_limit, active_tasks, last_heartbeat_at, drain_requested, enabled, affinity_mode, priority, meta, created_at, updated_at) \
                 VALUES (?, ?, 'worker', ?, ?, 'OFFLINE', ?, 1, 0, 0, 0, 1, 'any', ?, '{}', ?, ?)",
                params![nid, clean_name, token_hash, token_prefix, caps_json, clean_priority, now, now],
            )
            .map_err(db_err)?;
            let row = db
                .query_row("SELECT * FROM nodes WHERE id=?", [&nid], row_to_node)
                .map_err(db_err)?;
            Ok((row, raw_token))
        })
    }

    pub fn rotate_node_token(&self, node_id: &str) -> Result<(NodeRow, String), JobError> {
        if node_id == "local" {
            return Err(JobError::validation("本地主节点无需接入令牌"));
        }
        let raw_token = generate_worker_token();
        let token_hash = sha256_hex(&raw_token);
        let token_prefix: String = raw_token.chars().take(8).collect();
        let now = unix_now();
        self.with_tx(|db| {
            let changed = db
                .execute(
                    "UPDATE nodes SET token_hash=?, token_prefix=?, updated_at=? WHERE id=? AND role='worker'",
                    params![token_hash, token_prefix, now, node_id],
                )
                .map_err(db_err)?;
            if changed == 0 {
                return Err(JobError::validation("节点不存在"));
            }
            let row = db
                .query_row("SELECT * FROM nodes WHERE id=?", [node_id], row_to_node)
                .map_err(db_err)?;
            Ok((row, raw_token))
        })
    }

    pub fn update_node_config(
        &self,
        node_id: &str,
        patch: NodeConfigPatch,
    ) -> Result<NodeRow, JobError> {
        let mut sets: Vec<&str> = Vec::new();
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(name) = patch.name {
            let clean: String = name
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(64)
                .collect();
            if clean.is_empty() {
                return Err(JobError::validation("节点名称不能为空"));
            }
            sets.push("name=?");
            vals.push(clean.into());
        }
        if let Some(caps_in) = patch.capabilities {
            if node_id == "local" {
                return Err(JobError::validation("本地主节点图源能力由配置文件控制"));
            }
            let caps = clean_capabilities(&caps_in)?;
            if caps.is_empty() {
                return Err(JobError::validation("至少保留一个支持的图源"));
            }
            sets.push("capabilities=?");
            vals.push(
                serde_json::to_string(&caps)
                    .unwrap_or_else(|_| "[]".to_string())
                    .into(),
            );
        }
        if let Some(d) = patch.drain_requested {
            sets.push("drain_requested=?");
            vals.push(i64::from(d).into());
        }
        if let Some(e) = patch.enabled {
            sets.push("enabled=?");
            vals.push(i64::from(e).into());
        }
        if let Some(mode) = patch.affinity_mode {
            let clean = {
                let m = mode.trim().to_ascii_lowercase();
                if m.is_empty() {
                    "any".to_string()
                } else {
                    m
                }
            };
            if !matches!(clean.as_str(), "any" | "affinity" | "strict" | "preferred") {
                return Err(JobError::validation(format!(
                    "不支持的 affinity_mode: {clean}"
                )));
            }
            sets.push("affinity_mode=?");
            vals.push(clean.into());
        }
        if let Some(p) = patch.priority {
            sets.push("priority=?");
            vals.push(normalize_priority(p)?.into());
        }
        if let Some(ce) = patch.compress_enabled {
            if node_id == "local" && ce == Some(false) {
                return Err(JobError::validation("主控节点不支持关闭自身图片压缩能力"));
            }
            sets.push("compress_enabled=?");
            vals.push(match ce {
                Some(b) => rusqlite::types::Value::Integer(i64::from(b)),
                None => rusqlite::types::Value::Null,
            });
        }
        if let Some(ct) = patch.compress_threads {
            sets.push("compress_threads=?");
            vals.push(match ct {
                Some(n) => rusqlite::types::Value::Integer(normalize_compress_threads(n)?),
                None => rusqlite::types::Value::Null,
            });
        }

        if sets.is_empty() {
            return self
                .get_node(node_id)?
                .ok_or_else(|| JobError::validation("节点不存在"));
        }
        sets.push("updated_at=?");
        vals.push(unix_now().into());
        vals.push(node_id.to_string().into());

        self.with_tx(|db| {
            let sql = format!("UPDATE nodes SET {} WHERE id=?", sets.join(", "));
            let changed = db.execute(&sql, params_from_iter(vals)).map_err(db_err)?;
            if changed == 0 {
                return Err(JobError::validation("节点不存在"));
            }
            db.query_row("SELECT * FROM nodes WHERE id=?", [node_id], row_to_node)
                .map_err(db_err)
        })
    }

    pub fn delete_node(&self, node_id: &str) -> Result<(), JobError> {
        if node_id == "local" {
            return Err(JobError::validation("不能删除本地主节点"));
        }
        let now = unix_now();
        self.with_tx(|db| {
            reclaim_expired_leases_tx(db, now)?;
            let exists: Option<i64> = db
                .query_row("SELECT 1 FROM nodes WHERE id=?", [node_id], |r| r.get(0))
                .optional()
                .map_err(db_err)?;
            if exists.is_none() {
                return Err(JobError::validation("节点不存在"));
            }
            let active: i64 = db
                .query_row(
                    "SELECT (SELECT COUNT(*) FROM tasks WHERE assigned_node_id=? AND status NOT IN ('COMPLETED','FAILED','CANCELLED')) + \
                     (SELECT COUNT(*) FROM task_shards WHERE assigned_node_id=? AND status='RUNNING')",
                    params![node_id, node_id],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            if active > 0 {
                return Err(JobError::validation("该节点当前仍有正在执行的任务，请先排空或取消任务后再删除"));
            }
            db.execute("DELETE FROM nodes WHERE id=?", [node_id])
                .map_err(db_err)?;
            Ok(())
        })
    }

    pub fn authenticate_worker_token(&self, raw_token: &str) -> Result<Option<NodeRow>, JobError> {
        let token = raw_token.trim();
        if token.is_empty() {
            return Ok(None);
        }
        let candidate_hash = sha256_hex(token);
        let candidate_bytes = candidate_hash.as_bytes();
        self.with_conn(|db| {
            let mut stmt = db
                .prepare("SELECT * FROM nodes WHERE role='worker' AND token_hash=?")
                .map_err(db_err)?;
            let rows = stmt
                .query_map([&candidate_hash], row_to_node)
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            let mut matched = None;
            for node in rows {
                if let Some(ref stored) = node.token_hash {
                    if stored.as_bytes().ct_eq(candidate_bytes).into() {
                        matched = Some(node);
                    }
                }
            }
            Ok(matched)
        })
    }

    pub fn record_node_heartbeat(
        &self,
        node_id: &str,
        status: &str,
        worker_capabilities: Option<&[String]>,
        meta: Option<&Value>,
        last_error: Option<&str>,
        active_task_id: Option<&str>,
    ) -> Result<NodeRow, JobError> {
        let now = unix_now();
        self.with_tx(|db| {
            reclaim_expired_leases_tx(db, now)?;
            let row = db
                .query_row("SELECT * FROM nodes WHERE id=?", [node_id], row_to_node)
                .optional()
                .map_err(db_err)?
                .ok_or_else(|| JobError::validation("节点不存在"))?;

            let mut merged = match serde_json::from_str::<Value>(&row.meta) {
                Ok(Value::Object(map)) => map,
                _ => serde_json::Map::new(),
            };
            if let Some(Value::Object(new_map)) = meta {
                let mut added: Vec<(String, Value)> = Vec::new();
                for (k, v) in new_map {
                    if k != "worker_capabilities" && k.len() <= 64 {
                        added.push((k.clone(), v.clone()));
                    }
                }
                if !added.is_empty() {
                    let prev = std::mem::take(&mut merged);
                    let mut candidate = prev.clone();
                    for (k, v) in added {
                        candidate.insert(k, v);
                    }
                    let fits = serde_json::to_vec(&candidate)
                        .map(|b| b.len() <= 16384)
                        .unwrap_or(false);
                    merged = if fits { candidate } else { prev };
                }
            }
            if let Some(caps) = worker_capabilities {
                let mut clean = Vec::new();
                for raw in caps {
                    let c = raw.trim().to_ascii_lowercase();
                    if ALL_SOURCES.contains(&c.as_str()) && !clean.contains(&c) {
                        clean.push(c);
                    }
                }
                merged.insert("worker_capabilities".to_string(), json!(clean));
            }

            let active_cnt = refresh_node_active_count_tx(db, node_id, now)?;
            let effective_status = if !row.enabled {
                "DISABLED"
            } else if row.drain_requested {
                "DRAINING"
            } else if matches!(status, "ONLINE" | "DEGRADED" | "OFFLINE") {
                status
            } else {
                "ONLINE"
            };
            let err_val: Option<String> = match last_error {
                None => row.last_error.clone(),
                Some(s) => {
                    let truncated: String = s.chars().take(500).collect();
                    if truncated.is_empty() { None } else { Some(truncated) }
                }
            };
            let meta_json = serde_json::to_string(&Value::Object(merged)).unwrap_or_else(|_| "{}".to_string());
            db.execute(
                "UPDATE nodes SET status=?, active_tasks=?, last_heartbeat_at=?, meta=?, last_error=?, updated_at=? WHERE id=?",
                params![effective_status, active_cnt, now, meta_json, err_val, now, node_id],
            )
            .map_err(db_err)?;

            let mut cancel_requested = false;
            if let Some(tid) = active_task_id {
                let res: Option<(i64, Option<String>, i64)> = db
                    .query_row(
                        "SELECT cancel_requested, assigned_node_id, is_sharded FROM tasks WHERE id=?",
                        [tid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(db_err)?;
                if let Some((cr, assigned, is_sharded)) = res {
                    if cr != 0 && (assigned.as_deref() == Some(node_id) || is_sharded != 0) {
                        cancel_requested = true;
                    }
                }
            }

            let mut updated = db
                .query_row("SELECT * FROM nodes WHERE id=?", [node_id], row_to_node)
                .map_err(db_err)?;
            updated.cancel_requested = cancel_requested;
            Ok(updated)
        })
    }

    pub fn get_node_active_tasks(&self) -> Result<BTreeMap<String, NodeActiveTask>, JobError> {
        self.with_conn(|db| {
            let mut stmt = db
                .prepare(
                    "SELECT t.id, t.assigned_node_id, t.status, t.progress, t.snapshot, m.title, m.source, m.source_id \
                     FROM tasks t LEFT JOIN manga m ON m.id = t.manga_id \
                     WHERE t.assigned_node_id IS NOT NULL AND t.status IN ('DOWNLOADING','UPLOADING','CANCEL_REQUESTED') \
                     ORDER BY t.updated_at DESC",
                )
                .map_err(db_err)?;
            let mut map = BTreeMap::new();
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, Option<String>>(7)?,
                    ))
                })
                .map_err(db_err)?;
            for item in rows {
                let (id, nid, status, progress, snapshot, m_title, m_src, m_sid) = item.map_err(db_err)?;
                if map.contains_key(&nid) {
                    continue;
                }
                let snap: Value = serde_json::from_str(&snapshot).unwrap_or_else(|_| json!({}));
                let title = m_title
                    .or_else(|| snap.get("title").and_then(|v| v.as_str()).map(String::from))
                    .unwrap_or_default()
                    .chars()
                    .take(120)
                    .collect();
                let source = m_src
                    .or_else(|| snap.get("source").and_then(|v| v.as_str()).map(String::from))
                    .unwrap_or_default();
                let source_id = m_sid
                    .or_else(|| snap.get("source_id").and_then(|v| v.as_str()).map(String::from))
                    .unwrap_or_default();
                map.insert(
                    nid,
                    NodeActiveTask {
                        id,
                        status,
                        progress,
                        title,
                        source,
                        source_id,
                    },
                );
            }
            drop(stmt);

            let mut shard_stmt = db
                .prepare(
                    "SELECT s.task_id, s.assigned_node_id, s.chapter_ordinal, s.start_page, s.end_page, \
                     t.snapshot, m.title, m.source, m.source_id \
                     FROM task_shards s \
                     JOIN tasks t ON t.id = s.task_id \
                     LEFT JOIN manga m ON m.id = s.manga_id \
                     WHERE s.assigned_node_id IS NOT NULL AND s.status='RUNNING' \
                     ORDER BY s.updated_at DESC",
                )
                .map_err(db_err)?;
            let shard_rows = shard_stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, Option<String>>(8)?,
                    ))
                })
                .map_err(db_err)?;
            for item in shard_rows {
                let (tid, nid, ch_ord, start_p, end_p, snapshot, m_title, m_src, m_sid) =
                    item.map_err(db_err)?;
                if map.contains_key(&nid) {
                    continue;
                }
                let snap: Value = serde_json::from_str(&snapshot).unwrap_or_else(|_| json!({}));
                let title = m_title
                    .or_else(|| snap.get("title").and_then(|v| v.as_str()).map(String::from))
                    .unwrap_or_default()
                    .chars()
                    .take(120)
                    .collect();
                let source = m_src
                    .or_else(|| snap.get("source").and_then(|v| v.as_str()).map(String::from))
                    .unwrap_or_default();
                let source_id = m_sid
                    .or_else(|| snap.get("source_id").and_then(|v| v.as_str()).map(String::from))
                    .unwrap_or_default();
                map.insert(
                    nid,
                    NodeActiveTask {
                        id: tid,
                        status: "DOWNLOADING".to_string(),
                        progress: format!("分片任务 · 第{ch_ord}话 P{start_p}-{end_p}"),
                        title,
                        source,
                        source_id,
                    },
                );
            }
            Ok(map)
        })
    }

    /// Runtime toggle for whether remote worker nodes offload image descrambling/compression
    /// to Master (`true`) or compress images locally on the worker node (`false`).
    pub fn get_worker_compress_on_master(&self, default: bool) -> bool {
        let raw = self.get_setting(WORKER_COMPRESS_DB_KEY).unwrap_or_default();
        match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => true,
            "false" | "0" => false,
            _ => default,
        }
    }

    pub fn set_worker_compress_on_master(&self, compress_on_master: bool) -> Result<bool, JobError> {
        self.set_setting(
            WORKER_COMPRESS_DB_KEY,
            if compress_on_master { "true" } else { "false" },
        )?;
        Ok(compress_on_master)
    }
}

#[cfg(test)]
mod tests {
    use crate::Db;

    #[test]
    fn worker_compress_setting_roundtrip() {
        let db = Db::open_in_memory().unwrap();
        assert!(db.get_worker_compress_on_master(true));
        assert!(!db.get_worker_compress_on_master(false));

        assert!(!db.set_worker_compress_on_master(false).unwrap());
        assert!(!db.get_worker_compress_on_master(true));

        assert!(db.set_worker_compress_on_master(true).unwrap());
        assert!(db.get_worker_compress_on_master(false));
    }

    #[test]
    fn per_node_compress_override_roundtrip() {
        use crate::NodeConfigPatch;
        let db = Db::open_in_memory().unwrap();
        let (node, _) = db
            .create_worker_node("FastNode", &["jmcomic".to_string()], None, 0)
            .unwrap();
        assert_eq!(node.compress_enabled, None);
        assert_eq!(node.compress_threads, None);

        let updated = db
            .update_node_config(
                &node.id,
                NodeConfigPatch {
                    compress_enabled: Some(Some(true)),
                    compress_threads: Some(Some(4)),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(updated.compress_enabled, Some(true));
        assert_eq!(updated.compress_threads, Some(4));

        // Omitting fields preserves existing values.
        let keep = db
            .update_node_config(
                &node.id,
                NodeConfigPatch {
                    priority: Some(10),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(keep.compress_enabled, Some(true));
        assert_eq!(keep.compress_threads, Some(4));
        assert_eq!(keep.priority, 10);

        // Explicit None resets to inherit/default.
        let reset = db
            .update_node_config(
                &node.id,
                NodeConfigPatch {
                    compress_enabled: Some(None),
                    compress_threads: Some(None),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(reset.compress_enabled, None);
        assert_eq!(reset.compress_threads, None);

        // Invalid threads rejected.
        assert!(db
            .update_node_config(
                &node.id,
                NodeConfigPatch {
                    compress_threads: Some(Some(0)),
                    ..Default::default()
                },
            )
            .is_err());
        assert!(db
            .update_node_config(
                &node.id,
                NodeConfigPatch {
                    compress_threads: Some(Some(17)),
                    ..Default::default()
                },
            )
            .is_err());
    }
}
