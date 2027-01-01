use crate::commands::{configure_commands, configure_menu_buttons};
use crate::excel::build_library_excel;
use crate::presentation::{
    describe_batch_with_secrets, describe_manga, describe_task_with_secrets,
    format_library_summary, parse_command, tail_logs_html,
};
use chrono::Local;
use ht_core::reference::{
    gallery_host, gallery_name, looks_like_submission_reference, parse_batch_lines,
    resolve_submission_reference, FORCE_FLAGS,
};
use ht_core::security::{html_escape, redact_secrets, UserService};
use ht_core::{manga_display_id, JobError, GALLERY_SOURCES};
use ht_db::Db;
use ht_service::{Diagnostics, SelfUpdater, TaskService};
use ht_storage::{StorageConfigPatch, StorageTarget, SyncDirection};
use ht_tg_api::client::{TgCallbackQuery, TgMessage};
use ht_tg_api::{
    channel_post_link, ChannelPublisher, InlineKeyboardButton, InlineKeyboardMarkup, TgClient,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

pub const MAX_BATCH_ITEMS: usize = 100;
const BATCH_PROMPT_TTL_SECS: u64 = 600;

pub fn batch_cancel_markup(batch_id: &str) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup {
        inline_keyboard: vec![vec![InlineKeyboardButton::callback(
            "⏹ 取消本批剩余任务",
            format!("batch_cancel:{batch_id}"),
        )]],
    }
}

fn miniapp_button(url: &str, label: &str) -> Option<InlineKeyboardMarkup> {
    if url.trim().is_empty() {
        None
    } else {
        Some(InlineKeyboardMarkup {
            inline_keyboard: vec![vec![InlineKeyboardButton::web_app(label, url.trim())]],
        })
    }
}

fn format_channel_delete_line(deleted: usize, failed: usize, reason: Option<&str>) -> String {
    if failed > 0 {
        let r = reason.unwrap_or("请检查 /channel 删除权限或在频道手动清理");
        format!(
            "• <b>频道消息</b>：已删除 {deleted} 条（{failed} 条无法删除：{}）",
            html_escape(r)
        )
    } else {
        format!("• <b>频道消息</b>：已删除 {deleted} 条")
    }
}

#[derive(Clone)]
struct PendingBatch {
    force: bool,
    expires_at: Instant,
}

#[derive(Clone)]
pub struct BotRunner {
    pub tg: TgClient,
    pub db: Db,
    pub service: TaskService,
    pub diagnostics: Diagnostics,
    pub publisher: ChannelPublisher,
    pub updater: SelfUpdater,
    pub users: UserService,
    pub channel_id: String,
    pub miniapp_url: String,
    pub publish_delay: f64,
    pub heartbeat_age_fn: Arc<dyn Fn() -> f64 + Send + Sync>,
    bot_username: Arc<Mutex<Option<String>>>,
    pending_batch: Arc<Mutex<HashMap<(i64, i64), PendingBatch>>>,
    unauth_reply_at: Arc<Mutex<HashMap<i64, Instant>>>,
}

impl BotRunner {
    fn format_error(&self, err: impl std::fmt::Display, max_len: usize) -> String {
        redact_secrets(
            &err.to_string(),
            &self.diagnostics.secrets,
            false,
            Some(max_len),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tg: TgClient,
        db: Db,
        service: TaskService,
        diagnostics: Diagnostics,
        publisher: ChannelPublisher,
        updater: SelfUpdater,
        users: UserService,
        channel_id: String,
        miniapp_url: String,
        publish_delay: f64,
        heartbeat_age_fn: Arc<dyn Fn() -> f64 + Send + Sync>,
    ) -> Self {
        Self {
            tg,
            db,
            service,
            diagnostics,
            publisher,
            updater,
            users,
            channel_id,
            miniapp_url: miniapp_url.trim().to_string(),
            publish_delay,
            heartbeat_age_fn,
            bot_username: Arc::new(Mutex::new(None)),
            pending_batch: Arc::new(Mutex::new(HashMap::new())),
            unauth_reply_at: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub async fn run_polling(&self, cancel: CancellationToken) {
        configure_commands(&self.tg).await;
        configure_menu_buttons(&self.tg, self.users.admin_ids(), &self.miniapp_url).await;
        let mut offset = 0i64;
        let update_sem = Arc::new(tokio::sync::Semaphore::new(16));
        let fast_sem = Arc::new(tokio::sync::Semaphore::new(8));
        info!("bot_polling_started");

        while !cancel.is_cancelled() {
            let updates = tokio::select! {
                _ = cancel.cancelled() => break,
                res = self.tg.get_updates(offset, 25) => res,
            };
            match updates {
                Ok(list) => {
                    for u in list {
                        offset = offset.max(u.update_id + 1);
                        let is_fast = if let Some(ref msg) = u.message {
                            msg.text.as_deref().is_some_and(|t| {
                                let (cmd, _, _) = parse_command(t);
                                matches!(cmd.as_str(), "/cancel" | "/tasks" | "/status" | "/logs")
                            })
                        } else if let Some(ref cb) = u.callback_query {
                            cb.data.as_deref().is_some_and(|d| {
                                d.starts_with("cancel:")
                                    || d.starts_with("batch_cancel:")
                                    || d.starts_with("retry:")
                            })
                        } else {
                            false
                        };
                        let permit = if is_fast {
                            match fast_sem.clone().try_acquire_owned() {
                                Ok(p) => Some(p),
                                Err(_) => match update_sem.clone().try_acquire_owned() {
                                    Ok(p) => Some(p),
                                    Err(_) => {
                                        warn!("bot_fast_command_concurrency_saturated");
                                        continue;
                                    }
                                },
                            }
                        } else {
                            match tokio::select! {
                                _ = cancel.cancelled() => break,
                                p = update_sem.clone().acquire_owned() => p,
                            } {
                                Ok(p) => Some(p),
                                Err(_) => break,
                            }
                        };
                        let runner = self.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            if let Some(msg) = u.message {
                                runner.handle_message(msg).await;
                            } else if let Some(cb) = u.callback_query {
                                runner.handle_callback(cb).await;
                            }
                        });
                    }
                }
                Err(e) => {
                    let wait = e.retry_after.unwrap_or(3).min(30);
                    warn!(error = %e, wait = wait, "get_updates_failed");
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
                    }
                }
            }
        }
    }

    async fn check_recipient(&self, recipient: &str) -> bool {
        if recipient.is_empty() {
            return true;
        }
        let mut guard = self.bot_username.lock().await;
        if guard.is_none() {
            if let Ok(me) = self.tg.get_me().await {
                *guard = Some(me.username.unwrap_or_default());
            }
        }
        guard
            .as_deref()
            .map(|u| u.eq_ignore_ascii_case(recipient))
            .unwrap_or(false)
    }

    async fn pop_pending_batch(&self, chat_id: i64, user_id: i64) -> Option<PendingBatch> {
        let mut map = self.pending_batch.lock().await;
        let now = Instant::now();
        map.retain(|_, v| v.expires_at > now);
        map.remove(&(chat_id, user_id))
    }

    async fn send_html(
        &self,
        chat_id: i64,
        text: &str,
        markup: Option<&InlineKeyboardMarkup>,
    ) -> Option<i64> {
        self.tg
            .send_message(&json!(chat_id), text, Some("HTML"), markup, None, false)
            .await
            .ok()
            .map(|m| m.message_id)
    }

    async fn handle_callback(&self, cb: TgCallbackQuery) {
        let Some(msg) = cb.message else { return };
        if cb.from.is_bot || msg.chat.chat_type != "private" {
            return;
        }
        if !self.users.is_admin(cb.from.id) {
            let _ = self
                .tg
                .answer_callback_query(&cb.id, "⚠️ 仅管理员可用", true)
                .await;
            return;
        }
        let data = cb.data.unwrap_or_default();
        if let Some(tid) = data.strip_prefix("cancel:") {
            match self.service.cancel(tid, cb.from.id) {
                Ok(()) => {
                    let _ = self
                        .tg
                        .answer_callback_query(&cb.id, "已请求取消任务", true)
                        .await;
                }
                Err(e) => {
                    let _ = self
                        .tg
                        .answer_callback_query(
                            &cb.id,
                            &format!("取消失败: {}", self.format_error(&e, 150)),
                            true,
                        )
                        .await;
                }
            }
        } else if let Some(bid) = data.strip_prefix("batch_cancel:") {
            match self.service.cancel_batch(bid, cb.from.id) {
                Ok(n) if n > 0 => {
                    let _ = self
                        .tg
                        .answer_callback_query(
                            &cb.id,
                            &format!("已请求取消 {n} 个未完成任务"),
                            true,
                        )
                        .await;
                }
                Ok(_) => {
                    let _ = self
                        .tg
                        .answer_callback_query(&cb.id, "当前批次已无待取消任务", true)
                        .await;
                }
                Err(e) => {
                    let _ = self
                        .tg
                        .answer_callback_query(
                            &cb.id,
                            &format!("取消失败: {}", self.format_error(&e, 150)),
                            true,
                        )
                        .await;
                }
            }
        } else if let Some(tid) = data.strip_prefix("retry:") {
            match self.service.retry(tid, cb.from.id) {
                Ok(nt) => {
                    let _ = self
                        .tg
                        .answer_callback_query(&cb.id, "任务已重新入队", true)
                        .await;
                    self.send_html(
                        msg.chat.id,
                        &format!("🔄 任务已重新入队：<code>{}</code>", html_escape(&nt.id)),
                        None,
                    )
                    .await;
                }
                Err(e) => {
                    let _ = self
                        .tg
                        .answer_callback_query(
                            &cb.id,
                            &format!("重试失败: {}", self.format_error(&e, 150)),
                            true,
                        )
                        .await;
                }
            }
        }
    }

    async fn handle_message(&self, msg: TgMessage) {
        let Some(ref user) = msg.from else { return };
        if user.is_bot || msg.sender_chat.is_some() || msg.chat.chat_type != "private" {
            return;
        }
        let chat_id = msg.chat.id;
        let user_id = user.id;
        if !self.users.is_admin(user_id) {
            let should_reply = {
                let mut map = self.unauth_reply_at.lock().await;
                let now = Instant::now();
                map.retain(|_, ts| now.duration_since(*ts) < Duration::from_secs(60));
                if map.contains_key(&user_id) {
                    false
                } else {
                    if map.len() >= 1024 {
                        map.clear();
                    }
                    map.insert(user_id, now);
                    true
                }
            };
            if should_reply {
                self.send_html(
                    chat_id,
                    "⚠️ 抱歉，本机器人为私有频道管理机器人，仅管理员可用。",
                    None,
                )
                .await;
            }
            return;
        }
        let Some(ref text) = msg.text else { return };
        let (cmd, recipient, arg) = parse_command(text);
        if cmd.starts_with('/') && !self.check_recipient(&recipient).await {
            return;
        }
        if cmd.starts_with('/') && !matches!(cmd.as_str(), "/batch" | "/cancel") {
            self.pending_batch.lock().await.remove(&(chat_id, user_id));
        }

        match cmd.as_str() {
            "/start" | "/help" => self.cmd_start(chat_id).await,
            "/panel" | "/app" => self.cmd_panel(chat_id).await,
            "/check" => self.cmd_check(chat_id, user_id, &arg).await,
            "/channel" => self.cmd_channel(chat_id).await,
            "/status" => {
                let age = (self.heartbeat_age_fn)();
                let text = self
                    .diagnostics
                    .status(user_id, age)
                    .await
                    .unwrap_or_else(|e| html_escape(&e));
                self.send_html(chat_id, &text, None).await;
            }
            "/nodes" => {
                let text = self
                    .diagnostics
                    .nodes_summary(user_id)
                    .unwrap_or_else(|e| html_escape(&e));
                let m = miniapp_button(&self.miniapp_url, "🖥 在面板管理节点");
                self.send_html(chat_id, &text, m.as_ref()).await;
            }
            "/logs" => {
                let logs = self.diagnostics.recent_logs(user_id).unwrap_or_default();
                self.send_html(
                    chat_id,
                    &format!("<pre>{}</pre>", tail_logs_html(&logs)),
                    None,
                )
                .await;
            }
            "/storage" => self.cmd_storage(chat_id, user_id, &arg).await,
            "/sync" => self.cmd_sync(chat_id, user_id, &arg).await,
            "/pull" => self.cmd_pull(chat_id, user_id, &arg).await,
            "/backup" => self.cmd_backup(chat_id, user_id).await,
            "/restore" => self.cmd_restore(chat_id, user_id, &arg).await,
            "/update" => self.cmd_update(chat_id, &arg).await,
            "/tasks" => self.cmd_tasks(chat_id, user_id).await,
            "/cancel" => self.cmd_cancel(chat_id, user_id, &arg).await,
            "/retry" => self.cmd_retry(chat_id, user_id, &arg).await,
            "/rp" => self.cmd_rp(chat_id, user_id, &arg).await,
            "/del" | "/delete" | "/rm" => self.cmd_del(chat_id, user_id, &arg).await,
            "/list" => self.cmd_list(chat_id, user_id).await,
            "/delall" => self.cmd_delall(chat_id, user_id, &arg).await,
            "/batch" => self.cmd_batch(chat_id, user_id, &arg).await,
            "/jm" | "/download" => self.cmd_download(chat_id, user_id, &arg, None, "/jm").await,
            "/ex" => {
                self.cmd_download(chat_id, user_id, &arg, Some("exhentai"), "/ex")
                    .await
            }
            "/eh" => {
                self.cmd_download(chat_id, user_id, &arg, Some("ehentai"), "/eh")
                    .await
            }
            "/nh" | "/nhentai" => {
                self.cmd_download(chat_id, user_id, &arg, Some("nhentai"), "/nh")
                    .await
            }
            _ if !cmd.starts_with('/') => self.handle_plain_text(chat_id, user_id, text).await,
            _ => {}
        }
    }

    async fn cmd_start(&self, chat_id: i64) {
        let text = "🤖 <b>Hentai-Telegram 频道搬运机器人</b>\n\n\
            本机器人负责将 JMComic、ExHentai、E-Hentai 和 nHentai 漫画抓取并转存至 <b>Telegraph (Instant View)</b>，最后自动发布到指定的 Telegram 频道。\n\n\
            📌 <b>常用指令</b>：\n\
            • <code>/check &lt;ID或链接&gt;</code>：检查漫画信息\n\
            • <code>/jm &lt;ID或链接&gt;</code>：抓取 JMComic 漫画\n\
            • <code>/ex &lt;画廊链接&gt;</code>：抓取 ExHentai 画廊\n\
            • <code>/eh &lt;画廊链接&gt;</code>：抓取 E-Hentai 画廊\n\
            • <code>/nh &lt;ID或画廊链接&gt;</code>：抓取 nHentai 画廊\n\
            • <code>/batch</code>：批量下载（每行一个 ID 或链接）\n\
            • <code>/panel</code>：打开 Mini App 管理面板\n\
            • <code>/rp &lt;ID或链接&gt;</code>：重新生成 Telegraph 页面\n\
            • <code>/del &lt;ID或链接&gt;</code>：删除指定漫画\n\
            • <code>/tasks</code> / <code>/cancel</code> / <code>/retry</code>\n\
            • <code>/channel</code> / <code>/status</code> / <code>/nodes</code> / <code>/logs</code>\n\
            • <code>/storage</code> / <code>/sync</code> / <code>/pull</code> / <code>/backup</code> / <code>/restore</code> / <code>/update</code>\n\
            • <code>/list</code> / <code>/delall</code>\n\n\
            💡 <b>提示</b>：私聊直接发送漫画 ID 或链接（支持多行批量粘贴）即可自动入队！";
        let m = miniapp_button(&self.miniapp_url, "🖥 打开管理面板");
        self.send_html(chat_id, text, m.as_ref()).await;
    }

    async fn cmd_panel(&self, chat_id: i64) {
        if self.miniapp_url.is_empty() {
            self.send_html(
                chat_id,
                "⚙️ <b>Mini App 管理面板尚未启用</b>\n\n请在 <code>.env</code> 中配置 <code>MINIAPP_ENABLED=true</code> 和 <code>MINIAPP_PUBLIC_URL=https://你的公网域名</code> 后重启。",
                None,
            ).await;
            return;
        }
        let m = miniapp_button(&self.miniapp_url, "🖥 打开管理面板");
        self.send_html(
            chat_id,
            "🖥 <b>Hentai-Telegram 管理面板</b>\n点击下方按钮打开四页控制台（总览 / 批量下载 / 节点状态 / 漫画管理）。",
            m.as_ref(),
        ).await;
    }

    async fn cmd_check(&self, chat_id: i64, user_id: i64, arg: &str) {
        if arg.trim().is_empty() {
            self.send_html(
                chat_id,
                "请输入漫画 ID 或链接，例如：<code>/check 123456</code>",
                None,
            )
            .await;
            return;
        }
        let Some(mid) = self
            .send_html(chat_id, "⏳ 正在检查漫画信息...", None)
            .await
        else {
            return;
        };
        let text = match self.service.check(arg.trim(), user_id).await {
            Ok(m) => describe_manga(&m),
            Err(e) => format!(
                "❌ <b>检查失败</b>\n{}",
                html_escape(&self.format_error(&e, 500))
            ),
        };
        let _ = self
            .tg
            .edit_message_text(chat_id, mid, &text, Some("HTML"), None)
            .await;
    }

    async fn cmd_channel(&self, chat_id: i64) {
        let Some(mid) = self
            .send_html(chat_id, "⏳ 正在检查目标频道状态与权限...", None)
            .await
        else {
            return;
        };
        let text = match self.publisher.verify_channel().await {
            Ok(info) => {
                let del_perm = if info.can_delete_messages {
                    "已具备管理员删帖权限"
                } else {
                    "⚠️ 缺少『删除消息』(can_delete_messages) 权限"
                };
                format!(
                    "✅ <b>频道检查正常</b>\n\n• 频道名称：{}\n• 频道 ID：<code>{}</code>\n• 用户名：@{}\n• 发布权限：已具备管理员发帖权限\n• 删帖权限：{del_perm}",
                    html_escape(&info.title),
                    info.id,
                    if info.username.is_empty() {
                        "私有频道".to_string()
                    } else {
                        html_escape(&info.username)
                    }
                )
            }
            Err(e) => format!(
                "❌ <b>频道检查失败</b>\n\n原因：{}",
                html_escape(&self.format_error(&e, 400))
            ),
        };
        let _ = self
            .tg
            .edit_message_text(chat_id, mid, &text, Some("HTML"), None)
            .await;
    }

    async fn cmd_storage(&self, chat_id: i64, user_id: i64, arg: &str) {
        if let Err(e) = self.users.require_admin(user_id) {
            self.send_html(chat_id, &format!("❌ {}", html_escape(&e)), None)
                .await;
            return;
        }
        let tokens: Vec<String> = arg
            .split_whitespace()
            .map(|s| s.to_ascii_lowercase())
            .collect();
        if tokens.len() >= 2 {
            let mut patch = StorageConfigPatch::default();
            let parse_toggle = |v: &str| -> Option<bool> {
                match v {
                    "on" | "true" | "1" | "enable" | "yes" | "开" | "开启" => Some(true),
                    "off" | "false" | "0" | "disable" | "no" | "关" | "关闭" => Some(false),
                    _ => None,
                }
            };
            match tokens[0].as_str() {
                "primary" | "main" | "主" => {
                    patch.primary = Some(tokens[1].clone());
                }
                "local" | "本地" => match parse_toggle(&tokens[1]) {
                    Some(v) => patch.local_enabled = Some(v),
                    None => {
                        self.send_html(chat_id, "用法：<code>/storage local on|off</code>", None)
                            .await;
                        return;
                    }
                },
                "cloud" | "s3" | "r2" | "云端" => match parse_toggle(&tokens[1]) {
                    Some(v) => patch.cloud_enabled = Some(v),
                    None => {
                        self.send_html(chat_id, "用法：<code>/storage cloud on|off</code>", None)
                            .await;
                        return;
                    }
                },
                "backup" | "备份" => match parse_toggle(&tokens[1]) {
                    Some(v) => patch.backup_enabled = Some(v),
                    None => {
                        self.send_html(chat_id, "用法：<code>/storage backup on|off</code>", None)
                            .await;
                        return;
                    }
                },
                "media" | "图片备份" => match parse_toggle(&tokens[1]) {
                    Some(v) => patch.backup_media = Some(v),
                    None => {
                        self.send_html(chat_id, "用法：<code>/storage media on|off</code>", None)
                            .await;
                        return;
                    }
                },
                _ => {
                    self.send_html(
                        chat_id,
                        "用法：\n• <code>/storage</code> 查看当前多库配置\n• <code>/storage primary local|cloud</code> 设置主要使用对象\n• <code>/storage local on|off</code> 启停本地存储\n• <code>/storage cloud on|off</code> 启停云端对象存储\n• <code>/storage backup on|off</code> 启停备用库元数据备份\n• <code>/storage media on|off</code> 启停备用库图片备份",
                        None,
                    )
                    .await;
                    return;
                }
            }
            if let Err(e) = self
                .service
                .syncer
                .storage()
                .update_config(patch, Some(&self.db))
            {
                self.send_html(
                    chat_id,
                    &format!(
                        "❌ <b>修改存储配置失败</b>\n原因：{}",
                        html_escape(&self.format_error(&e, 300))
                    ),
                    None,
                )
                .await;
                return;
            }
        }

        let storage_for_status = self.service.syncer.storage().clone();
        let st = match tokio::task::spawn_blocking(move || storage_for_status.status()).await {
            Ok(s) => s,
            Err(e) => {
                self.send_html(
                    chat_id,
                    &format!("❌ 读取存储状态失败：{}", html_escape(&self.format_error(&e, 200))),
                    None,
                )
                .await;
                return;
            }
        };
        let mode_label = match st.mode.as_str() {
            "dual" => "双库共用（主备自动备份）",
            "cloud" => "仅云端对象存储",
            _ => "仅本地存储",
        };
        let backup_label = st
            .effective_backup
            .map(|b| b.display_name())
            .unwrap_or("无（未开启或仅启用单库）");
        let local_bak = st
            .local
            .as_ref()
            .map(|l| {
                if l.backup_exists {
                    format!("已生成（{} 字节）", l.backup_size_bytes.unwrap_or(0))
                } else {
                    "尚未生成".to_string()
                }
            })
            .unwrap_or_else(|| "不可用".to_string());
        let local_url = st
            .local
            .as_ref()
            .map(|l| {
                if l.public_url.is_empty() {
                    "未配置（主用本地时图片将回退云端/Catbox URL）"
                } else {
                    l.public_url.as_str()
                }
            })
            .unwrap_or("不可用");
        let cloud_detail = if let Some(ref c) = st.cloud {
            format!(
                "已配置（Bucket: {} / {}）",
                html_escape(&c.bucket),
                html_escape(&c.region)
            )
        } else {
            "未配置环境变量".to_string()
        };

        let text = format!(
            "🗄 <b>多库共用与存储策略</b>\n\n\
             • <b>运行模式</b>：{mode_label}\n\
             • <b>主要使用对象</b>：{}\n\
             • <b>备用备份对象</b>：{backup_label}\n\
             • <b>元数据备份至备用库</b>：{}\n\
             • <b>图片同步备份至备用库</b>：{}\n\n\
             <b>本地存储</b>：{}\n\
             • 备份状态：{local_bak}\n\
             • 公网图片地址：<code>{}</code>\n\n\
             <b>云端对象存储</b>：{}\n\
             • 存储桶：{cloud_detail}\n\n\
             <b>切换指令</b>：\n\
             • <code>/storage primary local</code> 或 <code>cloud</code>\n\
             • <code>/storage local on|off</code> / <code>cloud on|off</code>\n\
             • <code>/storage backup on|off</code> / <code>media on|off</code>",
            st.effective_primary.display_name(),
            if st.config.backup_enabled {
                "开启"
            } else {
                "关闭"
            },
            if st.config.backup_media {
                "开启"
            } else {
                "关闭"
            },
            if st.config.local_enabled {
                "已启用"
            } else {
                "已禁用"
            },
            html_escape(local_url),
            if st.config.cloud_enabled {
                "已启用"
            } else {
                "已禁用"
            },
        );
        self.send_html(chat_id, &text, None).await;
    }

    async fn cmd_sync(&self, chat_id: i64, user_id: i64, arg: &str) {
        let mut include_media = true;
        let mut direction = SyncDirection::PrimaryToBackup;
        for raw in arg.split_whitespace() {
            let t = raw.to_ascii_lowercase();
            match t.as_str() {
                "meta" | "metadata" | "json" | "元数据" => include_media = false,
                "media" | "all" | "full" => include_media = true,
                _ => match SyncDirection::parse_alias(&t) {
                    Ok(dir) => direction = dir,
                    Err(_) => {
                        self.send_html(
                            chat_id,
                            &format!(
                                "⚠️ 无法识别的同步参数：<code>{}</code>\n用法：<code>/sync [meta|media|all] [primary|bi|l2c|c2l]</code>",
                                html_escape(raw)
                            ),
                            None,
                        )
                        .await;
                        return;
                    }
                },
            }
        }
        let Some(mid) = self
            .send_html(
                chat_id,
                "⏳ 正在一键同步漫画库（元数据与图片文件）...",
                None,
            )
            .await
        else {
            return;
        };
        let text = match self
            .service
            .sync_library_full(user_id, include_media, direction, |_| {})
            .await
        {
            Ok(v) => {
                let mut lines = vec![format!(
                    "{} <b>一键同步漫画库完成</b>（{} ms）\n",
                    if v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false) {
                        "✅"
                    } else {
                        "⚠️"
                    },
                    v.get("elapsed_ms").and_then(|x| x.as_u64()).unwrap_or(0)
                )];
                if let Some(meta) = v.get("metadata") {
                    lines.push(format!(
                        "• <b>漫画元数据</b>：{} 本",
                        meta.get("manga_count")
                            .and_then(|x| x.as_u64())
                            .unwrap_or(0)
                    ));
                    if let Some(arr) = meta.get("results").and_then(|x| x.as_array()) {
                        for item in arr {
                            let target = match item.get("target").and_then(|x| x.as_str()) {
                                Some("cloud") => "云端对象存储",
                                _ => "本地存储",
                            };
                            let role =
                                if item.get("role").and_then(|x| x.as_str()) == Some("primary") {
                                    "主用"
                                } else {
                                    "备用"
                                };
                            let ok = item.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
                            if ok {
                                lines.push(format!("  └ {target}（{role}）：✅ 成功"));
                            } else {
                                let err = item.get("error").and_then(|x| x.as_str()).unwrap_or("未知错误");
                                lines.push(format!(
                                    "  └ {target}（{role}）：❌ {}",
                                    html_escape(&self.format_error(err, 200))
                                ));
                            }
                        }
                    }
                }
                if let Some(media) = v.get("media").filter(|m| !m.is_null()) {
                    if let Some(reason) = media.get("skipped_reason").and_then(|x| x.as_str()) {
                        lines.push(format!(
                            "• <b>图片同步</b>：已跳过（{}）",
                            html_escape(reason)
                        ));
                    } else {
                        let up = media
                            .get("copied_to_cloud")
                            .and_then(|x| x.as_u64())
                            .unwrap_or(0);
                        let down = media
                            .get("copied_to_local")
                            .and_then(|x| x.as_u64())
                            .unwrap_or(0);
                        let skipped = media
                            .get("skipped_existing")
                            .and_then(|x| x.as_u64())
                            .unwrap_or(0);
                        let failed = media
                            .get("failed_count")
                            .and_then(|x| x.as_u64())
                            .unwrap_or(0);
                        let dir_label = match media.get("direction").and_then(|x| x.as_str()) {
                            Some("local_to_cloud") => "本地 → 云端",
                            Some("cloud_to_local") => "云端 → 本地",
                            Some("bidirectional") => "双向补齐",
                            _ => "主用 → 备用",
                        };
                        lines.push(format!(
                            "• <b>图片同步</b>（{dir_label}）：上传 {up} / 拉取 {down} / 已有跳过 {skipped} / 失败 {failed}"
                        ));
                        if media.get("truncated").and_then(|x| x.as_bool()).unwrap_or(false) {
                            lines.push("• <b>提示</b>：对象数量已达单次扫描上限，结果可能被截断".to_string());
                        }
                        if let Some(errs) = media.get("errors").and_then(|x| x.as_array()) {
                            for sample in errs.iter().filter_map(|x| x.as_str()).take(3) {
                                lines.push(format!(
                                    "  └ <code>{}</code>",
                                    html_escape(&self.format_error(sample, 200))
                                ));
                            }
                        }
                    }
                }
                lines.join("\n")
            }
            Err(e) => format!(
                "❌ <b>同步失败</b>\n原因：{}",
                html_escape(&self.format_error(&e, 400))
            ),
        };
        let _ = self
            .tg
            .edit_message_text(chat_id, mid, &text, Some("HTML"), None)
            .await;
    }

    async fn cmd_pull(&self, chat_id: i64, user_id: i64, arg: &str) {
        let mut overwrite = false;
        let mut restore_db = false;
        let mut include_backup = true;
        for raw in arg.split_whitespace() {
            let t = raw.to_ascii_lowercase();
            if matches!(t.as_str(), "overwrite" | "force" | "-f" | "--force") || raw == "覆盖" {
                overwrite = true;
            } else if matches!(t.as_str(), "restore" | "db" | "import") || raw == "导入" {
                restore_db = true;
            } else if matches!(t.as_str(), "nobackup" | "media-only" | "only-media") {
                include_backup = false;
            } else {
                self.send_html(
                    chat_id,
                    &format!(
                        "⚠️ 无法识别的拉取参数：<code>{}</code>\n用法：<code>/pull [overwrite] [restore] [nobackup]</code>",
                        html_escape(raw)
                    ),
                    None,
                )
                .await;
                return;
            }
        }
        let Some(mid) = self
            .send_html(chat_id, "⏳ 正在从云端存储拉取全部漫画文件到本地...", None)
            .await
        else {
            return;
        };
        let text = match self
            .service
            .pull_all_from_cloud(user_id, overwrite, include_backup, restore_db, |_| {})
            .await
        {
            Ok(v) => {
                let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
                let scanned = v.get("scanned_cloud").and_then(|x| x.as_u64()).unwrap_or(0);
                let downloaded = v
                    .get("downloaded_files")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0);
                let overwritten = v
                    .get("overwritten_files")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0);
                let skipped = v
                    .get("skipped_existing")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0);
                let failed = v.get("failed_count").and_then(|x| x.as_u64()).unwrap_or(0);
                let bytes = v
                    .get("bytes_transferred")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0);
                let elapsed = v.get("elapsed_ms").and_then(|x| x.as_u64()).unwrap_or(0);
                let mut lines = vec![format!(
                    "{} <b>云端漫画文件拉取完成</b>（{elapsed} ms）\n",
                    if ok { "✅" } else { "⚠️" }
                )];
                lines.push(format!("• <b>扫描云端对象</b>：{scanned} 个"));
                lines.push(format!(
                    "• <b>下载到本地</b>：{downloaded} 个（其中覆盖 {overwritten} 个）"
                ));
                lines.push(format!(
                    "• <b>已有跳过</b>：{skipped} 个 · <b>失败</b>：{failed} 个"
                ));
                lines.push(format!(
                    "• <b>传输体积</b>：{:.2} MB",
                    bytes as f64 / (1024.0 * 1024.0)
                ));
                if v.get("backup_pulled")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false)
                {
                    lines.push(
                        "• <b>元数据备份</b>：已同步至本地 <code>_backup/library.json</code>"
                            .to_string(),
                    );
                }
                if let Some(imp) = v.get("db_imported_manga").and_then(|x| x.as_i64()) {
                    let sk = v
                        .get("db_skipped_manga")
                        .and_then(|x| x.as_i64())
                        .unwrap_or(0);
                    lines.push(format!(
                        "• <b>数据库导入</b>：导入 {imp} 本（跳过 {sk} 本）"
                    ));
                }
                if v.get("truncated").and_then(|x| x.as_bool()).unwrap_or(false) {
                    lines.push("• <b>提示</b>：云端对象数量已达单次扫描上限，结果可能被截断".to_string());
                }
                if let Some(errs) = v.get("errors").and_then(|x| x.as_array()) {
                    for sample in errs.iter().filter_map(|x| x.as_str()).take(3) {
                        lines.push(format!(
                            "  └ <code>{}</code>",
                            html_escape(&self.format_error(sample, 200))
                        ));
                    }
                }
                lines.join("\n")
            }
            Err(e) => format!(
                "❌ <b>拉取失败</b>\n原因：{}",
                html_escape(&self.format_error(&e, 400))
            ),
        };
        let _ = self
            .tg
            .edit_message_text(chat_id, mid, &text, Some("HTML"), None)
            .await;
    }

    async fn cmd_backup(&self, chat_id: i64, user_id: i64) {
        let Some(mid) = self
            .send_html(
                chat_id,
                "⏳ 正在将当前所有漫画信息备份到已启用的存储库...",
                None,
            )
            .await
        else {
            return;
        };
        let text = match self.service.backup_library(user_id).await {
            Ok(v) => {
                let mut lines = vec![
                    "✅ <b>漫画库备份完成</b>\n".to_string(),
                    format!("• <b>漫画数量</b>：{} 本", v["manga_count"]),
                ];
                if let Some(arr) = v.get("results").and_then(|x| x.as_array()) {
                    for item in arr {
                        let target = match item.get("target").and_then(|x| x.as_str()) {
                            Some("cloud") => "云端对象存储 (S3/R2)",
                            _ => "本地存储",
                        };
                        let role = if item.get("role").and_then(|x| x.as_str()) == Some("primary") {
                            "主用"
                        } else {
                            "备用备份"
                        };
                        let ok = item.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
                        if ok {
                            let loc = item.get("location").and_then(|x| x.as_str()).unwrap_or("");
                            lines.push(format!(
                                "• <b>{target}（{role}）</b>：✅ <code>{}</code>",
                                html_escape(loc)
                            ));
                        } else {
                            let err = item.get("error").and_then(|x| x.as_str()).unwrap_or("失败");
                            lines.push(format!(
                                "• <b>{target}（{role}）</b>：❌ {}",
                                html_escape(&self.format_error(err, 200))
                            ));
                        }
                    }
                }
                lines.join("\n")
            }
            Err(e) => format!(
                "❌ <b>备份失败</b>\n原因：{}",
                html_escape(&self.format_error(&e, 400))
            ),
        };
        let _ = self
            .tg
            .edit_message_text(chat_id, mid, &text, Some("HTML"), None)
            .await;
    }

    async fn cmd_restore(&self, chat_id: i64, user_id: i64, arg: &str) {
        let mut overwrite = false;
        let mut preferred: Option<StorageTarget> = None;
        for raw in arg.split_whitespace() {
            let t = raw.to_ascii_lowercase();
            if matches!(t.as_str(), "overwrite" | "force" | "-f" | "--force") || raw == "覆盖" {
                overwrite = true;
            } else if preferred.is_none() {
                match StorageTarget::parse_alias(&t) {
                    Ok(target) => preferred = Some(target),
                    Err(_) => {
                        self.send_html(
                            chat_id,
                            &format!(
                                "⚠️ 无法识别的恢复参数：<code>{}</code>\n用法：<code>/restore [local|cloud] [overwrite]</code>",
                                html_escape(raw)
                            ),
                            None,
                        )
                        .await;
                        return;
                    }
                }
            } else {
                self.send_html(
                    chat_id,
                    &format!(
                        "⚠️ 多余的恢复参数：<code>{}</code>\n用法：<code>/restore [local|cloud] [overwrite]</code>",
                        html_escape(raw)
                    ),
                    None,
                )
                .await;
                return;
            }
        }
        let Some(mid) = self
            .send_html(
                chat_id,
                "⏳ 正在拉取并恢复漫画库信息（优先主用，备用自动兜底）...",
                None,
            )
            .await
        else {
            return;
        };
        let text = match self
            .service
            .restore_library(user_id, overwrite, preferred)
            .await
        {
            Ok(v) => {
                let src = match v.get("source_target").and_then(|x| x.as_str()) {
                    Some("local") => "本地存储",
                    Some("cloud") => "云端对象存储 (S3/R2)",
                    _ => "存储库",
                };
                let fallback_note = if v
                    .get("fallback_used")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false)
                {
                    "（主用不可用，已自动从备用库恢复）"
                } else {
                    ""
                };
                format!(
                    "✅ <b>漫画库恢复完成</b>\n\n• <b>恢复来源</b>：{src}{fallback_note}\n• <b>备份总计</b>：{} 本\n• <b>本次恢复</b>：{} 本（{} 话 / {} 条任务）\n• <b>已存在跳过</b>：{} 本\n• <b>来源路径</b>：<code>{}</code>",
                    v["manga_count"],
                    v["imported_manga"],
                    v["imported_chapters"],
                    v["imported_tasks"],
                    v["skipped_manga"],
                    html_escape(v["key"].as_str().unwrap_or(""))
                )
            }
            Err(e) => format!(
                "❌ <b>恢复失败</b>\n原因：{}",
                html_escape(&self.format_error(&e, 400))
            ),
        };
        let _ = self
            .tg
            .edit_message_text(chat_id, mid, &text, Some("HTML"), None)
            .await;
    }

    async fn cmd_update(&self, chat_id: i64, arg: &str) {
        let force = arg
            .split_whitespace()
            .any(|t| FORCE_FLAGS.contains(&t.to_ascii_lowercase().as_str()) || t == "强制");
        let Some(mid) = self.send_html(chat_id, "⏳ 正在检查更新...", None).await else {
            return;
        };
        let res = self
            .updater
            .run_update(chat_id, Some(mid), force, |_msg| {})
            .await;
        let text = match res {
            Ok(v) => match v.get("mode").and_then(|m| m.as_str()).unwrap_or("") {
                "command" => {
                    let out = redact_secrets(
                        v["output"].as_str().unwrap_or(""),
                        &self.diagnostics.secrets,
                        false,
                        None,
                    );
                    format!(
                        "✅ <b>更新命令执行完成</b>\n<pre>{}</pre>",
                        tail_logs_html(&out)
                    )
                }
                "host_trigger" => {
                    let rev: String = v["new_commit"]
                        .as_str()
                        .unwrap_or("最新")
                        .chars()
                        .take(7)
                        .collect();
                    format!(
                        "✅ <b>宿主机更新完成</b>\n• 目标版本：<code>{}</code>",
                        html_escape(&rev)
                    )
                }
                _ => {
                    let rev: String = v["new_commit"]
                        .as_str()
                        .unwrap_or("unknown")
                        .chars()
                        .take(7)
                        .collect();
                    format!(
                        "✅ <b>当前已是最新版本</b>\n• 当前提交：<code>{}</code>",
                        html_escape(&rev)
                    )
                }
            },
            Err(e) => format!(
                "❌ <b>更新失败</b>\n原因：{}",
                html_escape(&self.format_error(&e, 1500))
            ),
        };
        let _ = self
            .tg
            .edit_message_text(chat_id, mid, &text, Some("HTML"), None)
            .await;
    }

    async fn cmd_tasks(&self, chat_id: i64, user_id: i64) {
        let tasks = self
            .service
            .list_tasks(user_id, 10, true)
            .unwrap_or_default();
        if tasks.is_empty() {
            let m = miniapp_button(&self.miniapp_url, "🖥 打开管理面板");
            self.send_html(
                chat_id,
                "☕ 当前暂无正在运行或排队的任务。\n发送 <code>/jm &lt;ID&gt;</code> 开始下载！",
                m.as_ref(),
            )
            .await;
            return;
        }
        let header = format!("📋 <b>当前活动任务 ({})</b>\n", tasks.len());
        let mut body = header;
        let mut used_u16 = ht_core::security::utf16_len(&body);
        let mut omitted = 0usize;
        let mut buttons = Vec::new();
        for t in tasks {
            let sid = manga_display_id(
                t.source.as_deref().unwrap_or("jmcomic"),
                t.jm_id.as_deref().unwrap_or(""),
            );
            let node_tag = t
                .assigned_node_name
                .as_deref()
                .or(t.assigned_node_id.as_deref())
                .map(|n| {
                    let ns: String = n.chars().take(48).collect();
                    format!(" | 节点: {}", html_escape(&ns))
                })
                .unwrap_or_default();
            let short_id: String = t.id.chars().take(8).collect();
            let mut entry = format!(
                "\n• <code>{short_id}</code> | {} | {}{node_tag}",
                html_escape(&sid),
                t.status
            );
            if !t.progress.is_empty() {
                let p_short: String = t.progress.chars().take(120).collect();
                entry.push_str(&format!("\n  └ <i>{}</i>", html_escape(&p_short)));
            }
            if let Some(ref err) = t.error {
                if !err.is_empty() {
                    let e_short = self.format_error(err, 120);
                    entry.push_str(&format!("\n  └ <code>{}</code>", html_escape(&e_short)));
                }
            }
            let entry_u16 = ht_core::security::utf16_len(&entry);
            if used_u16 + entry_u16 > 3800 {
                omitted += 1;
                continue;
            }
            body.push_str(&entry);
            used_u16 += entry_u16;
            buttons.push(vec![InlineKeyboardButton::callback(
                format!("⏹ 取消 {short_id}"),
                format!("cancel:{}", t.id),
            )]);
        }
        if omitted > 0 {
            body.push_str(&format!("\n\n…另有 {omitted} 个任务未展开，请打开管理面板查看全部"));
        }
        if !self.miniapp_url.is_empty() {
            buttons.push(vec![InlineKeyboardButton::web_app(
                "🖥 打开管理面板",
                &self.miniapp_url,
            )]);
        }
        let markup = InlineKeyboardMarkup {
            inline_keyboard: buttons,
        };
        self.send_html(chat_id, &body, Some(&markup))
            .await;
    }

    async fn cmd_cancel(&self, chat_id: i64, user_id: i64, arg: &str) {
        let pending = self.pop_pending_batch(chat_id, user_id).await;
        if arg.trim().is_empty() {
            if pending.is_some() {
                self.send_html(chat_id, "✅ 已退出批量下载输入模式。", None)
                    .await;
            } else {
                self.send_html(
                    chat_id,
                    "请输入任务 ID，例如：<code>/cancel 12345678</code>",
                    None,
                )
                .await;
            }
            return;
        }
        let text = match self.service.cancel(arg.trim(), user_id) {
            Ok(()) => format!(
                "⏳ 已提交取消请求：<code>{}</code>",
                html_escape(arg.trim())
            ),
            Err(e) => format!("❌ 取消失败: {}", html_escape(&self.format_error(&e, 300))),
        };
        self.send_html(chat_id, &text, None).await;
    }

    async fn cmd_retry(&self, chat_id: i64, user_id: i64, arg: &str) {
        if arg.trim().is_empty() {
            self.send_html(
                chat_id,
                "请输入任务 ID，例如：<code>/retry 12345678</code>",
                None,
            )
            .await;
            return;
        }
        let text = match self.service.retry(arg.trim(), user_id) {
            Ok(nt) => format!("🔄 任务已重新入队：<code>{}</code>", html_escape(&nt.id)),
            Err(e) => format!("❌ 重试失败: {}", html_escape(&self.format_error(&e, 300))),
        };
        self.send_html(chat_id, &text, None).await;
    }

    async fn cmd_rp(&self, chat_id: i64, user_id: i64, arg: &str) {
        if arg.trim().is_empty() {
            self.send_html(
                chat_id,
                &format!(
                    "请输入要重新生成 Telegraph 页面的漫画 ID 或链接，例如：<code>/rp 123456</code>\n将等待 {:.0}s 后重新发布到频道。",
                    self.publish_delay
                ),
                None,
            ).await;
            return;
        }
        let Some(mid) = self
            .send_html(
                chat_id,
                &format!(
                    "⏳ 正在准备重新生成 <code>{}</code> 的 Telegraph 页面...",
                    html_escape(arg.trim())
                ),
                None,
            )
            .await
        else {
            return;
        };
        let text = match self
            .service
            .republish_telegraph(
                arg.trim(),
                user_id,
                &self.publisher,
                self.publish_delay,
                Some(chat_id),
                |_| {},
            )
            .await
        {
            Ok(res) => {
                let disp = manga_display_id(&res.source, &res.source_id);
                let mut lines = vec![
                    "✅ <b>Telegraph 页面已重新生成并发布</b>\n".to_string(),
                    format!("• <b>目标名称</b>：{}", html_escape(&res.title)),
                    format!("• <b>漫画 ID</b>：<code>{}</code>", html_escape(&disp)),
                    format!("• <b>新生成页面</b>：{} 篇", res.new_telegraph_count),
                    format!(
                        r#"• <b>阅读链接</b>：<a href="{}">点击预览</a>"#,
                        html_escape(&res.new_preview_url)
                    ),
                ];
                if !self.channel_id.is_empty() {
                    let link = channel_post_link(&self.channel_id, res.new_channel_message_id);
                    lines.push(format!(
                        r#"• <b>频道消息</b>：<a href="{}">查看新推文</a>"#,
                        html_escape(&link)
                    ));
                }
                if res.deleted_channel_msgs > 0 || res.failed_channel_msgs > 0 {
                    lines.push(
                        format_channel_delete_line(
                            res.deleted_channel_msgs,
                            res.failed_channel_msgs,
                            res.channel_delete_reason.as_deref(),
                        )
                        .replace("频道消息", "旧频道消息"),
                    );
                }
                if res.kept_old_telegraph {
                    lines.push(
                        "• <b>旧 Telegraph 页面</b>：因旧频道消息未能删除，已暂留防失效"
                            .to_string(),
                    );
                } else if res.deleted_telegraph_count > 0 {
                    lines.push(format!(
                        "• <b>旧 Telegraph 页面</b>：已清空 {} 篇",
                        res.deleted_telegraph_count
                    ));
                }
                lines.join("\n")
            }
            Err(e) => format!(
                "❌ <b>重新生成失败</b>\n原因：{}",
                html_escape(&self.format_error(&e, 400))
            ),
        };
        let _ = self
            .tg
            .edit_message_text(chat_id, mid, &text, Some("HTML"), None)
            .await;
    }

    async fn cmd_del(&self, chat_id: i64, user_id: i64, arg: &str) {
        if arg.trim().is_empty() {
            self.send_html(
                chat_id,
                "请输入要删除的漫画 ID 或链接，例如：<code>/del 123456</code>",
                None,
            )
            .await;
            return;
        }
        let Some(mid) = self
            .send_html(
                chat_id,
                &format!(
                    "⏳ 正在移除 <code>{}</code> 及其缓存、云端对象存储 (S3/R2)、Telegraph 页面与频道消息...",
                    html_escape(arg.trim())
                ),
                None,
            )
            .await
        else {
            return;
        };
        let text = match self
            .service
            .delete(arg.trim(), user_id, Some(&self.tg), &self.channel_id)
            .await
        {
            Ok(res) => {
                let id_line = if res.source_id == "Telegraph" {
                    "• <b>类型</b>：Telegraph 独立页面".to_string()
                } else {
                    format!(
                        "• <b>漫画 ID</b>：<code>{}</code>",
                        html_escape(&manga_display_id(&res.source, &res.source_id))
                    )
                };
                let mut lines = vec![
                    "🗑 <b>删除成功</b>\n".to_string(),
                    format!("• <b>目标名称</b>：{}", html_escape(&res.title)),
                    id_line,
                    format!(
                        "• <b>Telegraph 页面</b>：已清空删除 {} 篇",
                        res.deleted_telegraph_count
                    ),
                    format_channel_delete_line(
                        res.deleted_channel_msgs,
                        res.failed_channel_msgs,
                        res.channel_delete_reason.as_deref(),
                    ),
                    format!(
                        "• <b>云端对象存储 (S3/R2)</b>：已清理 {} 个文件",
                        res.deleted_r2_count
                    ),
                    format!(
                        "• <b>数据库记录</b>：已清理 {} 个章节 / {} 个任务",
                        res.deleted_chapters, res.deleted_tasks
                    ),
                ];
                if !res.found_in_db && res.source_id != "Telegraph" {
                    lines.push(
                        "\n<i>（提示：该漫画此前未在数据库中登记或已被清理）</i>".to_string(),
                    );
                }
                lines.join("\n")
            }
            Err(e) => format!(
                "❌ <b>删除失败</b>\n原因：{}",
                html_escape(&self.format_error(&e, 400))
            ),
        };
        let _ = self
            .tg
            .edit_message_text(chat_id, mid, &text, Some("HTML"), None)
            .await;
    }

    async fn cmd_list(&self, chat_id: i64, user_id: i64) {
        let svc = self.service.clone();
        let mangas = match tokio::task::spawn_blocking(move || svc.list_library(user_id)).await {
            Ok(Ok(m)) => m,
            Ok(Err(e)) => {
                self.send_html(
                    chat_id,
                    &format!(
                        "❌ <b>查询失败</b>\n{}",
                        html_escape(&self.format_error(&e, 300))
                    ),
                    None,
                )
                .await;
                return;
            }
            Err(e) => {
                self.send_html(
                    chat_id,
                    &format!("❌ <b>查询失败</b>\n{}", html_escape(&self.format_error(&e, 200))),
                    None,
                )
                .await;
                return;
            }
        };
        if mangas.is_empty() {
            self.send_html(chat_id, "📭 当前在库暂无任何漫画。", None)
                .await;
            return;
        }
        let ch_id = self.channel_id.clone();
        let caption = format_library_summary(&mangas);
        let bytes =
            match tokio::task::spawn_blocking(move || build_library_excel(&mangas, &ch_id)).await {
                Ok(Ok(b)) => b,
                _ => {
                    self.send_html(chat_id, "❌ <b>查询失败</b>\n生成导出表格失败。", None)
                        .await;
                    return;
                }
            };
        let filename = format!(
            "manga_library_{}.xlsx",
            Local::now().format("%Y%m%d_%H%M%S")
        );
        if let Err(e) = self
            .tg
            .send_document(chat_id, &filename, bytes, &caption, Some("HTML"))
            .await
        {
            warn!(error = %e, "cmd_list_send_document_failed");
            self.send_html(
                chat_id,
                &format!(
                    "❌ <b>发送导出表格失败</b>\n<code>{}</code>",
                    html_escape(&self.format_error(&e, 200))
                ),
                None,
            )
            .await;
        }
    }

    async fn cmd_delall(&self, chat_id: i64, user_id: i64, arg: &str) {
        let token = arg.trim().to_ascii_lowercase();
        if token != "confirm" && arg.trim() != "确认" {
            self.send_html(
                chat_id,
                "⚠️ <b>危险操作：清空漫画库</b>\n该操作将删除全部漫画记录、Telegraph 页面、频道消息及存储文件且无法恢复。\n如确认执行，请发送：<code>/delall confirm</code>",
                None,
            )
            .await;
            return;
        }
        let Some(mid) = self
            .send_html(
                chat_id,
                "⏳ 正在移除在库的所有漫画、缓存、云端对象存储 (S3/R2)、Telegraph 页面与频道消息...",
                None,
            )
            .await
        else {
            return;
        };
        let text = match self
            .service
            .delete_all(user_id, Some(&self.tg), &self.channel_id)
            .await
        {
            Ok(res) => {
                if res["deleted_manga_count"].as_u64().unwrap_or(0) == 0
                    && res["deleted_local_files"].as_u64().unwrap_or(0) == 0
                    && res["deleted_tasks"].as_u64().unwrap_or(0) == 0
                {
                    "📭 当前在库暂无任何可移除的内容。".to_string()
                } else {
                    format!(
                        "🗑 <b>全部内容已移除</b>\n\n• <b>移除漫画</b>：{} 本\n• <b>Telegraph 页面</b>：已清空删除 {} 篇\n{}\n• <b>云端对象存储 (S3/R2)</b>：已清理 {} 个文件\n• <b>本地缓存/临时文件</b>：已清理 {} 项\n• <b>数据库记录</b>：已清理 {} 个章节 / {} 个任务",
                        res["deleted_manga_count"],
                        res["deleted_telegraph_count"],
                        format_channel_delete_line(
                            res["deleted_channel_msgs"].as_u64().unwrap_or(0) as usize,
                            res["failed_channel_msgs"].as_u64().unwrap_or(0) as usize,
                            res["channel_delete_reason"].as_str(),
                        ),
                        res["deleted_r2_count"],
                        res["deleted_local_files"],
                        res["deleted_chapters"],
                        res["deleted_tasks"],
                    )
                }
            }
            Err(e) => format!(
                "❌ <b>全部删除失败</b>\n原因：{}",
                html_escape(&self.format_error(&e, 400))
            ),
        };
        let _ = self
            .tg
            .edit_message_text(chat_id, mid, &text, Some("HTML"), None)
            .await;
    }

    async fn cmd_batch(&self, chat_id: i64, user_id: i64, arg: &str) {
        self.pop_pending_batch(chat_id, user_id).await;
        let (items, force) = parse_batch_lines(arg);
        if items.is_empty() {
            self.pending_batch.lock().await.insert(
                (chat_id, user_id),
                PendingBatch {
                    force,
                    expires_at: Instant::now() + Duration::from_secs(BATCH_PROMPT_TTL_SECS),
                },
            );
            let note = if force {
                "\n⚡ 当前已开启 <b>强制重下 (force)</b> 模式。"
            } else {
                ""
            };
            self.send_html(
                chat_id,
                &format!("📦 <b>批量下载</b>\n\n请发送要下载的车牌号或链接，<b>每行一个</b>（支持 JM / EX / EH / NH 混用）。\n发送 <code>/cancel</code> 可退出批量输入模式。{note}"),
                None,
            ).await;
            return;
        }
        self.handle_batch(chat_id, user_id, items, force, None)
            .await;
    }

    async fn cmd_download(
        &self,
        chat_id: i64,
        user_id: i64,
        arg: &str,
        gallery_source: Option<&str>,
        cmd: &str,
    ) {
        let (items, force) = parse_batch_lines(arg);
        if items.is_empty() {
            let usage = match gallery_source {
                Some("nhentai") => {
                    format!("请输入 nHentai 画廊 ID 或链接，例如：<code>{cmd} 123456</code>")
                }
                Some(src) => format!(
                    "请输入 {} 画廊链接，例如：<code>{cmd} https://{}/g/123456/0123456789/</code>",
                    gallery_name(src).unwrap_or(src),
                    gallery_host(src).unwrap_or("")
                ),
                None => "请输入漫画 ID 或链接，例如：<code>/jm 123456</code>".to_string(),
            };
            self.send_html(chat_id, &usage, None).await;
            return;
        }
        if items.len() > 1 {
            self.handle_batch(chat_id, user_id, items, force, gallery_source)
                .await;
            return;
        }
        let (ref_str, item_force) = &items[0];
        self.handle_single(
            chat_id,
            user_id,
            ref_str,
            force || *item_force,
            gallery_source,
        )
        .await;
    }

    async fn handle_plain_text(&self, chat_id: i64, user_id: i64, text: &str) {
        let pending = self.pop_pending_batch(chat_id, user_id).await;
        let (items, batch_force) = parse_batch_lines(text);
        if let Some(pb) = pending {
            if items.is_empty() {
                self.send_html(
                    chat_id,
                    "❌ 未识别到漫画 ID 或链接。请重新发送 <code>/batch</code> 开始批量下载。",
                    None,
                )
                .await;
                return;
            }
            self.handle_batch(chat_id, user_id, items, batch_force || pb.force, None)
                .await;
            return;
        }
        if items.len() > 1 {
            if items
                .iter()
                .any(|(r, _)| looks_like_submission_reference(r))
            {
                self.handle_batch(chat_id, user_id, items, batch_force, None)
                    .await;
            }
            return;
        }
        let Some((ref_str, item_force)) = items.first() else {
            return;
        };
        let force = batch_force || *item_force;
        match resolve_submission_reference(ref_str, None, &self.service.domains) {
            Ok((src, _, canon)) if GALLERY_SOURCES.contains(&src.as_str()) => {
                self.handle_single(chat_id, user_id, &canon, force, Some(&src))
                    .await;
            }
            Ok(_) => {
                self.handle_single(chat_id, user_id, ref_str, force, None)
                    .await;
            }
            Err(_) if looks_like_submission_reference(ref_str) => {
                self.handle_single(chat_id, user_id, ref_str, force, None)
                    .await;
            }
            Err(_) => {}
        }
    }

    async fn handle_single(
        &self,
        chat_id: i64,
        user_id: i64,
        reference: &str,
        force: bool,
        gallery_source: Option<&str>,
    ) {
        let prompt = match gallery_source {
            Some(s) => format!("⏳ 正在查询 {} 画廊元数据...", gallery_name(s).unwrap_or(s)),
            None => format!(
                "⏳ 正在查询漫画 <code>{}</code> 元数据...",
                html_escape(reference.trim())
            ),
        };
        let Some(mid) = self.send_html(chat_id, &prompt, None).await else {
            return;
        };
        let res = match gallery_source {
            Some(src) => {
                self.service
                    .download_gallery(reference.trim(), src, user_id, chat_id, Some(mid), force)
                    .await
            }
            None => {
                self.service
                    .download(reference.trim(), user_id, chat_id, Some(mid), force)
                    .await
            }
        };
        match res {
            Ok(task) => {
                let text = describe_task_with_secrets(
                    &task,
                    &self.channel_id,
                    &self.diagnostics.secrets,
                );
                let markup = InlineKeyboardMarkup {
                    inline_keyboard: vec![vec![InlineKeyboardButton::callback(
                        "⏹ 取消下载",
                        format!("cancel:{}", task.id),
                    )]],
                };
                let _ = self
                    .tg
                    .edit_message_text(chat_id, mid, &text, Some("HTML"), Some(&markup))
                    .await;
            }
            Err(e) => {
                let text = format!(
                    "❌ <b>提交失败</b>\n{}",
                    html_escape(&self.format_error(&e, 400))
                );
                let _ = self
                    .tg
                    .edit_message_text(chat_id, mid, &text, Some("HTML"), None)
                    .await;
            }
        }
    }

    async fn handle_batch(
        &self,
        chat_id: i64,
        user_id: i64,
        items: Vec<(String, bool)>,
        force: bool,
        gallery_source: Option<&str>,
    ) {
        let total = items.len();
        if total > MAX_BATCH_ITEMS {
            self.send_html(
                chat_id,
                &format!("❌ <b>批量数量超出上限</b>\n单次最多支持 {MAX_BATCH_ITEMS} 条，当前共 {total} 条。"),
                None,
            ).await;
            return;
        }
        let Some(mid) = self
            .send_html(
                chat_id,
                &format!("⏳ 正在解析并批量提交 <b>{total}</b> 个任务 (0/{total})..."),
                None,
            )
            .await
        else {
            return;
        };

        let mut batch_items = Vec::with_capacity(total);
        let mut tasks_by_id = BTreeMap::new();
        let mut seen = std::collections::HashSet::new();
        let mut queued = std::collections::HashSet::new();
        let mut last_edit = Instant::now();

        for (i, (raw, item_force)) in items.iter().enumerate() {
            let eff_force = force || *item_force;
            match resolve_submission_reference(raw, gallery_source, &self.service.domains) {
                Err(e) => batch_items.push(json!({
                    "raw": raw.chars().take(120).collect::<String>(),
                    "source": gallery_source.unwrap_or(""),
                    "source_id": "", "title": "", "state": "failed",
                    "task_id": Value::Null, "reason": self.format_error(&e, 200),
                })),
                Ok((src, sid, canon)) => {
                    let key = (src.clone(), sid.clone());
                    if seen.contains(&key) && (queued.contains(&key) || !eff_force) {
                        batch_items.push(json!({
                            "raw": raw.chars().take(120).collect::<String>(),
                            "source": src, "source_id": sid, "title": "",
                            "state": "skipped", "task_id": Value::Null, "reason": "批内重复，已跳过",
                        }));
                    } else {
                        seen.insert(key.clone());
                        let sub = if GALLERY_SOURCES.contains(&src.as_str()) {
                            self.service
                                .download_gallery(&canon, &src, user_id, chat_id, None, eff_force)
                                .await
                        } else {
                            self.service
                                .download(&canon, user_id, chat_id, None, eff_force)
                                .await
                        };
                        match sub {
                            Ok(task) => {
                                let snap: Value = serde_json::from_str(&task.snapshot).unwrap_or_default();
                                queued.insert(key);
                                batch_items.push(json!({
                                    "raw": raw.chars().take(120).collect::<String>(),
                                    "source": snap.get("source").and_then(|v| v.as_str()).unwrap_or(&src),
                                    "source_id": snap.get("source_id").and_then(|v| v.as_str()).unwrap_or(&sid),
                                    "title": snap.get("title").and_then(|v| v.as_str()).unwrap_or("").chars().take(200).collect::<String>(),
                                    "state": "queued", "task_id": task.id, "reason": "",
                                }));
                                tasks_by_id.insert(task.id.clone(), task);
                            }
                            Err(JobError::SubmissionSkipped(msg)) => batch_items.push(json!({
                                "raw": raw.chars().take(120).collect::<String>(),
                                "source": src, "source_id": sid, "title": "",
                                "state": "skipped", "task_id": Value::Null, "reason": msg.chars().take(200).collect::<String>(),
                            })),
                            Err(e) => batch_items.push(json!({
                                "raw": raw.chars().take(120).collect::<String>(),
                                "source": src, "source_id": sid, "title": "",
                                "state": "failed", "task_id": Value::Null, "reason": self.format_error(&e, 200),
                            })),
                        }
                    }
                }
            }

            if i + 1 < total && last_edit.elapsed() >= Duration::from_millis(1500) {
                let q = batch_items
                    .iter()
                    .filter(|x| x["state"] == "queued")
                    .count();
                let s = batch_items
                    .iter()
                    .filter(|x| x["state"] == "skipped")
                    .count();
                let f = batch_items
                    .iter()
                    .filter(|x| x["state"] == "failed")
                    .count();
                let _ = self.tg.edit_message_text(
                    chat_id, mid,
                    &format!("⏳ 正在解析并批量提交任务 ({}/{total})...\n• 已入队：{q} | 跳过：{s} | 失败：{f}", i + 1),
                    Some("HTML"), None,
                ).await;
                last_edit = Instant::now();
            }
        }

        let (text, has_active) = describe_batch_with_secrets(
            &batch_items,
            &tasks_by_id,
            &self.channel_id,
            &self.diagnostics.secrets,
        );
        let markup = if has_active {
            let items_json =
                serde_json::to_string(&batch_items).unwrap_or_else(|_| "[]".to_string());
            self.db
                .create_batch(user_id, chat_id, Some(mid), &items_json, false, "READY", "")
                .ok()
                .map(|b| batch_cancel_markup(&b.id))
        } else {
            None
        };
        let _ = self
            .tg
            .edit_message_text(chat_id, mid, &text, Some("HTML"), markup.as_ref())
            .await;
    }

    pub async fn run_progress_updater(&self, cancel: CancellationToken) {
        let mut last_text: HashMap<String, String> = HashMap::new();
        let mut last_batch_text: HashMap<String, String> = HashMap::new();
        let mut finished_set: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut finished_order: std::collections::VecDeque<String> = std::collections::VecDeque::new();

        'outer: while !cancel.is_cancelled() {
            let db_active = self.db.clone();
            let active_res = tokio::task::spawn_blocking(move || db_active.list_tasks(30, true)).await;
            if let Ok(Ok(active)) = active_res {
                let ids: std::collections::HashSet<&str> =
                    active.iter().map(|t| t.id.as_str()).collect();
                last_text.retain(|k, _| ids.contains(k.as_str()));
                for t in active {
                    finished_set.remove(&t.id);
                    let Some(mid) = t.message_id else { continue };
                    let text = describe_task_with_secrets(
                        &t,
                        &self.channel_id,
                        &self.diagnostics.secrets,
                    );
                    if last_text.get(&t.id) == Some(&text) {
                        continue;
                    }
                    let markup = InlineKeyboardMarkup {
                        inline_keyboard: vec![vec![InlineKeyboardButton::callback(
                            "⏹ 取消下载",
                            format!("cancel:{}", t.id),
                        )]],
                    };
                    match self
                        .tg
                        .edit_message_text(t.chat_id, mid, &text, Some("HTML"), Some(&markup))
                        .await
                    {
                        Ok(()) => {
                            last_text.insert(t.id, text);
                        }
                        Err(e) if e.is_not_modified() => {
                            last_text.insert(t.id, text);
                        }
                        Err(e) if e.retry_after.is_some() => {
                            let wait = e.retry_after.unwrap().min(30);
                            tokio::select! {
                                _ = cancel.cancelled() => break 'outer,
                                _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
                            }
                            continue;
                        }
                        Err(e) => debug!(task = %t.id, error = %e, "task_progress_edit_failed"),
                    }
                }
            }

            let db_recent = self.db.clone();
            let recent_res = tokio::task::spawn_blocking(move || db_recent.list_tasks(20, false)).await;
            if let Ok(Ok(recent)) = recent_res {
                // `recent` is ordered newest-first; track seen (chat_id, message_id) so an older
                // FAILED task sharing a retried message_id never overwrites the newer COMPLETED card.
                let mut seen_msg_cards: std::collections::HashSet<(i64, i64)> =
                    std::collections::HashSet::new();
                for t in recent {
                    let card_key = t.message_id.map(|mid| (t.chat_id, mid));
                    let is_latest_for_card = card_key
                        .map(|k| seen_msg_cards.insert(k))
                        .unwrap_or(true);
                    if finished_set.contains(&t.id) {
                        continue;
                    }
                    if matches!(t.status.as_str(), "COMPLETED" | "FAILED" | "CANCELLED") {
                        let mut mark_done = true;
                        if is_latest_for_card {
                            if let Some(mid) = t.message_id {
                                let text = describe_task_with_secrets(
                                    &t,
                                    &self.channel_id,
                                    &self.diagnostics.secrets,
                                );
                                let markup = if t.status == "FAILED" {
                                    Some(InlineKeyboardMarkup {
                                        inline_keyboard: vec![vec![InlineKeyboardButton::callback(
                                            "🔄 重试任务",
                                            format!("retry:{}", t.id),
                                        )]],
                                    })
                                } else {
                                    None
                                };
                                match self
                                    .tg
                                    .edit_message_text(
                                        t.chat_id,
                                        mid,
                                        &text,
                                        Some("HTML"),
                                        markup.as_ref(),
                                    )
                                    .await
                                {
                                    Ok(()) => {}
                                    Err(e)
                                        if e.is_not_modified()
                                            || e.is_not_found()
                                            || e.is_cant_edit() => {}
                                    Err(e) if e.retry_after.is_some() => {
                                        let wait = e.retry_after.unwrap().min(30);
                                        tokio::select! {
                                            _ = cancel.cancelled() => break 'outer,
                                            _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
                                        }
                                        continue;
                                    }
                                    Err(e) => {
                                        mark_done = false;
                                        debug!(task = %t.id, error = %e, "task_final_edit_failed");
                                    }
                                }
                            }
                        }
                        if mark_done && finished_set.insert(t.id.clone()) {
                            finished_order.push_back(t.id);
                            while finished_order.len() > 200 {
                                if let Some(old) = finished_order.pop_front() {
                                    finished_set.remove(&old);
                                }
                            }
                        }
                    }
                }
            }

            let db_batches = self.db.clone();
            let batches_res = tokio::task::spawn_blocking(move || db_batches.active_batches(20)).await;
            if let Ok(Ok(batches)) = batches_res {
                let bids: std::collections::HashSet<&str> =
                    batches.iter().map(|b| b.id.as_str()).collect();
                last_batch_text.retain(|k, _| bids.contains(k.as_str()));
                for b in batches {
                    if b.submit_state == "SUBMITTING" {
                        continue;
                    }
                    let Ok(items) = serde_json::from_str::<Vec<Value>>(&b.items) else {
                        let db_mark = self.db.clone();
                        let bid = b.id.clone();
                        let _ = tokio::task::spawn_blocking(move || db_mark.mark_batch_completed(&bid)).await;
                        continue;
                    };
                    let tids: Vec<String> = items
                        .iter()
                        .filter_map(|x| x.get("task_id").and_then(|v| v.as_str()).map(String::from))
                        .collect();
                    let db_tasks = self.db.clone();
                    let tmap = tokio::task::spawn_blocking(move || db_tasks.get_tasks_by_ids(&tids))
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .unwrap_or_default();
                    let (text, has_active) = describe_batch_with_secrets(
                        &items,
                        &tmap,
                        &self.channel_id,
                        &self.diagnostics.secrets,
                    );
                    let Some(mid) = b.message_id else {
                        if !has_active {
                            let db_mark = self.db.clone();
                            let bid = b.id.clone();
                            let _ = tokio::task::spawn_blocking(move || db_mark.mark_batch_completed(&bid)).await;
                        }
                        continue;
                    };
                    let key = format!("{}:{text}", u8::from(has_active));
                    if last_batch_text.get(&b.id) != Some(&key) {
                        let markup = if has_active {
                            Some(batch_cancel_markup(&b.id))
                        } else {
                            None
                        };
                        match self
                            .tg
                            .edit_message_text(b.chat_id, mid, &text, Some("HTML"), markup.as_ref())
                            .await
                        {
                            Ok(()) => {
                                last_batch_text.insert(b.id.clone(), key.clone());
                            }
                            Err(e) if e.is_not_modified() => {
                                last_batch_text.insert(b.id.clone(), key.clone());
                            }
                            Err(e) if e.retry_after.is_some() => {
                                let wait = e.retry_after.unwrap().min(30);
                                tokio::select! {
                                    _ = cancel.cancelled() => break 'outer,
                                    _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
                                }
                                continue;
                            }
                            Err(e) if e.is_not_found() || e.is_cant_edit() => {
                                let db_mark = self.db.clone();
                                let bid = b.id.clone();
                                let _ = tokio::task::spawn_blocking(move || db_mark.mark_batch_completed(&bid)).await;
                                last_batch_text.remove(&b.id);
                                continue;
                            }
                            Err(e) => {
                                debug!(batch = %b.id, error = %e, "batch_progress_edit_failed")
                            }
                        }
                    }
                    if !has_active && last_batch_text.get(&b.id) == Some(&key) {
                        let db_mark = self.db.clone();
                        let bid = b.id.clone();
                        let _ = tokio::task::spawn_blocking(move || db_mark.mark_batch_completed(&bid)).await;
                        last_batch_text.remove(&b.id);
                    }
                }
            }

            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_secs(3)) => {}
            }
        }
    }
}
