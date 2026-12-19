import io
import json
import re
from datetime import datetime
from html import escape, unescape
from typing import Any

from openpyxl import Workbook
from openpyxl.styles import Alignment, Font, PatternFill
from openpyxl.utils import get_column_letter

from hentai_telegram.domain.models import GALLERY_SOURCES, Manga, manga_display_id
from hentai_telegram.services.channel_push import channel_post_link

STATUS = {
    "QUEUED": "⏳ 排队中",
    "DOWNLOADING": "📥 正在下载图片",
    "UPLOADING": "☁️ 正在转存至 Telegraph",
    "READY_TO_PUBLISH": "📦 图片已传完，等待发布",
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


def _format_timestamp(value: Any) -> str:
    try:
        return datetime.fromtimestamp(float(value)).strftime("%Y-%m-%d %H:%M:%S")
    except (TypeError, ValueError, OSError, OverflowError):
        return "未知"


_EXCEL_CONTROL_CHARS = re.compile(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]")


def _sanitize_excel_text(value: Any, limit: int = 32000) -> str:
    if value is None:
        return ""
    cleaned = _EXCEL_CONTROL_CHARS.sub("", str(value))
    if len(cleaned) > limit:
        cleaned = cleaned[:limit - 1] + "…"
    return cleaned


def _chapter_page_count(chapter: dict) -> int:
    raw_pages = chapter.get("pages")
    if not raw_pages:
        return 0
    try:
        parsed_pages = json.loads(raw_pages) if isinstance(raw_pages, str) else raw_pages
    except json.JSONDecodeError:
        return 0
    return len(parsed_pages) if isinstance(parsed_pages, list) else 0


def _display_width(text: str) -> int:
    first_line = text.split("\n", 1)[0]
    return sum(2 if ord(ch) > 0x7F else 1 for ch in first_line)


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

    node_label = task.get("assigned_node_name") or task.get("assigned_node_id")
    if node_label:
        lines.append(f"🖥 执行节点：{escape(str(node_label))}")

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


_HTML_TAG_RE = re.compile(r"<[^>]+>")
_BATCH_STATUS_EMOJI = {
    "QUEUED": "⏳",
    "DOWNLOADING": "📥",
    "UPLOADING": "☁️",
    "READY_TO_PUBLISH": "📦",
    "PUBLISHING": "📢",
    "RETRY_WAIT": "🔄",
    "PAUSED_DISK": "⏸",
    "CANCEL_REQUESTED": "⏳",
    "COMPLETED": "✅",
    "FAILED": "❌",
    "CANCELLED": "🚫",
}


def _single_line_field(value: str, limit: int, default: str = "未知") -> str:
    cleaned = " ".join(str(value or "").split())
    return _bound_field(cleaned, limit, default)


def _fits_telegram_html(text: str, max_utf16: int = 3800, max_html: int = 4000) -> bool:
    if len(text) > max_html:
        return False
    plain = unescape(_HTML_TAG_RE.sub("", text))
    return len(plain.encode("utf-16-le")) // 2 <= max_utf16


def describe_batch(
    items: list[dict],
    tasks_by_id: dict[str, dict],
    channel_id: str | int = "",
) -> tuple[str, bool]:
    """Render a bounded HTML batch status summary and return (html_text, has_active)."""
    total = len(items)
    queued_total = 0
    skipped_total = 0
    submit_failed_total = 0

    completed_count = 0
    active_count = 0
    failed_task_count = 0
    cancelled_count = 0
    deleted_count = 0

    channel_str = str(channel_id).strip() if channel_id is not None else ""
    rendered_entries: list[tuple[int, int, str]] = []

    for idx, item in enumerate(items, 1):
        state = item.get("state")
        if state == "skipped":
            skipped_total += 1
            label = (
                manga_display_id(item["source"], str(item["source_id"]))
                if item.get("source") and item.get("source_id")
                else str(item.get("raw") or "")
            )
            reason = _single_line_field(str(item.get("reason") or "已跳过"), 60, "已跳过")
            line = f"{idx}. ⏭ <code>{_single_line_field(label, 40, '?')}</code> — {reason}"
            rendered_entries.append((2, idx, line))
            continue

        if state == "failed":
            submit_failed_total += 1
            label = (
                manga_display_id(item["source"], str(item["source_id"]))
                if item.get("source") and item.get("source_id")
                else str(item.get("raw") or "")
            )
            reason = _single_line_field(str(item.get("reason") or "提交失败"), 60, "提交失败")
            line = f"{idx}. ❌ <code>{_single_line_field(label, 40, '?')}</code> — {reason}"
            rendered_entries.append((0, idx, line))
            continue

        queued_total += 1
        task_id = str(item.get("task_id") or "")
        task = tasks_by_id.get(task_id)
        source = (task or {}).get("source") or item.get("source") or "jmcomic"
        source_id = str((task or {}).get("jm_id") or item.get("source_id") or "")
        display_id = manga_display_id(source, source_id) if source_id else str(item.get("raw") or "")
        id_html = f"<code>{_single_line_field(display_id, 24, '?')}</code>"

        raw_title = (task or {}).get("title") or item.get("title") or ""
        if not raw_title and task and task.get("snapshot"):
            try:
                snap = json.loads(task["snapshot"]) if isinstance(task["snapshot"], str) else task["snapshot"]
                raw_title = snap.get("title") or ""
            except (TypeError, ValueError, json.JSONDecodeError):
                raw_title = ""
        title_part = f" 《{_single_line_field(str(raw_title), 32)}》" if str(raw_title).strip() else ""

        if task is None:
            deleted_count += 1
            line = f"{idx}. 🗑 {id_html}{title_part} — 任务记录已清理"
            rendered_entries.append((2, idx, line))
            continue

        status = str(task.get("status") or "QUEUED")
        if status == "COMPLETED":
            completed_count += 1
            if task.get("channel_message_id") and channel_str:
                link = channel_post_link(channel_str, task["channel_message_id"])
                detail = f'<a href="{escape(link, quote=True)}">查看频道推文</a>'
            else:
                detail = "已发布到频道"
            line = f"{idx}. ✅ {id_html}{title_part} — {detail}"
            rendered_entries.append((2, idx, line))
        elif status == "FAILED":
            failed_task_count += 1
            err = _single_line_field(str(task.get("error") or "任务失败"), 60, "任务失败")
            line = f"{idx}. ❌ {id_html}{title_part} — {err}"
            rendered_entries.append((0, idx, line))
        elif status == "CANCELLED":
            cancelled_count += 1
            line = f"{idx}. 🚫 {id_html}{title_part} — 已取消"
            rendered_entries.append((2, idx, line))
        else:
            active_count += 1
            emoji = _BATCH_STATUS_EMOJI.get(status, "⏳")
            if status == "QUEUED" and task_id:
                detail = f"排队中 (<code>{escape(task_id[:8])}</code>)"
            else:
                node_label = task.get("assigned_node_name") or task.get("assigned_node_id")
                node_prefix = f"[{node_label}] " if node_label else ""
                detail = _single_line_field(
                    node_prefix + str(task.get("progress") or STATUS.get(status, status)),
                    60,
                    STATUS.get(status, status),
                )
            priority = 1 if status == "QUEUED" else 0
            line = f"{idx}. {emoji} {id_html}{title_part} — {detail}"
            rendered_entries.append((priority, idx, line))

    has_active = active_count > 0
    if has_active:
        heading = "📦 <b>批量下载任务进行中</b>"
    elif queued_total > 0 and completed_count == queued_total and failed_task_count == 0 and cancelled_count == 0:
        heading = "✅ <b>批量下载全部完成</b>"
    elif queued_total == 0:
        heading = "📦 <b>批量下载提交完成</b>"
    else:
        heading = "📦 <b>批量下载任务已结束</b>"

    submit_parts = [f"共 {total} 条", f"入队 {queued_total}"]
    if skipped_total:
        submit_parts.append(f"跳过 {skipped_total}")
    if submit_failed_total:
        submit_parts.append(f"提交失败 {submit_failed_total}")

    header_lines = [heading, "", f"• <b>提交统计</b>：{' | '.join(submit_parts)}"]
    if queued_total > 0:
        exec_parts = [f"已完成 {completed_count}/{queued_total}"]
        if active_count:
            exec_parts.append(f"进行/排队 {active_count}")
        if failed_task_count:
            exec_parts.append(f"执行失败 {failed_task_count}")
        if cancelled_count:
            exec_parts.append(f"已取消 {cancelled_count}")
        if deleted_count:
            exec_parts.append(f"已清理 {deleted_count}")
        header_lines.append(f"• <b>执行进度</b>：{' | '.join(exec_parts)}")

    header_block = "\n".join(header_lines)
    all_lines = [line for _, _, line in rendered_entries]
    full_text = f"{header_block}\n\n" + "\n".join(all_lines) if all_lines else header_block
    if _fits_telegram_html(full_text):
        return full_text, has_active

    chosen: list[tuple[int, str]] = []
    for _, idx, line in sorted(rendered_entries, key=lambda entry: (entry[0], entry[1])):
        trial = sorted([*chosen, (idx, line)], key=lambda entry: entry[0])
        omitted = total - len(trial)
        footer = f"\n\n<i>…另有 {omitted} 项未展开，请使用 /tasks 或 /list 查看</i>" if omitted > 0 else ""
        candidate = f"{header_block}\n\n" + "\n".join(entry[1] for entry in trial) + footer
        if _fits_telegram_html(candidate):
            chosen.append((idx, line))

    if not chosen:
        return f"{header_block}\n\n<i>（条目过多，请使用 /tasks 或 /list 查看详情）</i>", has_active

    chosen.sort(key=lambda entry: entry[0])
    omitted = total - len(chosen)
    footer = f"\n\n<i>…另有 {omitted} 项未展开，请使用 /tasks 或 /list 查看</i>" if omitted > 0 else ""
    return f"{header_block}\n\n" + "\n".join(entry[1] for entry in chosen) + footer, has_active


def format_library_summary(mangas: list[dict]) -> str:
    total_manga = len(mangas)
    total_chapters = sum(len(m.get("chapters") or []) for m in mangas)
    completed = 0
    active = 0
    failed_or_cancelled = 0
    no_task = 0
    for manga in mangas:
        tasks = manga.get("tasks") or []
        status_code = str(tasks[0].get("status") or "") if tasks else ""
        if status_code == "COMPLETED":
            completed += 1
        elif status_code in {"FAILED", "CANCELLED"}:
            failed_or_cancelled += 1
        elif status_code:
            active += 1
        else:
            no_task += 1

    parts = [f"已完成 {completed}", f"进行中 {active}", f"失败/取消 {failed_or_cancelled}"]
    if no_task:
        parts.append(f"无任务 {no_task}")
    return (
        "📚 <b>在库漫画清单已导出</b>\n"
        f"• 在库总数：{total_manga} 本（共 {total_chapters} 个章节）\n"
        f"• 状态统计：{' | '.join(parts)}"
    )


def _populate_sheet(ws, headers: list[str], rows: list[list[Any]], link_cols: set[int]):
    header_font = Font(bold=True, color="FFFFFF")
    header_fill = PatternFill(fill_type="solid", start_color="1F4E78", end_color="1F4E78")
    header_align = Alignment(horizontal="center", vertical="center")
    cell_align = Alignment(vertical="center")
    link_font = Font(color="0563C1", underline="single")

    col_widths = [_display_width(h) for h in headers]
    for col_idx, header in enumerate(headers, 1):
        cell = ws.cell(row=1, column=col_idx, value=header)
        cell.font = header_font
        cell.fill = header_fill
        cell.alignment = header_align
    ws.row_dimensions[1].height = 22

    for row_idx, row_values in enumerate(rows, 2):
        for col_idx, raw_val in enumerate(row_values, 1):
            cell = ws.cell(row=row_idx, column=col_idx)
            cell.alignment = cell_align
            if isinstance(raw_val, int) and not isinstance(raw_val, bool):
                cell.value = raw_val
                col_widths[col_idx - 1] = max(col_widths[col_idx - 1], len(str(raw_val)))
            else:
                text = _sanitize_excel_text(raw_val)
                cell.value = text
                cell.data_type = "s"
                col_widths[col_idx - 1] = max(col_widths[col_idx - 1], _display_width(text))
                if (
                    col_idx in link_cols
                    and text.startswith(("http://", "https://"))
                    and "\n" not in text
                    and len(text) <= 2000
                ):
                    cell.hyperlink = text
                    cell.font = link_font

    ws.freeze_panes = "A2"
    ws.auto_filter.ref = f"A1:{get_column_letter(len(headers))}{max(1, len(rows) + 1)}"
    for col_idx, width in enumerate(col_widths, 1):
        ws.column_dimensions[get_column_letter(col_idx)].width = min(max(width + 3, 10), 50)


def build_library_excel(mangas: list[dict], channel_id: str = "") -> bytes:
    """Export all in-library manga and chapter details to an Excel (.xlsx) workbook."""
    wb = Workbook()
    manga_sheet = wb.active
    manga_sheet.title = "在库漫画"
    chapter_sheet = wb.create_sheet(title="章节明细")

    channel_str = str(channel_id).strip() if channel_id is not None else ""
    manga_headers = [
        "序号",
        "漫画ID",
        "来源",
        "标题",
        "作者",
        "标签",
        "章节数",
        "已上传章节",
        "总页数",
        "状态",
        "状态码",
        "Telegraph链接",
        "频道消息链接",
        "最新任务ID",
        "任务次数",
        "进度/错误",
        "数据库ID",
        "原始ID",
        "入库时间",
    ]
    chapter_headers = [
        "漫画数据库ID",
        "漫画ID",
        "漫画标题",
        "章节序号",
        "章节ID",
        "章节标题",
        "页数",
        "章节状态",
        "Telegraph链接",
    ]

    manga_rows: list[list[Any]] = []
    chapter_rows: list[list[Any]] = []

    for idx, manga in enumerate(mangas, 1):
        source = str(manga.get("source") or "jmcomic").strip()
        source_id = str(manga.get("source_id") or "").strip()
        display_id = manga_display_id(source.lower(), source_id)
        source_name = _source_label(source)
        title = str(manga.get("title") or "").strip() or "未知"
        authors = "、".join(_decode_json_list(manga.get("authors"))) or "未知"
        tags = "、".join(_decode_json_list(manga.get("tags"))) or "暂无"

        chapters = manga.get("chapters") or []
        uploaded_urls = [str(ch["telegraph_url"]).strip() for ch in chapters if ch.get("telegraph_url")]
        total_pages = sum(_chapter_page_count(ch) for ch in chapters)

        index_url = str(manga.get("index_url") or "").strip()
        if index_url:
            telegraph_cell = index_url
        elif len(uploaded_urls) == 1:
            telegraph_cell = uploaded_urls[0]
        else:
            telegraph_cell = "\n".join(uploaded_urls)

        tasks = manga.get("tasks") or []
        latest_task = tasks[0] if tasks else None
        if latest_task:
            status_code = str(latest_task.get("status") or "UNKNOWN")
            status_label = STATUS.get(status_code, status_code)
            latest_task_id = str(latest_task.get("id") or "")
            note = str(latest_task.get("error") or latest_task.get("progress") or "")
        else:
            status_code = ""
            status_label = "无任务记录"
            latest_task_id = ""
            note = ""

        channel_msg_id = next((t.get("channel_message_id") for t in tasks if t.get("channel_message_id")), None)
        if channel_msg_id:
            channel_cell = channel_post_link(channel_str, channel_msg_id) if channel_str else f"#{channel_msg_id}"
        else:
            channel_cell = ""

        created_text = _format_timestamp(manga.get("created_at")) if manga.get("created_at") is not None else "未知"
        db_id = manga.get("id")

        manga_rows.append([
            idx,
            display_id,
            source_name,
            title,
            authors,
            tags,
            len(chapters),
            len(uploaded_urls),
            total_pages,
            status_label,
            status_code,
            telegraph_cell,
            channel_cell,
            latest_task_id,
            len(tasks),
            note,
            db_id if isinstance(db_id, int) else str(db_id or ""),
            source_id,
            created_text,
        ])

        for ch in chapters:
            ordinal = ch.get("ordinal")
            chapter_rows.append([
                db_id if isinstance(db_id, int) else str(db_id or ""),
                display_id,
                title,
                ordinal if isinstance(ordinal, int) else str(ordinal or ""),
                str(ch.get("source_id") or ""),
                str(ch.get("title") or ""),
                _chapter_page_count(ch),
                str(ch.get("status") or ""),
                str(ch.get("telegraph_url") or "").strip(),
            ])

    _populate_sheet(manga_sheet, manga_headers, manga_rows, link_cols={12, 13})
    _populate_sheet(chapter_sheet, chapter_headers, chapter_rows, link_cols={9})

    output = io.BytesIO()
    wb.save(output)
    return output.getvalue()
