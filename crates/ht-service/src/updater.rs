use ht_core::security::{redact_secrets, unix_now};
use ht_db::Db;
use ht_storage::LibrarySyncer;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio::sync::{Mutex, Notify};

#[derive(Clone)]
pub struct SelfUpdater {
    pub db: Db,
    pub data_dir: PathBuf,
    pub update_command: String,
    pub syncer: LibrarySyncer,
    pub restart_notify: Arc<Notify>,
    pub secrets: Vec<String>,
    lock: Arc<Mutex<()>>,
}

impl SelfUpdater {
    pub fn new(
        db: Db,
        data_dir: PathBuf,
        update_command: String,
        syncer: LibrarySyncer,
        restart_notify: Arc<Notify>,
        secrets: Vec<String>,
    ) -> Self {
        Self {
            db,
            data_dir,
            update_command: update_command.trim().to_string(),
            syncer,
            restart_notify,
            secrets,
            lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn trigger_restart(&self) {
        self.restart_notify.notify_waiters();
    }

    fn has_host_updater(&self) -> bool {
        self.data_dir.join(".host_updater_ready").is_file()
    }

    fn is_missing_host_script(args: &[String]) -> bool {
        for tok in args {
            if tok.ends_with("update.sh") && !Path::new(tok).exists() {
                return true;
            }
        }
        if args.len() >= 2 {
            let base = Path::new(&args[0])
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            if matches!(base, "bash" | "sh" | "zsh") {
                let target = &args[1];
                if !target.starts_with('-')
                    && (target.contains('/') || target.contains('\\'))
                    && !Path::new(target).exists()
                {
                    return true;
                }
            }
        }
        false
    }

    pub async fn run_update<F>(
        &self,
        chat_id: i64,
        message_id: Option<i64>,
        force: bool,
        on_progress: F,
    ) -> Result<Value, String>
    where
        F: Fn(&str),
    {
        let Ok(_guard) = self.lock.try_lock() else {
            return Err("已有更新操作正在执行，请稍候".to_string());
        };
        let active = self.db.count_active_tasks().unwrap_or(0);
        if active > 0 && !force {
            return Err(format!(
                "当前还有 {active} 个未结束的任务，请等待任务完成后更新，或发送 /update force 强制更新"
            ));
        }

        if !self.update_command.is_empty() {
            let args: Vec<String> = self
                .update_command
                .split_whitespace()
                .map(String::from)
                .collect();
            if args.is_empty() {
                return Err("UPDATE_COMMAND 为空".to_string());
            }
            if Self::is_missing_host_script(&args) {
                if self.has_host_updater() {
                    return self
                        .run_host_trigger(chat_id, message_id, force, on_progress)
                        .await;
                }
                return Err(
                    "UPDATE_COMMAND 指向的宿主机脚本在当前容器内不存在。请删除 .env 中的 UPDATE_COMMAND，并在宿主机运行: bash /opt/Hentai-Telegram/scripts/setup_host_updater.sh"
                        .to_string(),
                );
            }
            self.syncer.sync_to_r2(&self.db).await;
            on_progress("⏳ 正在执行自定义更新命令...");
            let mut child = Command::new(&args[0])
                .args(&args[1..])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .map_err(|e| format!("自定义更新命令启动失败: {e}"))?;

            async fn read_tail<R: tokio::io::AsyncRead + Unpin>(
                mut reader: Option<R>,
                max_bytes: usize,
            ) -> Vec<u8> {
                use tokio::io::AsyncReadExt;
                let Some(mut r) = reader.take() else {
                    return Vec::new();
                };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while let Ok(n) = r.read(&mut chunk).await {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.len() > max_bytes * 2 {
                        let drop_n = buf.len() - max_bytes;
                        buf.drain(..drop_n);
                    }
                }
                if buf.len() > max_bytes {
                    let drop_n = buf.len() - max_bytes;
                    buf.drain(..drop_n);
                }
                buf
            }

            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            let wait_res = tokio::time::timeout(Duration::from_secs(300), async {
                let (status, out_buf, err_buf) = tokio::join!(
                    child.wait(),
                    read_tail(stdout, 16 * 1024),
                    read_tail(stderr, 16 * 1024),
                );
                status.map(|s| (s, out_buf, err_buf))
            })
            .await;
            let (status, out_buf, err_buf) = wait_res
                .map_err(|_| "自定义更新命令执行超时".to_string())?
                .map_err(|e| format!("自定义更新命令等待失败: {e}"))?;

            let out_str = String::from_utf8_lossy(&out_buf).trim().to_string();
            let err_str = String::from_utf8_lossy(&err_buf).trim().to_string();
            if !status.success() {
                let raw = if !err_str.is_empty() {
                    err_str
                } else {
                    out_str
                };
                let safe = redact_secrets(&raw, &self.secrets, false, None);
                let tail: String = safe
                    .chars()
                    .rev()
                    .take(1200)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                return Err(format!("自定义更新命令执行失败：{tail}"));
            }
            let raw = if !out_str.is_empty() {
                out_str
            } else {
                err_str
            };
            let safe = redact_secrets(&raw, &self.secrets, false, None);
            let tail: String = safe
                .chars()
                .rev()
                .take(1200)
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            return Ok(json!({
                "mode": "command",
                "updated": true,
                "restarting": false,
                "output": tail,
            }));
        }

        if self.has_host_updater() {
            return self
                .run_host_trigger(chat_id, message_id, force, on_progress)
                .await;
        }
        Err(
            "当前运行在容器环境中且未启用宿主机自动更新服务。\n请在宿主机执行一次：bash /opt/Hentai-Telegram/scripts/setup_host_updater.sh，或直接在宿主机运行 bash /opt/Hentai-Telegram/update.sh"
                .to_string(),
        )
    }

    async fn run_host_trigger<F>(
        &self,
        chat_id: i64,
        message_id: Option<i64>,
        force: bool,
        on_progress: F,
    ) -> Result<Value, String>
    where
        F: Fn(&str),
    {
        let req_file = self.data_dir.join("update.request");
        let run_file = self.data_dir.join("update.running");
        let status_file = self.data_dir.join("update.status");
        let commit_file = self.data_dir.join(".app_commit");

        let commit_file_read = commit_file.clone();
        let old_commit: String = tokio::task::spawn_blocking(move || {
            read_regular_file_bounded(&commit_file_read, 128).unwrap_or_default()
        })
        .await
        .unwrap_or_default()
        .trim()
        .chars()
        .take(12)
        .collect();
        if let Ok(meta) = tokio::fs::symlink_metadata(&run_file).await {
            if !meta.file_type().is_symlink() && meta.is_file() {
                let stale = meta
                    .modified()
                    .ok()
                    .and_then(|m| std::time::SystemTime::now().duration_since(m).ok())
                    .is_some_and(|age| age > Duration::from_secs(1380));
                if stale {
                    tracing::warn!("removing_stale_update_running_file");
                    let _ = tokio::fs::remove_file(&run_file).await;
                } else {
                    return Err("已有宿主机更新任务正在执行，请稍后再试".to_string());
                }
            }
        }
        let _ = tokio::fs::remove_file(&status_file).await;
        self.syncer.sync_to_r2(&self.db).await;

        let notify_payload = json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "old_commit": old_commit.chars().take(7).collect::<String>(),
            "new_commit": "",
        });
        let _ = self
            .db
            .set_setting("pending_update_notify", &notify_payload.to_string());

        let tmp = self
            .data_dir
            .join(format!(".update_req.{}", uuid::Uuid::new_v4().simple()));
        let req_json = json!({ "force": force, "requested_at": unix_now() }).to_string();
        if let Err(e) = tokio::fs::write(&tmp, req_json).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            let _ = self.db.set_setting("pending_update_notify", "");
            return Err(format!("写入更新请求文件失败: {e}"));
        }
        if let Err(e) = tokio::fs::rename(&tmp, &req_file).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            let _ = self.db.set_setting("pending_update_notify", "");
            return Err(format!("提交更新请求文件失败: {e}"));
        }

        on_progress("⏳ 已通知宿主机执行更新（检查代码并重建容器），请稍候...");
        let start = Instant::now();
        let mut picked_up = false;

        // Match host_update_runner.sh (60s fetch + 1200s update.sh) with margin below systemd TimeoutStartSec=1320.
        while start.elapsed() < Duration::from_secs(1300) {
            if tokio::fs::symlink_metadata(&status_file)
                .await
                .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
            {
                let sf = status_file.clone();
                let raw = tokio::task::spawn_blocking(move || read_regular_file_bounded(&sf, 65_536))
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .unwrap_or_default();
                let _ = tokio::fs::remove_file(&status_file).await;
                let status: Value = match serde_json::from_str(&raw) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = self.db.set_setting("pending_update_notify", "");
                        return Err(format!("读取宿主机更新结果失败：{e}"));
                    }
                };
                if !status.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                    let msg = status
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("未知错误");
                    let safe = redact_secrets(msg, &self.secrets, false, None);
                    let tail: String = safe
                        .chars()
                        .rev()
                        .take(1200)
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect();
                    let _ = self.db.set_setting("pending_update_notify", "");
                    return Err(format!("宿主机更新失败：{tail}"));
                }
                let commit = status
                    .get("commit")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let updated = status
                    .get("updated")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if !updated {
                    let _ = self.db.set_setting("pending_update_notify", "");
                    return Ok(json!({
                        "mode": "git", "updated": false, "restarting": false,
                        "old_commit": if commit.is_empty() { old_commit.clone() } else { commit.clone() },
                        "new_commit": if commit.is_empty() { old_commit } else { commit },
                        "commits": [],
                    }));
                }
                return Ok(json!({
                    "mode": "host_trigger", "updated": true, "restarting": false,
                    "old_commit": old_commit, "new_commit": commit, "commits": [],
                }));
            }
            if !picked_up
                && (tokio::fs::symlink_metadata(&run_file)
                    .await
                    .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
                    || tokio::fs::symlink_metadata(&req_file).await.is_err())
            {
                picked_up = true;
            }
            if !picked_up && start.elapsed() >= Duration::from_secs(10) {
                let _ = tokio::fs::remove_file(&req_file).await;
                let _ = self.db.set_setting("pending_update_notify", "");
                return Err(
                    "宿主机自动更新监听器未响应，请检查 `systemctl status hentai-telegram-updater.path` 或直接在宿主机运行 `bash /opt/Hentai-Telegram/update.sh`"
                        .to_string(),
                );
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        if !picked_up {
            let _ = tokio::fs::remove_file(&req_file).await;
            let _ = self.db.set_setting("pending_update_notify", "");
        }
        Err(
            "等待宿主机更新超时，请检查宿主机 docker compose 日志或手动执行 bash update.sh"
                .to_string(),
        )
    }
}

fn read_regular_file_bounded(path: &std::path::Path, max_bytes: usize) -> Result<String, std::io::Error> {
    use std::io::Read;
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    let f = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    f.take(max_bytes as u64).read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}
