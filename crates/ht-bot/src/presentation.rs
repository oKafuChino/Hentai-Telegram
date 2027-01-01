use ht_core::security::{html_escape, utf16_len};
use ht_core::{manga_display_id, Manga, TaskStatus};
use ht_db::{MangaWithDetails, TaskRow};
use ht_tg_api::channel_post_link;
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::OnceLock;

fn html_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<[^>]+>").unwrap())
}

pub fn parse_command(text: &str) -> (String, String, String) {
    let trimmed = text.trim();
    let (head, arg) = match trimmed.split_once(char::is_whitespace) {
        Some((h, rest)) => (h, rest.trim().to_string()),
        None => (trimmed, String::new()),
    };
    let (cmd, recipient) = match head.split_once('@') {
        Some((c, r)) => (c.to_ascii_lowercase(), r.to_string()),
        None => (head.to_ascii_lowercase(), String::new()),
    };
    (cmd, recipient, arg)
}

fn bound_field(value: &str, limit: usize, default: &str) -> String {
    let trimmed = value.trim();
    let text = if trimmed.is_empty() { default } else { trimmed };
    let chars: Vec<char> = text.chars().collect();
    let truncated = if chars.len() > limit {
        let mut s: String = chars[..limit.saturating_sub(1)].iter().collect();
        s.push('…');
        s
    } else {
        text.to_string()
    };
    html_escape(&truncated)
}

fn single_line_field(value: &str, limit: usize, default: &str) -> String {
    let cleaned = value.split_whitespace().collect::<Vec<_>>().join(" ");
    bound_field(&cleaned, limit, default)
}

pub fn tail_logs_html(logs: &str) -> String {
    let mut text = logs;
    let u16_total = utf16_len(text);
    if u16_total > 3800 {
        let mut drop_u16 = u16_total - 3800;
        let mut start_byte = 0;
        for (idx, c) in text.char_indices() {
            let w = c.len_utf16();
            if drop_u16 == 0 {
                start_byte = idx;
                break;
            }
            drop_u16 = drop_u16.saturating_sub(w);
            start_byte = idx + c.len_utf8();
        }
        text = &text[start_byte..];
    }
    let mut owned = text.to_string();
    let mut escaped = html_escape(&owned);
    while utf16_len(&escaped) > 3900 && !owned.is_empty() {
        let char_count = owned.chars().count();
        let drop_chars = (char_count / 10).max(1);
        let cut_byte = owned
            .char_indices()
            .nth(drop_chars)
            .map(|(i, _)| i)
            .unwrap_or(owned.len());
        owned.drain(..cut_byte);
        escaped = html_escape(&owned);
    }
    escaped
}

pub fn describe_manga(manga: &Manga) -> String {
    let display_id = manga_display_id(&manga.source, &manga.source_id);
    let authors = if manga.authors.is_empty() {
        "未知".to_string()
    } else {
        manga.authors.join("、")
    };
    let tags = if manga.tags.is_empty() {
        "暂无".to_string()
    } else {
        manga.tags.join("、")
    };
    let mut lines = vec![
        "📖 <b>漫画信息</b>".to_string(),
        format!("• 标题：<b>{}</b>", bound_field(&manga.title, 200, "未知")),
        format!(
            "• 漫画 ID：<code>{}</code>",
            bound_field(&display_id, 24, "未知")
        ),
        format!("• 作者：{}", bound_field(&authors, 200, "未知")),
        format!("• 标签：{}", bound_field(&tags, 300, "暂无")),
        format!("• 章节数：{}", manga.chapters.len()),
    ];
    if !manga.chapters.is_empty() {
        lines.push(String::new());
        lines.push("📚 <b>章节预览</b>".to_string());
        for ch in manga.chapters.iter().take(10) {
            lines.push(format!(
                "• {}. {}",
                ch.ordinal,
                bound_field(&ch.title, 100, "未知")
            ));
        }
        if manga.chapters.len() > 10 {
            lines.push(format!("…另有 {} 个章节", manga.chapters.len() - 10));
        }
    }
    lines.push(String::new());
    lines.push("ℹ️ 仅查询信息，未创建下载或发布任务。".to_string());
    lines.join("\n")
}

pub fn describe_task(task: &TaskRow, channel_id: &str) -> String {
    describe_task_with_secrets(task, channel_id, &[])
}

pub fn describe_task_with_secrets(task: &TaskRow, channel_id: &str, secrets: &[String]) -> String {
    let snap: Value = serde_json::from_str(&task.snapshot).unwrap_or_default();
    let title = snap
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("未知标题")
        .chars()
        .take(200)
        .collect::<String>();
    let source = snap
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("jmcomic");
    let sid = snap.get("source_id").and_then(|v| v.as_str()).unwrap_or("");
    let disp_id = manga_display_id(source, sid);
    let status_str = TaskStatus::status_label(&task.status);

    let mut lines = vec![
        format!("📖 <b>{}</b>", html_escape(&title)),
        format!("🆔 漫画 ID：<code>{}</code>", html_escape(&disp_id)),
        format!("📊 状态：{status_str}"),
    ];
    if let Some(node) = task
        .assigned_node_name
        .as_ref()
        .or(task.assigned_node_id.as_ref())
    {
        let n_short: String = node.chars().take(64).collect();
        lines.push(format!("🖥 执行节点：{}", html_escape(&n_short)));
    }
    if !task.progress.is_empty() {
        let p_short = ht_core::security::redact_secrets(&task.progress, secrets, false, Some(240));
        lines.push(format!("⚡ 进度：{}", html_escape(&p_short)));
    }
    if let Some(c_mid) = task.channel_message_id {
        if !channel_id.trim().is_empty() {
            let link = channel_post_link(channel_id, c_mid);
            lines.push(format!(
                r#"📢 频道消息：<a href="{}">点击查看频道推文</a>"#,
                html_escape(&link)
            ));
        }
    }
    if let Some(ref err) = task.error {
        let e_short = ht_core::security::redact_secrets(err, secrets, false, Some(240));
        lines.push(format!("⚠️ 提示：{}", html_escape(&e_short)));
    }
    lines.push(String::new());
    lines.push(format!(
        "🔖 任务编号：<code>{}</code>",
        html_escape(&task.id)
    ));
    lines.join("\n")
}

fn batch_status_emoji(status: &str) -> &'static str {
    match status {
        "QUEUED" => "⏳",
        "DOWNLOADING" => "📥",
        "UPLOADING" => "☁️",
        "READY_TO_PUBLISH" => "📦",
        "PUBLISHING" => "📢",
        "RETRY_WAIT" => "🔄",
        "PAUSED_DISK" => "⏸",
        "CANCEL_REQUESTED" => "⏳",
        "COMPLETED" => "✅",
        "FAILED" => "❌",
        "CANCELLED" => "🚫",
        _ => "⏳",
    }
}

fn plain_utf16_len(html: &str) -> usize {
    let plain = html_tag_re().replace_all(html, "");
    utf16_len(&plain)
}

pub fn describe_batch(
    items: &[Value],
    tasks_by_id: &BTreeMap<String, TaskRow>,
    channel_id: &str,
) -> (String, bool) {
    describe_batch_with_secrets(items, tasks_by_id, channel_id, &[])
}

pub fn describe_batch_with_secrets(
    items: &[Value],
    tasks_by_id: &BTreeMap<String, TaskRow>,
    channel_id: &str,
    secrets: &[String],
) -> (String, bool) {
    let total = items.len();
    let mut queued = 0usize;
    let mut skipped = 0usize;
    let mut submit_failed = 0usize;
    let mut completed = 0usize;
    let mut active = 0usize;
    let mut failed_task = 0usize;
    let mut cancelled = 0usize;
    let mut deleted = 0usize;

    let mut entries: Vec<(usize, usize, String)> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let idx = i + 1;
        let state = item
            .get("state")
            .and_then(|v| v.as_str())
            .unwrap_or("pending");
        let src_it = item.get("source").and_then(|v| v.as_str()).unwrap_or("");
        let sid_it = item.get("source_id").and_then(|v| v.as_str()).unwrap_or("");
        let raw_it = item.get("raw").and_then(|v| v.as_str()).unwrap_or("");

        if state == "skipped" {
            skipped += 1;
            let label = if !src_it.is_empty() && !sid_it.is_empty() {
                manga_display_id(src_it, sid_it)
            } else {
                raw_it.to_string()
            };
            let reason = single_line_field(
                item.get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("已跳过"),
                60,
                "已跳过",
            );
            entries.push((
                2,
                idx,
                format!(
                    "{idx}. ⏭ <code>{}</code> — {reason}",
                    single_line_field(&label, 40, "?")
                ),
            ));
            continue;
        }
        if state == "failed" {
            submit_failed += 1;
            let label = if !src_it.is_empty() && !sid_it.is_empty() {
                manga_display_id(src_it, sid_it)
            } else {
                raw_it.to_string()
            };
            let reason = single_line_field(
                item.get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("提交失败"),
                60,
                "提交失败",
            );
            entries.push((
                0,
                idx,
                format!(
                    "{idx}. ❌ <code>{}</code> — {reason}",
                    single_line_field(&label, 40, "?")
                ),
            ));
            continue;
        }

        queued += 1;
        let tid = item.get("task_id").and_then(|v| v.as_str()).unwrap_or("");
        let task = tasks_by_id.get(tid);
        let source = task
            .and_then(|t| t.source.as_deref())
            .filter(|s| !s.is_empty())
            .unwrap_or(if src_it.is_empty() { "jmcomic" } else { src_it });
        let source_id = task
            .and_then(|t| t.jm_id.as_deref())
            .filter(|s| !s.is_empty())
            .unwrap_or(sid_it);
        let display_id = if !source_id.is_empty() {
            manga_display_id(source, source_id)
        } else {
            raw_it.to_string()
        };
        let id_html = format!("<code>{}</code>", single_line_field(&display_id, 24, "?"));
        let raw_title = task
            .and_then(|t| t.title.as_deref())
            .or_else(|| item.get("title").and_then(|v| v.as_str()))
            .unwrap_or("");
        let title_part = if !raw_title.trim().is_empty() {
            format!(" 《{}》", single_line_field(raw_title, 32, ""))
        } else {
            String::new()
        };

        let Some(task) = task else {
            deleted += 1;
            entries.push((
                2,
                idx,
                format!("{idx}. 🗑 {id_html}{title_part} — 任务记录已清理"),
            ));
            continue;
        };

        match task.status.as_str() {
            "COMPLETED" => {
                completed += 1;
                let detail = if let Some(c_mid) = task.channel_message_id {
                    if !channel_id.trim().is_empty() {
                        format!(
                            r#"<a href="{}">查看频道推文</a>"#,
                            html_escape(&channel_post_link(channel_id, c_mid))
                        )
                    } else {
                        "已发布到频道".to_string()
                    }
                } else {
                    "已发布到频道".to_string()
                };
                entries.push((
                    2,
                    idx,
                    format!("{idx}. ✅ {id_html}{title_part} — {detail}"),
                ));
            }
            "FAILED" => {
                failed_task += 1;
                let safe_err = ht_core::security::redact_secrets(
                    task.error.as_deref().unwrap_or("任务失败"),
                    secrets,
                    false,
                    Some(60),
                );
                let err = single_line_field(&safe_err, 60, "任务失败");
                entries.push((0, idx, format!("{idx}. ❌ {id_html}{title_part} — {err}")));
            }
            "CANCELLED" => {
                cancelled += 1;
                entries.push((2, idx, format!("{idx}. 🚫 {id_html}{title_part} — 已取消")));
            }
            st => {
                active += 1;
                let emoji = batch_status_emoji(st);
                let detail = if st == "QUEUED" && !tid.is_empty() {
                    format!(
                        "排队中 (<code>{}</code>)",
                        html_escape(&tid.chars().take(8).collect::<String>())
                    )
                } else {
                    let node_prefix = task
                        .assigned_node_name
                        .as_deref()
                        .or(task.assigned_node_id.as_deref())
                        .map(|n| format!("[{n}] "))
                        .unwrap_or_default();
                    let raw_prog = if !task.progress.is_empty() {
                        ht_core::security::redact_secrets(&task.progress, secrets, false, Some(60))
                    } else {
                        TaskStatus::status_label(st).to_string()
                    };
                    single_line_field(&format!("{node_prefix}{raw_prog}"), 60, st)
                };
                let prio = if st == "QUEUED" { 1 } else { 0 };
                entries.push((
                    prio,
                    idx,
                    format!("{idx}. {emoji} {id_html}{title_part} — {detail}"),
                ));
            }
        }
    }

    let has_active = active > 0;
    let heading = if has_active {
        "📦 <b>批量下载任务进行中</b>"
    } else if queued > 0 && completed == queued && failed_task == 0 && cancelled == 0 {
        "✅ <b>批量下载全部完成</b>"
    } else if queued == 0 {
        "📦 <b>批量下载提交完成</b>"
    } else {
        "📦 <b>批量下载任务已结束</b>"
    };

    let mut sub_parts = vec![format!("共 {total} 条"), format!("入队 {queued}")];
    if skipped > 0 {
        sub_parts.push(format!("跳过 {skipped}"));
    }
    if submit_failed > 0 {
        sub_parts.push(format!("提交失败 {submit_failed}"));
    }
    let mut header = vec![
        heading.to_string(),
        String::new(),
        format!("• <b>提交统计</b>：{}", sub_parts.join(" | ")),
    ];
    if queued > 0 {
        let mut exec = vec![format!("已完成 {completed}/{queued}")];
        if active > 0 {
            exec.push(format!("进行/排队 {active}"));
        }
        if failed_task > 0 {
            exec.push(format!("执行失败 {failed_task}"));
        }
        if cancelled > 0 {
            exec.push(format!("已取消 {cancelled}"));
        }
        if deleted > 0 {
            exec.push(format!("已清理 {deleted}"));
        }
        header.push(format!("• <b>执行进度</b>：{}", exec.join(" | ")));
    }
    let header_block = header.join("\n");
    let header_len = plain_utf16_len(&header_block);
    let mut ranked: Vec<(usize, usize, usize, String)> = entries
        .into_iter()
        .map(|(prio, idx, line)| {
            let line_len = plain_utf16_len(&line);
            (prio, idx, line_len, line)
        })
        .collect();
    let total_entries_len: usize = ranked.iter().map(|e| e.2 + 1).sum();
    if header_len + 1 + total_entries_len <= 3800 {
        ranked.sort_by_key(|e| e.1);
        let full = if ranked.is_empty() {
            header_block
        } else {
            format!(
                "{header_block}\n\n{}",
                ranked
                    .iter()
                    .map(|e| e.3.as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        };
        return (full, has_active);
    }

    ranked.sort_by_key(|e| (e.0, e.1));
    let mut chosen: Vec<(usize, String)> = Vec::new();
    let mut used_len = header_len + 2;
    for (_, idx, line_len, line) in ranked {
        let next_omitted = total.saturating_sub(chosen.len() + 1);
        let footer_len = if next_omitted > 0 {
            plain_utf16_len(&format!(
                "\n\n<i>…另有 {next_omitted} 项未展开，请使用 /tasks 或 /list 查看</i>"
            ))
        } else {
            0
        };
        let sep = usize::from(!chosen.is_empty());
        if used_len + sep + line_len + footer_len <= 3800 {
            used_len += sep + line_len;
            chosen.push((idx, line));
        }
    }
    if chosen.is_empty() {
        return (
            format!("{header_block}\n\n<i>（条目过多，请使用 /tasks 或 /list 查看详情）</i>"),
            has_active,
        );
    }
    chosen.sort_by_key(|e| e.0);
    let omitted = total.saturating_sub(chosen.len());
    let footer = if omitted > 0 {
        format!("\n\n<i>…另有 {omitted} 项未展开，请使用 /tasks 或 /list 查看</i>")
    } else {
        String::new()
    };
    (
        format!(
            "{header_block}\n\n{}{footer}",
            chosen
                .iter()
                .map(|e| e.1.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        ),
        has_active,
    )
}

pub fn format_library_summary(mangas: &[MangaWithDetails]) -> String {
    let total_manga = mangas.len();
    let total_chapters: usize = mangas.iter().map(|m| m.chapters.len()).sum();
    let mut completed = 0usize;
    let mut active = 0usize;
    let mut failed_or_cancelled = 0usize;
    let mut no_task = 0usize;
    for m in mangas {
        match m.tasks.first().map(|t| t.status.as_str()) {
            Some("COMPLETED") => completed += 1,
            Some("FAILED" | "CANCELLED") => failed_or_cancelled += 1,
            Some(_) => active += 1,
            None => no_task += 1,
        }
    }
    let mut parts = vec![
        format!("已完成 {completed}"),
        format!("进行中 {active}"),
        format!("失败/取消 {failed_or_cancelled}"),
    ];
    if no_task > 0 {
        parts.push(format!("无任务 {no_task}"));
    }
    format!(
        "📚 <b>在库漫画清单已导出</b>\n• 在库总数：{total_manga} 本（共 {total_chapters} 个章节）\n• 状态统计：{}",
        parts.join(" | ")
    )
}
