use ht_core::security::{html_escape, redact_secrets, unix_now, RecentLogs, UserService};
use ht_db::Db;
use ht_storage::MultiStorage;
use ht_tg_api::ChannelPublisher;
use serde_json::Value;
use std::path::PathBuf;
use std::time::Instant;

#[derive(Clone)]
pub struct Diagnostics {
    pub users: UserService,
    pub db: Db,
    pub logs: RecentLogs,
    pub publisher: Option<ChannelPublisher>,
    pub storage_root: PathBuf,
    pub storage: Option<MultiStorage>,
    pub multi_node_enabled: bool,
    pub started: Instant,
    pub secrets: Vec<String>,
}

impl Diagnostics {
    pub fn recent_logs(&self, actor: i64) -> Result<String, String> {
        self.users.require_admin(actor)?;
        Ok(self.logs.snapshot())
    }

    pub async fn status(&self, actor: i64, heartbeat_age_secs: f64) -> Result<String, String> {
        self.users.require_admin(actor)?;
        let rows = self.db.task_status_counts().unwrap_or_default();
        let disk_text = match read_disk_usage(&self.storage_root) {
            Some((free, total)) => format!(
                "可用 {:.1} / 总计 {:.1} GiB",
                free as f64 / 1_073_741_824.0,
                total as f64 / 1_073_741_824.0
            ),
            None => "无法读取".to_string(),
        };

        let channel_status = match &self.publisher {
            Some(pub_client) if !pub_client.channel_id.is_empty() => {
                match tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    pub_client.verify_channel(),
                )
                .await
                {
                    Ok(Ok(info)) => html_escape(&format!("正常 ({})", info.title)),
                    Ok(Err(e)) => {
                        let safe = redact_secrets(&e.to_string(), &self.secrets, false, Some(300));
                        html_escape(&format!("异常 ({safe})"))
                    }
                    Err(_) => "异常 (探测超时)".to_string(),
                }
            }
            _ => "未配置".to_string(),
        };

        let task_lines = if rows.is_empty() {
            "• 暂无任务".to_string()
        } else {
            rows.iter()
                .map(|(st, cnt)| format!("• {st}: {cnt}"))
                .collect::<Vec<_>>()
                .join("\n")
        };

        let multi_line = if self.multi_node_enabled {
            let nodes = self.db.list_nodes().unwrap_or_default();
            let now = unix_now();
            let online = nodes
                .iter()
                .filter(|n| {
                    n.enabled
                        && (n.id == "local"
                            || (n.last_heartbeat_at > 0.0 && (now - n.last_heartbeat_at) <= 90.0))
                })
                .count();
            format!(
                "🌐 多节点模式：已启用（在线 {online}/{}，每节点 1 本）\n",
                nodes.len()
            )
        } else {
            String::new()
        };

        let storage_line = if let Some(ref st) = self.storage {
            let info = st.status();
            match info.effective_backup {
                Some(b) => format!(
                    "🗄 存储库：双库共用（主：{} / 备：{}）\n",
                    info.effective_primary.display_name(),
                    b.display_name()
                ),
                None => format!(
                    "🗄 存储库：单库（{}）\n",
                    info.effective_primary.display_name()
                ),
            }
        } else {
            String::new()
        };

        Ok(format!(
            "🩺 <b>Hentai-Telegram 系统状态</b>\n\n\
             ⏱ 运行时长：{} 秒\n\
             ⚙️ Worker：{}（{:.0} 秒前）\n\
             {multi_line}\
             {storage_line}\
             💾 缓存磁盘：{disk_text}\n\
             📢 发布频道：{channel_status}\n\n\
             📊 <b>任务统计</b>：\n{task_lines}",
            self.started.elapsed().as_secs(),
            if heartbeat_age_secs < 30.0 {
                "正常"
            } else {
                "心跳延迟"
            },
            heartbeat_age_secs
        ))
    }

    pub fn nodes_summary(&self, actor: i64) -> Result<String, String> {
        self.users.require_admin(actor)?;
        let nodes = self.db.list_nodes().unwrap_or_default();
        let active_map = self.db.get_node_active_tasks().unwrap_or_default();
        let now = unix_now();

        let mut lines = vec![
            format!(
                "🌐 <b>下载节点列表</b>（多节点：{}）",
                if self.multi_node_enabled {
                    "已开启"
                } else {
                    "未开启"
                }
            ),
            "• 调度约束：每个节点同时仅下载 1 本漫画".to_string(),
            String::new(),
        ];
        if nodes.is_empty() {
            lines.push(
                "• 当前尚无已登记节点（可在 /panel 的「节点状态」中新增工作节点）".to_string(),
            );
            return Ok(lines.join("\n"));
        }

        for node in nodes {
            let stale = node.id != "local"
                && (node.last_heartbeat_at <= 0.0 || (now - node.last_heartbeat_at) > 90.0);
            let status = if !node.enabled {
                "DISABLED"
            } else if stale {
                "OFFLINE"
            } else if node.drain_requested {
                "DRAINING"
            } else {
                node.status.as_str()
            };
            let caps: Vec<String> = serde_json::from_str::<Value>(&node.capabilities)
                .ok()
                .and_then(|v| {
                    v.as_array().map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(String::from))
                            .collect()
                    })
                })
                .unwrap_or_default();
            let caps_str = if caps.is_empty() {
                "全部".to_string()
            } else {
                caps.join(", ")
            };
            lines.push(format!(
                "• <b>{}</b> (<code>{}</code>) — <code>{}</code> · 图源：{}",
                html_escape(&node.name),
                html_escape(&node.id),
                html_escape(status),
                html_escape(&caps_str)
            ));
            if let Some(cur) = active_map.get(&node.id) {
                lines.push(format!(
                    "  └ 正在下载：<code>{}</code> {}",
                    html_escape(&cur.source_id),
                    html_escape(&cur.title)
                ));
            }
        }
        Ok(lines.join("\n"))
    }
}

#[cfg(unix)]
pub fn read_disk_usage(path: &std::path::Path) -> Option<(u64, u64)> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    let fr = stat.f_frsize as u64;
    Some((
        (stat.f_bavail as u64).saturating_mul(fr),
        (stat.f_blocks as u64).saturating_mul(fr),
    ))
}

#[cfg(not(unix))]
pub fn read_disk_usage(_path: &std::path::Path) -> Option<(u64, u64)> {
    None
}
