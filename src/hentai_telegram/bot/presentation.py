import json
from html import escape

from hentai_telegram.domain.models import Manga, manga_display_id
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


def describe_manga(manga: Manga) -> str:
    """Render a bounded metadata preview with escaped provider text."""
    def field(value: str, limit: int) -> str:
        value = value.strip()
        if len(value) > limit:
            value = value[:limit - 1] + "…"
        return escape(value or "未知")

    lines = [
        "📖 <b>漫画信息</b>",
        f"• 标题：<b>{field(manga.title, 200)}</b>",
        f"• 漫画 ID：<code>JM{field(manga.source_id, 16)}</code>",
        f"• 作者：{field('、'.join(manga.authors), 200)}",
        f"• 标签：{field('、'.join(manga.tags) or '暂无', 300)}",
        f"• 章节数：{len(manga.chapters)}",
    ]
    if manga.chapters:
        lines.extend(["", "📚 <b>章节预览</b>"])
        for chapter in manga.chapters[:10]:
            lines.append(f"• {chapter.ordinal}. {field(chapter.title, 100)}")
        if len(manga.chapters) > 10:
            lines.append(f"…另有 {len(manga.chapters) - 10} 个章节")
    lines.extend(["", "ℹ️ 仅查询信息，未创建下载或发布任务。"])
    return "\n".join(lines)


def describe_task(task: dict, channel_id: str = "") -> str:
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

    if task.get("channel_message_id") and channel_id:
        link = channel_post_link(channel_id, task["channel_message_id"])
        lines.append(f'📢 频道消息：<a href="{escape(link, quote=True)}">点击查看频道推文</a>')

    if task.get("error"):
        lines.append(f"⚠️ 提示：{escape(str(task['error']))}")

    lines.extend([
        "",
        f"🔖 任务编号：<code>{escape(str(task['id']))}</code>",
    ])
    return "\n".join(lines)
