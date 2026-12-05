import asyncio
import logging
import re
from html import escape
from pathlib import Path
from typing import Any

from aiogram import Bot

from hentai_telegram.domain.models import GALLERY_SOURCES, Manga, manga_display_id
from hentai_telegram.integrations.telegraph import warm_telegraph_preview
from hentai_telegram.providers.reference import GALLERY_ID, parse_gallery_reference

logger = logging.getLogger(__name__)


def _original_work_url(manga: Manga, source: str) -> str | None:
    source_id = str(manga.source_id).strip()
    if source in {"jmcomic", "jm"}:
        album_id = source_id[2:] if source_id.upper().startswith("JM") else source_id
        if re.fullmatch(GALLERY_ID, album_id):
            return f"https://18comic.vip/album/{album_id}/"
    elif source in GALLERY_SOURCES:
        reference = source_id if source == "nhentai" else next(
            (chapter.source_id for chapter in manga.chapters), ""
        )
        try:
            gallery_id, url = parse_gallery_reference(reference, source)
        except ValueError:
            return None
        if gallery_id == source_id:
            return url
    return None


def _bound_text(value: str, limit: int, default: str = "未知") -> str:
    clean = " ".join(str(value or "").split())
    if not clean:
        return default
    if len(clean) > limit:
        return clean[: limit - 1] + "…"
    return clean


def channel_post_link(channel_id: str | int, message_id: int) -> str:
    target = str(channel_id or "").strip()
    if target.startswith("@"):
        return f"https://t.me/{target[1:]}/{message_id}"
    try:
        num = int(target)
        if num < 0:
            pure = abs(num)
            if str(pure).startswith("100"):
                pure = int(str(pure)[3:])
            return f"https://t.me/c/{pure}/{message_id}"
    except (ValueError, TypeError):
        pass
    return f"https://t.me/{target}/{message_id}"


def _normalize_chat_target(chat_id: str | int | None) -> int | str | None:
    if chat_id is None or isinstance(chat_id, bool):
        return None
    if isinstance(chat_id, int):
        return chat_id
    target = str(chat_id).strip()
    if not target:
        return None
    if target.lstrip("-").isdigit() and target != "-":
        return int(target)
    return target


class ChannelPublisher:
    def __init__(
        self,
        bot: Bot,
        channel_id: str,
        *,
        cache_chat_id: str = "",
        prewarm_delay: float = 3.0,
    ):
        self.bot = bot
        self.channel_id = channel_id.strip()
        self.cache_chat_id = str(cache_chat_id or "").strip()
        self.prewarm_delay = max(0.0, float(prewarm_delay))

    async def verify_channel(self) -> dict:
        """Verify that the bot has admin rights and can post to the target channel."""
        if not self.channel_id:
            raise ValueError("未配置 TELEGRAM_CHANNEL_ID")

        target = int(self.channel_id) if self.channel_id.lstrip("-").isdigit() else self.channel_id
        chat = await self.bot.get_chat(target)
        if chat.type != "channel":
            raise ValueError(f"目标必须是频道 (Channel)，当前类型为: {chat.type}")

        me = await self.bot.get_me()
        member = await self.bot.get_chat_member(chat.id, me.id)
        if member.status not in {"creator", "administrator"}:
            raise ValueError("机器人不是该频道的管理员，请先将机器人添加到频道并设为管理员")
        if member.status == "administrator" and not getattr(member, "can_post_messages", False):
            raise ValueError("机器人缺少频道的『发布消息』(can_post_messages) 权限，请在频道管理设置中开启")

        can_delete = member.status == "creator" or bool(getattr(member, "can_delete_messages", False))
        return {
            "id": chat.id,
            "title": chat.title,
            "username": chat.username,
            "can_delete_messages": can_delete,
        }

    async def _prewarm_telegram_preview(
        self,
        prewarm_target: int | str,
        preview_url: str,
        link_preview_options: Any,
        delay: float,
    ) -> None:
        """Trigger Telegram's WebPage/Instant View scraper before posting to the public channel."""
        from aiogram.exceptions import TelegramRetryAfter

        prewarm_msg = None
        try:
            prewarm_msg = await self.bot.send_message(
                chat_id=prewarm_target,
                text=f"⏳ 正在预热频道 Instant View 预览...\n{preview_url}",
                disable_notification=True,
                link_preview_options=link_preview_options,
            )
            if delay > 0:
                await asyncio.sleep(delay)
        except TelegramRetryAfter as exc:
            wait_sec = min(max(int(exc.retry_after), 1), 15)
            logger.warning("prewarm_instant_view_rate_limited wait=%s", wait_sec)
            await asyncio.sleep(wait_sec)
        except Exception as exc:  # noqa: BLE001
            logger.warning("prewarm_instant_view_failed chat_id=%s url=%s error=%s", prewarm_target, preview_url, exc)
        finally:
            if prewarm_msg is not None and getattr(prewarm_msg, "message_id", None) is not None:
                try:
                    await self.bot.delete_message(chat_id=prewarm_target, message_id=prewarm_msg.message_id)
                except Exception as exc:  # noqa: BLE001
                    logger.debug("prewarm_cleanup_failed chat_id=%s error=%s", prewarm_target, exc)

    async def publish(
        self,
        manga: Manga,
        chapters: list[dict],
        cover_path: Path | None = None,
        *,
        prewarm_chat_id: int | str | None = None,
        http_session: Any | None = None,
        prewarm_delay: float | None = None,
    ) -> int:
        if not self.channel_id:
            raise ValueError("未配置 TELEGRAM_CHANNEL_ID，无法发布至频道")

        target = int(self.channel_id) if self.channel_id.lstrip("-").isdigit() else self.channel_id
        raw_source = getattr(manga, "source", None) or "jmcomic"
        source = raw_source.lower()
        if source in {"jmcomic", "jm"}:
            source_name = "JMComic"
        elif source in GALLERY_SOURCES:
            source_name = GALLERY_SOURCES[source][0]
        else:
            source_name = raw_source

        source_text = escape(source_name)
        if source_url := _original_work_url(manga, source):
            source_text = f'<a href="{escape(source_url, quote=True)}">{source_text}</a>'
        source_line = f"📖 来源:{source_text}"

        authors_text = escape(_bound_text(", ".join(manga.authors), 150, default="未知"))
        tags_text = escape(_bound_text(", ".join(manga.tags[:15]), 250, default="无"))
        title_text = escape(_bound_text(manga.title, 200, default="未知标题"))
        source_id_text = escape(manga_display_id(source, str(manga.source_id).strip()))

        metadata_lines = [
            f"📚 <b>{title_text}</b>",
            f"📝 作者：{authors_text}",
            f"🏷 标签：{tags_text}",
            f"🆔 漫画 ID：<code>{source_id_text}</code>",
            source_line,
        ]

        # Determine primary Telegraph URL to generate Instant View card
        preview_url = next(
            (
                str(ch["telegraph_url"]).strip()
                for ch in chapters
                if ch.get("telegraph_url") and str(ch["telegraph_url"]).strip().startswith(("http://", "https://"))
            ),
            None,
        )
        if not preview_url and manga.index_url and str(manga.index_url).strip().startswith(("http://", "https://")):
            preview_url = str(manga.index_url).strip()

        chapter_lines: list[str] = []
        # Include Telegraph URL entity in caption so single-chapter posts also bind preview + clickable fallback
        if len(chapters) <= 1 and preview_url:
            chapter_lines.append("")
            chapter_lines.append(f'⚡ <b>即时阅读</b>：<a href="{escape(preview_url, quote=True)}">Telegraph 全文阅读</a>')
        # Chapter links in text (for multi-chapter manga)
        elif len(chapters) > 1:
            chapter_lines.append("")
            chapter_lines.append("📑 <b>章节列表</b>：")
            if len(chapters) <= 12:
                for ch in chapters:
                    url = escape(ch.get("telegraph_url") or "#", quote=True)
                    ordinal = escape(str(ch.get("ordinal", 1)))
                    title = escape(_bound_text(str(ch.get("title", f"第 {ordinal} 话")), 80))
                    chapter_lines.append(f'• <a href="{url}">第 {ordinal} 话：{title}</a>')
            else:
                if manga.index_url:
                    idx_url = escape(manga.index_url, quote=True)
                    chapter_lines.append(f'• <a href="{idx_url}">📑 查看全本完整目录（共 {len(chapters)} 话）</a>')
                for ch in chapters[:5]:
                    url = escape(ch.get("telegraph_url") or "#", quote=True)
                    ordinal = escape(str(ch.get("ordinal", 1)))
                    title = escape(_bound_text(str(ch.get("title", f"第 {ordinal} 话")), 80))
                    chapter_lines.append(f'• <a href="{url}">第 {ordinal} 话：{title}</a>')
                chapter_lines.append("• ... （更多章节请查看完整目录）")
                for ch in chapters[-3:]:
                    url = escape(ch.get("telegraph_url") or "#", quote=True)
                    ordinal = escape(str(ch.get("ordinal", 1)))
                    title = escape(_bound_text(str(ch.get("title", f"第 {ordinal} 话")), 80))
                    chapter_lines.append(f'• <a href="{url}">第 {ordinal} 话：{title}</a>')

        # Safely constrain message length without dropping metadata lines or breaking HTML tags
        safe_lines = list(metadata_lines)
        current_len = sum(len(line) + 1 for line in safe_lines)
        limit = 3500
        for line in chapter_lines:
            line_len = len(line) + 1
            if current_len + line_len > limit:
                if manga.index_url:
                    idx_url = escape(manga.index_url, quote=True)
                    safe_lines.append(f'• <a href="{idx_url}">📑 更多章节详见全本目录...</a>')
                else:
                    safe_lines.append("• ... (更多章节请在线阅读)")
                break
            safe_lines.append(line)
            current_len += line_len

        caption = "\n".join(safe_lines)

        from aiogram.exceptions import (
            TelegramBadRequest,
            TelegramForbiddenError,
            TelegramRetryAfter,
        )
        from aiogram.types import LinkPreviewOptions

        link_preview_options = LinkPreviewOptions(
            is_disabled=preview_url is None,
            url=preview_url,
            prefer_large_media=True,
            show_above_text=True,
        )

        if preview_url:
            if http_session is not None and not await warm_telegraph_preview(http_session, preview_url):
                logger.warning("publish_telegraph_warm_incomplete url=%s", preview_url)
            prewarm_target = _normalize_chat_target(self.cache_chat_id) or _normalize_chat_target(prewarm_chat_id)
            if prewarm_target not in (None, 0) and prewarm_target != target:
                effective_delay = self.prewarm_delay if prewarm_delay is None else max(0.0, float(prewarm_delay))
                await self._prewarm_telegram_preview(
                    prewarm_target,
                    preview_url,
                    link_preview_options,
                    effective_delay,
                )

        for attempt in range(3):
            try:
                msg = await self.bot.send_message(
                    chat_id=target,
                    text=caption,
                    parse_mode="HTML",
                    link_preview_options=link_preview_options,
                )
                logger.info("manga_published_to_channel manga=%s message_id=%s", manga.source_id, msg.message_id)
                return msg.message_id
            except TelegramRetryAfter as exc:
                if attempt == 2:
                    raise
                wait_sec = min(max(int(exc.retry_after), 1) + 1, 60)
                logger.warning("publish_channel_rate_limited wait=%s attempt=%s", wait_sec, attempt)
                await asyncio.sleep(wait_sec)
            except (TelegramBadRequest, TelegramForbiddenError):
                raise
            except Exception as exc:
                if attempt == 2:
                    raise
                logger.warning("publish_channel_attempt_failed error=%s attempt=%s", exc, attempt)
                await asyncio.sleep(2)

        raise RuntimeError("发布到频道失败")
