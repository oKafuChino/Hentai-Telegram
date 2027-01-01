use crate::client::{LinkPreviewOptions, TgClient};
use ht_core::reference::original_work_url;
use ht_core::security::html_escape;
use ht_core::{manga_display_id, source_display_name, JobError, Manga};
use ht_telegraph::warm_telegraph_preview;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;
use tracing::{debug, info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelInfo {
    pub id: i64,
    pub title: String,
    pub username: String,
    pub can_delete_messages: bool,
}

#[derive(Debug, Clone)]
pub struct PublishChapterRef {
    pub ordinal: i64,
    pub title: String,
    pub telegraph_url: String,
}

pub fn normalize_chat_target(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "-" {
        return None;
    }
    if let Ok(n) = trimmed.parse::<i64>() {
        Some(json!(n))
    } else {
        Some(json!(trimmed))
    }
}

pub fn channel_post_link(channel_id: &str, message_id: i64) -> String {
    let target = channel_id.trim();
    if let Some(rest) = target.strip_prefix('@') {
        return format!("https://t.me/{rest}/{message_id}");
    }
    if let Ok(num) = target.parse::<i64>() {
        if num < 0 {
            let pure = num.unsigned_abs().to_string();
            let stripped = pure.strip_prefix("100").unwrap_or(&pure);
            return format!("https://t.me/c/{stripped}/{message_id}");
        }
    }
    format!("https://t.me/{target}/{message_id}")
}

fn bound_text(value: &str, limit: usize, default: &str) -> String {
    let clean = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.is_empty() {
        return default.to_string();
    }
    let chars: Vec<char> = clean.chars().collect();
    if chars.len() > limit {
        let mut s: String = chars[..limit.saturating_sub(1)].iter().collect();
        s.push('…');
        s
    } else {
        clean
    }
}

fn format_tags_with_defaults(
    default_tags: &[String],
    tags: &[String],
    limit: usize,
    max_len: usize,
) -> String {
    let mut formatted = Vec::new();
    for raw in default_tags.iter().chain(tags.iter()) {
        let clean = raw
            .trim()
            .trim_start_matches('#')
            .split_whitespace()
            .collect::<Vec<_>>()
            .join("_");
        if clean.is_empty() {
            continue;
        }
        let tag = format!("#{clean}");
        if !formatted.contains(&tag) {
            formatted.push(tag);
        }
        if formatted.len() >= limit {
            break;
        }
    }
    if formatted.is_empty() {
        return "无".to_string();
    }
    let mut selected = Vec::new();
    let mut cur_len = 0usize;
    for tag in formatted {
        let sep = usize::from(!selected.is_empty());
        if cur_len + sep + tag.chars().count() > max_len {
            if selected.is_empty() {
                let mut truncated: String = tag.chars().take(max_len.saturating_sub(1)).collect();
                truncated.push('…');
                selected.push(truncated);
            }
            break;
        }
        cur_len += sep + tag.chars().count();
        selected.push(tag);
    }
    selected.join(" ")
}

#[derive(Clone)]
pub struct ChannelPublisher {
    pub tg: TgClient,
    pub channel_id: String,
    pub cache_chat_id: String,
    pub prewarm_delay: f64,
    pub default_tags: Vec<String>,
}

impl ChannelPublisher {
    pub fn new(tg: TgClient, channel_id: &str, cache_chat_id: &str, prewarm_delay: f64) -> Self {
        Self {
            tg,
            channel_id: channel_id.trim().to_string(),
            cache_chat_id: cache_chat_id.trim().to_string(),
            prewarm_delay: prewarm_delay.max(0.0),
            default_tags: Vec::new(),
        }
    }

    pub fn with_default_tags(mut self, tags: Vec<String>) -> Self {
        self.default_tags = tags;
        self
    }

    pub async fn verify_channel(&self) -> Result<ChannelInfo, JobError> {
        let target = normalize_chat_target(&self.channel_id)
            .ok_or_else(|| JobError::validation("未配置 TELEGRAM_CHANNEL_ID"))?;
        let chat =
            self.tg.get_chat(&target).await.map_err(|e| {
                JobError::job("CHANNEL_ERROR", format!("获取频道信息失败: {e}"), true)
            })?;
        if chat.chat_type != "channel" {
            return Err(JobError::validation(format!(
                "目标必须是频道 (Channel)，当前类型为: {}",
                chat.chat_type
            )));
        }
        let me = self.tg.get_me().await.map_err(|e| {
            JobError::job("CHANNEL_ERROR", format!("获取机器人信息失败: {e}"), true)
        })?;
        let member =
            self.tg.get_chat_member(chat.id, me.id).await.map_err(|e| {
                JobError::job("CHANNEL_ERROR", format!("检查频道权限失败: {e}"), true)
            })?;
        if !matches!(member.status.as_str(), "creator" | "administrator") {
            return Err(JobError::validation(
                "机器人不是该频道的管理员，请先将机器人添加到频道并设为管理员",
            ));
        }
        if member.status == "administrator" && !member.can_post_messages.unwrap_or(false) {
            return Err(JobError::validation(
                "机器人缺少频道的『发布消息』(can_post_messages) 权限，请在频道管理设置中开启",
            ));
        }
        let can_delete = member.status == "creator" || member.can_delete_messages.unwrap_or(false);
        Ok(ChannelInfo {
            id: chat.id,
            title: chat.title.unwrap_or_default(),
            username: chat.username.unwrap_or_default(),
            can_delete_messages: can_delete,
        })
    }

    pub async fn publish(
        &self,
        manga: &Manga,
        chapters: &[PublishChapterRef],
        prewarm_chat_id: Option<i64>,
        http: Option<&reqwest::Client>,
        prewarm_delay_override: Option<f64>,
    ) -> Result<i64, JobError> {
        let target = normalize_chat_target(&self.channel_id)
            .ok_or_else(|| JobError::validation("未配置 TELEGRAM_CHANNEL_ID，无法发布至频道"))?;

        let source = manga.source.to_ascii_lowercase();
        let source_name = source_display_name(&source);
        let ch_ids: Vec<String> = manga.chapters.iter().map(|c| c.source_id.clone()).collect();
        let source_text = match original_work_url(&source, &manga.source_id, &ch_ids) {
            Some(url) => format!(
                r#"<a href="{}">{}</a>"#,
                html_escape(&url),
                html_escape(source_name)
            ),
            None => html_escape(source_name),
        };

        let authors_text = html_escape(&bound_text(&manga.authors.join(", "), 150, "未知"));
        let tags_text = html_escape(&format_tags_with_defaults(
            &self.default_tags,
            &manga.tags,
            15,
            250,
        ));
        let title_text = html_escape(&bound_text(&manga.title, 200, "未知标题"));
        let id_text = html_escape(&manga_display_id(&source, &manga.source_id));

        let mut lines = vec![
            format!("📚 <b>{title_text}</b>"),
            format!("📝 作者：{authors_text}"),
            format!("🏷 标签：{tags_text}"),
            format!("🆔 漫画 ID：<code>{id_text}</code>"),
            format!("📖 来源:{source_text}"),
        ];

        let is_http = |u: &str| {
            u.starts_with("http://") || u.starts_with("https://")
        };
        let safe_index_url = manga.index_url.as_deref().filter(|u| is_http(u));
        let preview_url = chapters
            .iter()
            .find_map(|c| ht_telegraph::is_valid_telegraph_url(&c.telegraph_url))
            .or_else(|| safe_index_url.and_then(ht_telegraph::is_valid_telegraph_url))
            .or_else(|| {
                chapters
                    .iter()
                    .find(|c| is_http(&c.telegraph_url))
                    .map(|c| c.telegraph_url.clone())
            })
            .or_else(|| safe_index_url.map(String::from));

        let mut ch_lines: Vec<(String, usize)> = Vec::new();
        if chapters.len() > 1 {
            let fmt_ch = |ch: &PublishChapterRef| -> Option<(String, usize)> {
                if !is_http(&ch.telegraph_url) {
                    return None;
                }
                let u = html_escape(&ch.telegraph_url);
                let plain_title = bound_text(&ch.title, 80, &format!("第 {} 话", ch.ordinal));
                let plain = format!("• 第 {} 话：{plain_title}", ch.ordinal);
                let t = html_escape(&plain_title);
                Some((
                    format!(r#"• <a href="{u}">第 {} 话：{t}</a>"#, ch.ordinal),
                    ht_core::security::utf16_len(&plain) + 1,
                ))
            };
            ch_lines.push((String::new(), 1));
            ch_lines.push(("📑 <b>章节列表</b>：".to_string(), ht_core::security::utf16_len("📑 章节列表：") + 1));
            if chapters.len() <= 12 {
                for ch in chapters {
                    if let Some(entry) = fmt_ch(ch) {
                        ch_lines.push(entry);
                    }
                }
            } else {
                if let Some(idx_url) = safe_index_url {
                    let plain = format!("• 📑 查看全本完整目录（共 {} 话）", chapters.len());
                    ch_lines.push((
                        format!(
                            r#"• <a href="{}">📑 查看全本完整目录（共 {} 话）</a>"#,
                            html_escape(idx_url),
                            chapters.len()
                        ),
                        ht_core::security::utf16_len(&plain) + 1,
                    ));
                }
                for ch in &chapters[..5] {
                    if let Some(entry) = fmt_ch(ch) {
                        ch_lines.push(entry);
                    }
                }
                let more = "• ... （更多章节请查看完整目录）";
                ch_lines.push((more.to_string(), ht_core::security::utf16_len(more) + 1));
                for ch in &chapters[chapters.len() - 3..] {
                    if let Some(entry) = fmt_ch(ch) {
                        ch_lines.push(entry);
                    }
                }
            }
        }

        // Measure rendered plain text length in UTF-16 code units (Telegram 4096 limit).
        let base_plain_len = ht_core::security::utf16_len(&format!(
            "📚 {title_text}\n📝 作者：{authors_text}\n🏷 标签：{tags_text}\n🆔 漫画 ID：{id_text}\n📖 来源:{source_text}\n"
        ));
        const MAX_CAPTION_UTF16: usize = 3900;
        const NOTICE_RESERVE_UTF16: usize = 40;
        let mut cur_len: usize = base_plain_len;
        for (l, plain_add) in ch_lines {
            if cur_len + plain_add > MAX_CAPTION_UTF16 - NOTICE_RESERVE_UTF16 {
                if let Some(idx_url) = safe_index_url {
                    lines.push(format!(
                        r#"• <a href="{}">📑 更多章节详见全本目录...</a>"#,
                        html_escape(idx_url)
                    ));
                } else {
                    lines.push("• ... (更多章节请在线阅读)".to_string());
                }
                break;
            }
            lines.push(l);
            cur_len += plain_add;
        }
        let caption = lines.join("\n");

        let link_preview = LinkPreviewOptions {
            is_disabled: Some(preview_url.is_none()),
            url: preview_url.clone(),
            prefer_large_media: Some(true),
            show_above_text: Some(true),
        };

        if let Some(ref p_url) = preview_url {
            if let Some(client) = http {
                if !warm_telegraph_preview(client, p_url).await {
                    warn!(url = %p_url, "publish_telegraph_warm_incomplete");
                }
            }
            let prewarm_target = normalize_chat_target(&self.cache_chat_id)
                .or_else(|| prewarm_chat_id.filter(|&id| id != 0).map(|id| json!(id)));
            if let Some(pt) = prewarm_target {
                if pt != target {
                    let delay = prewarm_delay_override
                        .unwrap_or(self.prewarm_delay)
                        .max(0.0);
                    info!(url = %p_url, prewarm_target = %pt, delay = delay, "prewarm_instant_view_start");
                    let text = format!("⏳ 正在预热频道 Instant View 预览...\n{p_url}");
                    let sent = self
                        .tg
                        .send_message(&pt, &text, None, None, Some(&link_preview), true)
                        .await;
                    match sent {
                        Ok(msg) => {
                            if delay > 0.0 {
                                tokio::time::sleep(Duration::from_secs_f64(delay)).await;
                            }
                            if let Err(e) = self.tg.delete_message(&pt, msg.message_id).await {
                                debug!(error = %e, "prewarm_cleanup_failed");
                            }
                        }
                        Err(e) => {
                            if let Some(wait) = e.retry_after {
                                warn!(wait = wait, url = %p_url, "prewarm_instant_view_rate_limited");
                                tokio::time::sleep(Duration::from_secs(wait.clamp(1, 15))).await;
                            } else {
                                warn!(error = %e, prewarm_target = %pt, url = %p_url, "prewarm_instant_view_failed");
                            }
                        }
                    }
                } else {
                    debug!(url = %p_url, "prewarm_instant_view_skipped_same_chat");
                }
            } else {
                warn!(url = %p_url, "prewarm_instant_view_skipped_no_target");
            }
        } else {
            warn!(manga = %manga.source_id, "publish_without_preview_url");
        }

        for attempt in 0..3 {
            match self
                .tg
                .send_message(
                    &target,
                    &caption,
                    Some("HTML"),
                    None,
                    Some(&link_preview),
                    false,
                )
                .await
            {
                Ok(msg) => {
                    info!(
                        manga = %manga.source_id,
                        message_id = msg.message_id,
                        preview_url = preview_url.as_deref().unwrap_or(""),
                        "manga_published_to_channel"
                    );
                    return Ok(msg.message_id);
                }
                Err(e) => {
                    if let Some(wait) = e.retry_after {
                        if attempt < 2 && wait <= 60 {
                            tokio::time::sleep(Duration::from_secs(wait.saturating_add(1)))
                                .await;
                            continue;
                        }
                        return Err(JobError::job_delay(
                            "CHANNEL_PUBLISH_FAILED",
                            format!("发布到频道失败: {e}"),
                            true,
                            wait.min(3600) as f64,
                        ));
                    }
                    if e.code == 400 || e.code == 403 || attempt == 2 {
                        return Err(JobError::job(
                            "CHANNEL_PUBLISH_FAILED",
                            format!("发布到频道失败: {e}"),
                            e.code >= 500 || e.code == 429 || e.code < 0,
                        ));
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
        }
        Err(JobError::job(
            "CHANNEL_PUBLISH_FAILED",
            "发布到频道失败",
            true,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::format_tags_with_defaults;

    #[test]
    fn default_tags_applied_when_manga_has_none() {
        let defaults = vec!["原创".to_string(), "#汉化".to_string()];
        assert_eq!(format_tags_with_defaults(&defaults, &[], 15, 250), "#原创 #汉化");
    }

    #[test]
    fn default_tags_prepended_and_deduplicated() {
        let defaults = vec!["全彩".to_string(), "blue archive".to_string()];
        let manga = vec![
            "全彩".to_string(),
            "blue_archive".to_string(),
            "纯爱".to_string(),
        ];
        assert_eq!(
            format_tags_with_defaults(&defaults, &manga, 15, 250),
            "#全彩 #blue_archive #纯爱"
        );
    }

    #[test]
    fn default_tags_not_dropped_by_limit() {
        let defaults = vec!["频道精选".to_string()];
        let manga: Vec<String> = (1..=20).map(|i| format!("t{i}")).collect();
        let out = format_tags_with_defaults(&defaults, &manga, 15, 250);
        assert!(out.starts_with("#频道精选 "));
        assert_eq!(out.split_whitespace().count(), 15);
    }
}
