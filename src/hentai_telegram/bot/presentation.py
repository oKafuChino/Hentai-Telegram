import json
from datetime import datetime
from html import escape, unescape
from typing import Any

from hentai_telegram.domain.models import GALLERY_SOURCES, Manga, manga_display_id
from hentai_telegram.services.channel_push import channel_post_link

STATUS = {
    "QUEUED": "⏳ 排队中",
    "DOWNLOADING": "📥 正在下载图片",
    "UPLOADING": "☁️ 正在转存至 Telegraph",
    "PUBLISHING": "📢 正在发布到 Telegram 频道",
    "COMPLETED": "✅ 已成功发布到频道",
    "FAILED": "❌ 任务失败",
    "RETRY_WAIT": "🔄 等待自动重试",
    "PAUSED_DISK": "⏸ 磁盘空间不足已暂停",
    "CANCEL_REQUESTED": "⏳ 正在取消任务",
    "CANCELLED": "🚫 任务已取消",
}


def _bound_field(value: str, limit: int, default: str = "未知") -> str:
    value = value.strip()
    if len(value) > limit:
        value = value[:limit - 1] + "…"
    return escape(value or default)


def _decode_json_list(raw: Any) -> list[str]:
    if isinstance(raw, str):
        try:
            raw = json.loads(raw)
        except json.JSONDecodeError:
            return []
    if not isinstance(raw, (list, tuple)):
        return []
    return [str(item).strip() for item in raw if str(item).strip()]


def _source_label(raw_source: Any) -> str:
    source = str(raw_source or "jmcomic").strip()
    lower = source.lower()
    if lower in {"jmcomic", "jm"}:
        return "JMComic"
    if lower in GALLERY_SOURCES:
        return GALLERY_SOURCES[lower][0]
    return source or "未知"


def _format_link(url: str) -> str:
    clean = str(url).strip()
    if clean.startswith(("http://", "https://")):
        return f'<a href="{escape(clean, quote=True)}">{escape(clean)}</a>'
    return f"<code>{escape(clean)}</code>"


def _format_timestamp(value: Any) -> str:
    try:
        return datetime.fromtimestamp(float(value)).strftime("%Y-%m-%d %H:%M:%S")
    except (TypeError, ValueError, OSError, OverflowError):
        return "未知"


def _utf16_len(text: str) -> int:
    return len(text.encode("utf-16-le")) // 2


def describe_manga(manga: Manga) -> str:
    """Render a bounded metadata preview with escaped provider text."""
    display_id = manga_display_id(manga.source, manga.source_id)
    lines = [
        "📖 <b>漫画信息</b>",
        f"• 标题：<b>{_bound_field(manga.title, 200)}</b>",
        f"• 漫画 ID：<code>{_bound_field(display_id, 24)}</code>",
        f"• 作者：{_bound_field('、'.join(manga.authors), 200)}",
        f"• 标签：{_bound_field('、'.join(manga.tags) or '暂无', 300)}",
        f"• 章节数：{len(manga.chapters)}",
    ]
    if manga.chapters:
        lines.extend(["", "📚 <b>章节预览</b>"])
        for chapter in manga.chapters[:10]:
            lines.append(f"• {chapter.ordinal}. {_bound_field(chapter.title, 100)}")
        if len(manga.chapters) > 10:
            lines.append(f"…另有 {len(manga.chapters) - 10} 个章节")
    lines.extend(["", "ℹ️ 仅查询信息，未创建下载或发布任务。"])
    return "\n".join(lines)


def describe_task(task: dict, channel_id: str | int = "") -> str:
    manga = json.loads(task["snapshot"]) if isinstance(task["snapshot"], str) else task["snapshot"]
    title = escape(str(manga.get("title", "未知标题"))[:200])
    source_id = escape(manga_display_id(manga.get("source", "jmcomic"), str(manga.get("source_id", ""))))
    status_str = STATUS.get(task["status"], task["status"])

    lines = [
        f"📖 <b>{title}</b>",
        f"🆔 漫画 ID：<code>{source_id}</code>",
        f"📊 状态：{status_str}",
    ]

    if task.get("progress"):
        lines.append(f"⚡ 进度：{escape(str(task['progress']))}")

    channel_str = str(channel_id).strip() if channel_id is not None else ""
    if task.get("channel_message_id") and channel_str:
        link = channel_post_link(channel_str, task["channel_message_id"])
        lines.append(f'📢 频道消息：<a href="{escape(link, quote=True)}">点击查看频道推文</a>')

    if task.get("error"):
        lines.append(f"⚠️ 提示：{escape(str(task['error']))}")

    lines.extend([
        "",
        f"🔖 任务编号：<code>{escape(str(task['id']))}</code>",
    ])
    return "\n".join(lines)


def _format_manga_entry(index: int, manga: dict, channel_id: str = "") -> str:
    source = str(manga.get("source") or "jmcomic").strip()
    source_id = str(manga.get("source_id") or "").strip()
    display_id = manga_display_id(source.lower(), source_id)
    source_name = _source_label(source)
    authors = _decode_json_list(manga.get("authors"))
    tags = _decode_json_list(manga.get("tags"))
    tags_preview = "、".join(tags[:10])
    if len(tags) > 10:
        tags_preview = f"{tags_preview} 等共 {len(tags)} 个"

    chapters = manga.get("chapters") or []
    uploaded_chapters = [ch for ch in chapters if ch.get("telegraph_url")]
    total_pages = 0
    for ch in chapters:
        raw_pages = ch.get("pages")
        if not raw_pages:
            continue
        try:
            parsed_pages = json.loads(raw_pages) if isinstance(raw_pages, str) else raw_pages
        except json.JSONDecodeError:
            continue
        if isinstance(parsed_pages, list):
            total_pages += len(parsed_pages)

    chapter_summary = f"{len(uploaded_chapters)}/{len(chapters)} 已上传"
    if total_pages:
        chapter_summary += f"（共 {total_pages} 页）"

    lines = [
        f"{index}. <b>{_bound_field(str(manga.get('title') or ''), 150)}</b>",
        f"• ID：<code>{escape(display_id)}</code> | 来源：{escape(source_name)} | DB #{escape(str(manga.get('id', '?')))}",
        f"• 作者：{_bound_field('、'.join(authors), 120)}",
        f"• 标签：{_bound_field(tags_preview, 150, default='暂无')}",
        f"• 章节：{chapter_summary}",
    ]

    index_url = str(manga.get("index_url") or "").strip()
    if index_url:
        lines.append(f"• 目录页：{_format_link(index_url)}")
    elif uploaded_chapters:
        if len(uploaded_chapters) == 1:
            lines.append(f"• 阅读页：{_format_link(uploaded_chapters[0]['telegraph_url'])}")
        else:
            for ch in uploaded_chapters[:3]:
                ordinal = escape(str(ch.get("ordinal", 1)))
                lines.append(f"• 第 {ordinal} 话：{_format_link(ch['telegraph_url'])}")
            if len(uploaded_chapters) > 3:
                lines.append(f"• …另有 {len(uploaded_chapters) - 3} 个章节页面")

    tasks = manga.get("tasks") or []
    latest_task = tasks[0] if tasks else None
    if latest_task:
        status_code = str(latest_task.get("status") or "UNKNOWN")
        status_label = STATUS.get(status_code, status_code)
        task_short = str(latest_task.get("id") or "")[:8]
        extra = f"，共 {len(tasks)} 次任务" if len(tasks) > 1 else ""
        lines.append(f"• 状态：{escape(status_label)}（<code>{escape(task_short)}</code>{extra}）")
        if latest_task.get("progress") and status_code not in {"COMPLETED", "FAILED", "CANCELLED"}:
            lines.append(f"• 进度：{_bound_field(str(latest_task['progress']), 120)}")
        if latest_task.get("error") and status_code in {"FAILED", "RETRY_WAIT", "PAUSED_DISK", "CANCELLED"}:
            lines.append(f"• 提示：{_bound_field(str(latest_task['error']), 120)}")
    else:
        lines.append("• 状态：无任务记录")

    channel_str = str(channel_id).strip() if channel_id is not None else ""
    channel_msg_id = next((t.get("channel_message_id") for t in tasks if t.get("channel_message_id")), None)
    if channel_msg_id:
        if channel_str:
            link = channel_post_link(channel_str, channel_msg_id)
            lines.append(f'• 频道消息：<a href="{escape(link, quote=True)}">#{escape(str(channel_msg_id))}</a>')
        else:
            lines.append(f"• 频道消息：#{escape(str(channel_msg_id))}")

    if manga.get("created_at") is not None:
        lines.append(f"• 入库时间：{_format_timestamp(manga.get('created_at'))}")

    return "\n".join(lines)


def format_library_list(mangas: list[dict], channel_id: str = "", max_chars: int = 3500) -> list[str]:
    """Format all in-library manga entries into Telegram-safe HTML message chunks."""
    if not mangas:
        return ["📭 当前在库暂无任何漫画。"]

    entries = [_format_manga_entry(idx, manga, channel_id=channel_id) for idx, manga in enumerate(mangas, 1)]
    entry_budget = max(1, max_chars - 80)

    groups: list[list[str]] = []
    current: list[str] = []
    current_len = 0
    for entry in entries:
        entry_len = max(len(entry), _utf16_len(unescape(entry)))
        separator = 2 if current else 0
        if current and current_len + separator + entry_len > entry_budget:
            groups.append(current)
            current = [entry]
            current_len = entry_len
        else:
            current.append(entry)
            current_len += separator + entry_len
    if current:
        groups.append(current)

    total_pages = len(groups)
    total_count = len(mangas)
    messages: list[str] = []
    for page, group in enumerate(groups, 1):
        if total_pages == 1:
            header = f"📚 <b>在库漫画列表（共 {total_count} 本）</b>"
        else:
            header = f"📚 <b>在库漫画列表（共 {total_count} 本，第 {page}/{total_pages} 页）</b>"
        messages.append(header + "\n\n" + "\n\n".join(group))
    return messages
