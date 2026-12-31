use crate::diagnostics::read_disk_usage;
use ht_core::security::{redact_secrets, unix_now};
use ht_core::{Settings, ALL_SOURCES};
use ht_db::{Db, NodeActiveTask, NodeRow};
use ht_storage::{MultiStorage, S3Client};
use ht_telegraph::TelegraphClient;
use ht_tg_api::ChannelPublisher;
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const NODE_STALE_SECONDS: f64 = 90.0;
const PROBE_CACHE_TTL_SECONDS: f64 = 30.0;

fn read_process_memory_mb() -> Value {
    let mut rss_mb: Option<f64> = None;
    let mut limit_mb: Option<f64> = None;
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                if let Some(kb) = rest
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    rss_mb = Some(((kb as f64 / 1024.0) * 10.0).round() / 10.0);
                    break;
                }
            }
        }
    }
    for path in [
        "/sys/fs/cgroup/memory.max",
        "/sys/fs/cgroup/memory/memory.limit_in_bytes",
    ] {
        if let Ok(raw) = fs::read_to_string(path) {
            if let Ok(val) = raw.trim().parse::<u64>() {
                if val > 0 && val < (1u64 << 50) {
                    limit_mb = Some(((val as f64 / 1_048_576.0) * 10.0).round() / 10.0);
                    break;
                }
            }
        }
    }
    json!({ "rss_mb": rss_mb, "limit_mb": limit_mb })
}

#[derive(Clone)]
pub struct NodeInspector {
    pub settings: Settings,
    pub db: Db,
    pub storage_root: PathBuf,
    pub publisher: Option<ChannelPublisher>,
    pub s3: Option<S3Client>,
    pub storage: Option<MultiStorage>,
    pub telegraph: Option<TelegraphClient>,
    pub started: Instant,
    pub heartbeat_ms: Arc<AtomicI64>,
    pub current_task_id: Arc<Mutex<Option<String>>>,
    pub secrets: Vec<String>,
    probe_cache: Arc<Mutex<Option<(Instant, Value)>>>,
    probe_http: Client,
}

impl NodeInspector {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        settings: Settings,
        db: Db,
        storage_root: PathBuf,
        publisher: Option<ChannelPublisher>,
        s3: Option<S3Client>,
        telegraph: Option<TelegraphClient>,
        started: Instant,
        heartbeat_ms: Arc<AtomicI64>,
        current_task_id: Arc<Mutex<Option<String>>>,
        secrets: Vec<String>,
    ) -> Self {
        let probe_http = Client::builder()
            .timeout(Duration::from_secs(8))
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            settings,
            db,
            storage_root,
            publisher,
            s3,
            storage: None,
            telegraph,
            started,
            heartbeat_ms,
            current_task_id,
            secrets,
            probe_cache: Arc::new(Mutex::new(None)),
            probe_http,
        }
    }

    pub fn with_storage(mut self, storage: MultiStorage) -> Self {
        self.storage = Some(storage);
        self
    }

    pub fn heartbeat_age_secs(&self) -> f64 {
        let last = self.heartbeat_ms.load(Ordering::Relaxed) as f64 / 1000.0;
        (unix_now() - last).max(0.0)
    }

    pub fn git_revision(&self) -> String {
        option_env!("HT_GIT_REV")
            .unwrap_or(env!("CARGO_PKG_VERSION"))
            .to_string()
    }

    pub async fn collect_local_snapshot(&self) -> Value {
        let now = unix_now();
        let hb_age = self.heartbeat_age_secs();
        let node_status = if hb_age < 30.0 {
            "ONLINE"
        } else if hb_age < NODE_STALE_SECONDS {
            "DEGRADED"
        } else {
            "OFFLINE"
        };

        let disk = match read_disk_usage(&self.storage_root) {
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
                "free_bytes": Value::Null, "total_bytes": Value::Null, "used_bytes": Value::Null,
                "free_gb": Value::Null, "total_gb": Value::Null, "used_percent": Value::Null,
            }),
        };

        let cur_tid = self.current_task_id.lock().await.clone();
        let mut active_tasks = 0i64;
        let mut cur_task_info = Value::Null;
        if let Some(tid) = cur_tid {
            active_tasks = 1;
            if let Ok(Some(row)) = self.db.get_task(&tid) {
                let snap: Value = serde_json::from_str(&row.snapshot).unwrap_or_else(|_| json!({}));
                cur_task_info = json!({
                    "id": row.id,
                    "status": row.status,
                    "progress": row.progress,
                    "title": snap.get("title").and_then(|v| v.as_str()).unwrap_or("").chars().take(120).collect::<String>(),
                    "source": snap.get("source").and_then(|v| v.as_str()).unwrap_or(""),
                    "source_id": snap.get("source_id").and_then(|v| v.as_str()).unwrap_or(""),
                });
            }
        }

        let meta = json!({
            "uptime_seconds": self.started.elapsed().as_secs(),
            "heartbeat_age_seconds": (hb_age * 10.0).round() / 10.0,
            "disk": disk,
            "memory": read_process_memory_mb(),
            "python_version": "rust-master",
            "platform": std::env::consts::OS,
            "git_revision": self.git_revision(),
            "current_task": cur_task_info,
            "pid": std::process::id(),
            "image_format": self.settings.image_format,
            "image_optimize_enabled": self.settings.image_optimize_enabled,
            "runtime": "rust",
        });

        let existing = self.db.get_node("local").ok().flatten();
        let drain_requested = existing
            .as_ref()
            .map(|n| n.drain_requested)
            .unwrap_or(false);
        let db_enabled = existing.as_ref().map(|n| n.enabled).unwrap_or(true);
        let effective_enabled = db_enabled && self.settings.local_worker_enabled;
        let display_status = if !effective_enabled {
            "DISABLED"
        } else if drain_requested && matches!(node_status, "ONLINE" | "DEGRADED") {
            "DRAINING"
        } else {
            node_status
        };
        let concurrency_limit = if self.settings.local_worker_enabled {
            1
        } else {
            0
        };
        let local_name = existing
            .as_ref()
            .map(|n| n.name.clone())
            .unwrap_or_else(|| "主节点 (Local)".to_string());
        let local_priority = existing.as_ref().map(|n| n.priority).unwrap_or(0);
        let local_compress_threads = existing.as_ref().and_then(|n| n.compress_threads);
        let eff_local_compress_threads = local_compress_threads
            .unwrap_or(self.settings.worker_compress_concurrency as i64)
            .clamp(1, 16);
        let last_error = existing.as_ref().and_then(|n| n.last_error.clone());
        let last_hb_epoch = (now - hb_age).max(0.0);
        let caps: Vec<String> = ALL_SOURCES.iter().map(|s| (*s).to_string()).collect();

        let _ = self.db.upsert_node(
            "local",
            &local_name,
            "master",
            display_status,
            &caps,
            concurrency_limit,
            active_tasks,
            Some(last_hb_epoch),
            &meta,
            None,
        );

        json!({
            "id": "local",
            "name": local_name,
            "role": "master",
            "status": display_status,
            "capabilities": caps,
            "worker_capabilities": caps,
            "concurrency_limit": concurrency_limit,
            "download_concurrency": self.settings.download_concurrency,
            "active_tasks": active_tasks,
            "drain_requested": drain_requested,
            "enabled": effective_enabled,
            "priority": local_priority,
            "compress_enabled": true,
            "compress_threads": local_compress_threads,
            "effective_compress_enabled": true,
            "effective_compress_threads": eff_local_compress_threads,
            "token_prefix": Value::Null,
            "last_error": last_error,
            "last_heartbeat_at": last_hb_epoch,
            "heartbeat_age_seconds": (hb_age * 10.0).round() / 10.0,
            "meta": meta,
        })
    }

    pub fn format_worker_node(
        &self,
        row: &NodeRow,
        active_by_node: Option<&BTreeMap<String, NodeActiveTask>>,
    ) -> Value {
        let now = unix_now();
        let caps: Value = serde_json::from_str(&row.capabilities).unwrap_or_else(|_| json!([]));
        let mut meta: Value = serde_json::from_str(&row.meta).unwrap_or_else(|_| json!({}));
        if !meta.is_object() {
            meta = json!({});
        }
        let hb_age = if row.last_heartbeat_at > 0.0 {
            Some((now - row.last_heartbeat_at).max(0.0))
        } else {
            None
        };
        let status = if !row.enabled {
            "DISABLED"
        } else if row.last_heartbeat_at <= 0.0
            || hb_age.map(|a| a > NODE_STALE_SECONDS).unwrap_or(true)
        {
            "OFFLINE"
        } else if row.drain_requested {
            "DRAINING"
        } else {
            row.status.as_str()
        };

        if let Some(map) = active_by_node {
            if let Some(cur) = map.get(&row.id) {
                if let Some(obj) = meta.as_object_mut() {
                    obj.insert(
                        "current_task".to_string(),
                        serde_json::to_value(cur).unwrap_or(Value::Null),
                    );
                }
            }
        }
        let worker_caps = meta
            .get("worker_capabilities")
            .filter(|v| v.is_array())
            .cloned()
            .unwrap_or_else(|| caps.clone());

        let global_compress_on_master = self
            .db
            .get_worker_compress_on_master(self.settings.worker_compress_on_master);
        let eff_compress_enabled = row
            .compress_enabled
            .unwrap_or(!global_compress_on_master);
        let eff_compress_threads = row.compress_threads.unwrap_or(1).clamp(1, 16);

        json!({
            "id": row.id,
            "name": row.name,
            "role": row.role,
            "status": status,
            "capabilities": caps,
            "worker_capabilities": worker_caps,
            "concurrency_limit": 1,
            "download_concurrency": meta.get("download_concurrency").cloned().unwrap_or(Value::Null),
            "active_tasks": row.active_tasks,
            "drain_requested": row.drain_requested,
            "enabled": row.enabled,
            "priority": row.priority,
            "compress_enabled": row.compress_enabled,
            "compress_threads": row.compress_threads,
            "effective_compress_enabled": eff_compress_enabled,
            "effective_compress_threads": eff_compress_threads,
            "token_prefix": row.token_prefix,
            "last_error": row.last_error,
            "last_heartbeat_at": row.last_heartbeat_at,
            "heartbeat_age_seconds": hb_age.map(|a| (a * 10.0).round() / 10.0),
            "meta": meta,
        })
    }

    pub async fn list_nodes_payload(&self) -> Value {
        let local = self.collect_local_snapshot().await;
        let rows = self.db.list_nodes().unwrap_or_default();
        let active_map = self.db.get_node_active_tasks().unwrap_or_default();
        let mut nodes = Vec::with_capacity(rows.len());
        for row in rows {
            if row.id == "local" {
                nodes.push(local.clone());
            } else {
                nodes.push(self.format_worker_node(&row, Some(&active_map)));
            }
        }
        let stats = self.db.overview_stats().ok();
        let online_nodes = nodes
            .iter()
            .filter(|n| {
                matches!(
                    n.get("status").and_then(|v| v.as_str()).unwrap_or(""),
                    "ONLINE" | "DEGRADED" | "DRAINING"
                )
            })
            .count();
        let total_concurrency: i64 = nodes
            .iter()
            .filter(|n| {
                matches!(
                    n.get("status").and_then(|v| v.as_str()).unwrap_or(""),
                    "ONLINE" | "DEGRADED"
                ) && n.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true)
                    && !n
                        .get("drain_requested")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
            })
            .map(|n| {
                n.get("concurrency_limit")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0)
            })
            .sum();

        json!({
            "summary": {
                "total_nodes": nodes.len(),
                "online_nodes": online_nodes,
                "total_concurrency": total_concurrency,
                "running_tasks": stats.as_ref().map(|s| s.running_tasks).unwrap_or(0),
                "queued_tasks": stats.as_ref().map(|s| s.queued_tasks).unwrap_or(0),
                "multi_node_enabled": self.settings.multi_node_enabled,
                "worker_api_enabled": self.settings.worker_api_enabled,
                "local_worker_enabled": self.settings.local_worker_enabled,
                "dispatch_policy": self.settings.node_dispatch_policy,
                "public_url": self.settings.miniapp_public_url,
            },
            "nodes": nodes,
            "sources_config": {
                "jmcomic": { "label": "JMComic", "configured": true, "custom_domains": self.settings.provider_domains.len() },
                "exhentai": { "label": "ExHentai", "configured": !self.settings.exhentai_cookie.is_empty() },
                "ehentai": { "label": "E-Hentai", "configured": true },
                "nhentai": { "label": "nHentai", "configured": true, "api_key_configured": !self.settings.nhentai_api_key.is_empty() },
            }
        })
    }

    pub async fn run_probes(&self, force: bool) -> Value {
        if !force {
            let cache = self.probe_cache.lock().await;
            if let Some((at, ref val)) = *cache {
                if at.elapsed().as_secs_f64() < PROBE_CACHE_TTL_SECONDS {
                    let mut cloned = val.clone();
                    if let Some(obj) = cloned.as_object_mut() {
                        obj.insert("cached".to_string(), json!(true));
                    }
                    return cloned;
                }
            }
        }

        let (ch, st, tg) = tokio::join!(
            self.probe_channel(),
            self.probe_storage(),
            self.probe_telegraph()
        );
        let result = json!({
            "checked_at": unix_now(),
            "cached": false,
            "channel": ch,
            "storage": st,
            "telegraph": tg,
        });
        let mut cache = self.probe_cache.lock().await;
        *cache = Some((Instant::now(), result.clone()));
        result
    }

    async fn probe_channel(&self) -> Value {
        let Some(ref pub_client) = self.publisher else {
            return json!({ "configured": false, "ok": false, "error": "未配置 TELEGRAM_CHANNEL_ID" });
        };
        if pub_client.channel_id.is_empty() {
            return json!({ "configured": false, "ok": false, "error": "未配置 TELEGRAM_CHANNEL_ID" });
        }
        let t0 = Instant::now();
        match tokio::time::timeout(Duration::from_secs(10), pub_client.verify_channel()).await {
            Ok(Ok(info)) => json!({
                "configured": true, "ok": true, "latency_ms": t0.elapsed().as_millis() as u64,
                "title": info.title, "id": info.id, "username": info.username,
                "can_delete_messages": info.can_delete_messages,
            }),
            Ok(Err(e)) => json!({
                "configured": true, "ok": false, "latency_ms": t0.elapsed().as_millis() as u64,
                "error": redact_secrets(&e.to_string(), &self.secrets, false, Some(300)),
            }),
            Err(_) => json!({
                "configured": true, "ok": false, "latency_ms": t0.elapsed().as_millis() as u64,
                "error": "频道探测超时 (10s)",
            }),
        }
    }

    async fn probe_storage(&self) -> Value {
        let storage_status = self.storage.as_ref().map(|st| st.status());
        let local_enabled = storage_status
            .as_ref()
            .map(|s| s.config.local_enabled)
            .unwrap_or(false);
        let cloud_enabled = storage_status
            .as_ref()
            .map(|s| s.config.cloud_enabled)
            .unwrap_or(true);
        let local_probe = match self
            .storage
            .as_ref()
            .filter(|_| local_enabled)
            .and_then(|st| st.local())
        {
            Some(local) => {
                let t0 = Instant::now();
                match tokio::time::timeout(Duration::from_secs(10), local.verify()).await {
                    Ok(Ok(info)) => Some(json!({
                        "configured": true,
                        "ok": true,
                        "latency_ms": t0.elapsed().as_millis() as u64,
                        "root": info.root,
                        "backup_exists": info.backup_exists,
                        "backup_size_bytes": info.backup_size_bytes,
                        "backup_updated_at": info.backup_updated_at,
                        "public_url": info.public_url,
                    })),
                    Ok(Err(e)) => Some(json!({
                        "configured": true,
                        "ok": false,
                        "latency_ms": t0.elapsed().as_millis() as u64,
                        "error": redact_secrets(&e.to_string(), &self.secrets, false, Some(300)),
                    })),
                    Err(_) => Some(json!({
                        "configured": true,
                        "ok": false,
                        "latency_ms": t0.elapsed().as_millis() as u64,
                        "error": "本地存储探测超时 (10s)",
                    })),
                }
            }
            None => None,
        };

        let cloud_probe = match self
            .s3
            .as_ref()
            .filter(|s| cloud_enabled && s.is_configured())
        {
            Some(s3) => {
                let t0 = Instant::now();
                match tokio::time::timeout(Duration::from_secs(10), s3.verify_bucket()).await {
                    Ok(Ok(info)) => Some(json!({
                        "configured": true,
                        "ok": true,
                        "latency_ms": t0.elapsed().as_millis() as u64,
                        "bucket": info.bucket,
                        "region": info.region,
                        "public_url": info.public_url,
                    })),
                    Ok(Err(e)) => Some(json!({
                        "configured": true,
                        "ok": false,
                        "latency_ms": t0.elapsed().as_millis() as u64,
                        "error": redact_secrets(&e.to_string(), &self.secrets, false, Some(300)),
                    })),
                    Err(_) => Some(json!({
                        "configured": true,
                        "ok": false,
                        "latency_ms": t0.elapsed().as_millis() as u64,
                        "error": "云端存储探测超时 (10s)",
                    })),
                }
            }
            None => None,
        };

        if let Some(status) = storage_status {
            let primary = status.effective_primary.as_str();
            let backup = status.effective_backup.map(|b| b.as_str());
            let mode = match (status.effective_primary, status.effective_backup) {
                (_, Some(_)) => "dual",
                (ht_storage::StorageTarget::Cloud, None) => "s3",
                (ht_storage::StorageTarget::Local, None) => "local",
            };
            let local_ok = local_probe
                .as_ref()
                .and_then(|v| v.get("ok").and_then(|b| b.as_bool()))
                .unwrap_or(false);
            let cloud_ok = cloud_probe
                .as_ref()
                .and_then(|v| v.get("ok").and_then(|b| b.as_bool()))
                .unwrap_or(false);
            let overall_ok = match status.effective_primary {
                ht_storage::StorageTarget::Local => status.config.local_enabled && local_ok,
                ht_storage::StorageTarget::Cloud => status.config.cloud_enabled && cloud_ok,
            };
            let mut out = json!({
                "configured": status.local_available || status.cloud_available,
                "ok": overall_ok,
                "mode": mode,
                "primary": primary,
                "backup": backup,
                "backup_media": status.config.backup_media,
                "local": local_probe,
                "cloud": cloud_probe,
            });
            match status.effective_primary {
                ht_storage::StorageTarget::Cloud => {
                    if let Some(ref cp) = cloud_probe {
                        for key in ["latency_ms", "bucket", "region", "public_url", "error"] {
                            if let Some(val) = cp.get(key) {
                                out[key] = val.clone();
                            }
                        }
                    }
                }
                ht_storage::StorageTarget::Local => {
                    if let Some(ref lp) = local_probe {
                        for key in ["latency_ms", "public_url", "error"] {
                            if let Some(val) = lp.get(key) {
                                out[key] = val.clone();
                            }
                        }
                    }
                }
            }
            return out;
        }

        match cloud_probe {
            Some(cp) => {
                let mut out = cp;
                out["mode"] = json!("s3");
                out
            }
            None => json!({
                "configured": false, "ok": true, "mode": "catbox",
                "upload_url": self.settings.telegraph_upload_url,
            }),
        }
    }

    async fn probe_telegraph(&self) -> Value {
        let api_url = self
            .telegraph
            .as_ref()
            .map(|t| t.api_url.clone())
            .unwrap_or_else(|| self.settings.telegraph_api_url.clone());
        let token_ready = match &self.telegraph {
            Some(t) => t.has_token_ready().await,
            None => !self.settings.telegraph_access_token.is_empty(),
        };
        let t0 = Instant::now();
        match self
            .probe_http
            .get(format!("{}/getPage/test", api_url.trim_end_matches('/')))
            .send()
            .await
        {
            Ok(resp) => json!({
                "ok": resp.status().as_u16() < 500,
                "api_url": api_url,
                "token_ready": token_ready,
                "http_status": resp.status().as_u16(),
                "latency_ms": t0.elapsed().as_millis() as u64,
            }),
            Err(e) => json!({
                "ok": false,
                "api_url": api_url,
                "token_ready": token_ready,
                "latency_ms": t0.elapsed().as_millis() as u64,
                "error": redact_secrets(&e.to_string(), &self.secrets, false, Some(300)),
            }),
        }
    }
}
