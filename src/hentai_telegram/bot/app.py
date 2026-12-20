import asyncio
import json
import logging
import time
from datetime import datetime
from html import escape
from typing import Any

from aiogram import BaseMiddleware, Bot, Dispatcher, F, Router
from aiogram.exceptions import TelegramBadRequest, TelegramRetryAfter
from aiogram.filters import Command
from aiogram.types import (
    BufferedInputFile,
    CallbackQuery,
    InlineKeyboardButton,
    InlineKeyboardMarkup,
    Message,
    WebAppInfo,
)

from hentai_telegram.bot.access import parse_command
from hentai_telegram.bot.commands import configure_commands, configure_menu_buttons
from hentai_telegram.bot.presentation import (
    build_library_excel,
    describe_batch,
    describe_manga,
    describe_task,
    format_library_summary,
)
from hentai_telegram.db.store import Store
from hentai_telegram.domain.errors import JobError, SubmissionSkippedError
from hentai_telegram.domain.models import GALLERY_SOURCES, manga_display_id
from hentai_telegram.providers.reference import (
    GALLERY_HOSTS,
    looks_like_submission_reference,
    resolve_submission_reference,
)
from hentai_telegram.services.channel_push import ChannelPublisher, channel_post_link
from hentai_telegram.services.diagnostics import Diagnostics, redact_secrets
from hentai_telegram.services.tasks import TaskService

logger = logging.getLogger(__name__)
GALLERY_COMMANDS = {f"/{prefix.lower()}": source for source, (_, prefix) in GALLERY_SOURCES.items()}
GALLERY_COMMANDS["/nhentai"] = "nhentai"


def _batch_cancel_markup(batch_id: str) -> InlineKeyboardMarkup:
    return InlineKeyboardMarkup(
        inline_keyboard=[[
            InlineKeyboardButton(
                text="⏹ 取消本批剩余任务",
                callback_data=f"batch_cancel:{batch_id}",
            )
        ]]
    )
FORCE_FLAGS = frozenset({"force", "-f", "--force", "强制"})
MAX_BATCH_ITEMS = 100
BATCH_PROMPT_TTL_SECONDS = 600


def parse_batch_lines(text: str) -> tuple[list[tuple[str, bool]], bool]:
    """Parse newline-separated batch entries and per-line/global force flags."""
    items: list[tuple[str, bool]] = []
    batch_force = False
    for raw_line in (text or "").splitlines():
        stripped = raw_line.strip()
        if not stripped:
            continue
        tokens = stripped.split()
        if all(token.lower() in FORCE_FLAGS for token in tokens):
            batch_force = True
            continue
        line_force = any(token.lower() in FORCE_FLAGS for token in tokens)
        ref_tokens = [token for token in tokens if token.lower() not in FORCE_FLAGS]
        items.append((" ".join(ref_tokens), line_force))
    if batch_force:
        items = [(ref, True) for ref, _ in items]
    return items, batch_force


def _safe_error(exc: BaseException) -> str:
    return redact_secrets(exc)


def _format_channel_delete_line(res: dict) -> str:
    deleted = res["deleted_channel_msgs"]
    failed = res.get("failed_channel_msgs", 0)
    if failed:
        reason = res.get("channel_delete_reason") or "请检查 /channel 删除权限或在频道手动清理"
        return f"• <b>频道消息</b>：已删除 {deleted} 条（{failed} 条无法删除：{escape(reason)}）"
    return f"• <b>频道消息</b>：已删除 {deleted} 条"


def _tail_logs_html(logs: str, max_utf16: int = 3800, max_html: int = 3900) -> str:
    text = logs or ""
    if len(text.encode("utf-16-le")) // 2 > max_utf16:
        encoded = text.encode("utf-16-le")
        text = encoded[-(max_utf16 * 2):].decode("utf-16-le", errors="ignore")
    escaped = escape(text)
    while len(escaped) > max_html and text:
        cut = max(1, len(text) // 10)
        text = text[cut:]
        escaped = escape(text)
    return escaped


class AdminAuthorization(BaseMiddleware):
    def __init__(self, allowed_user_ids: frozenset[int]):
        self.allowed_user_ids = frozenset(allowed_user_ids or ())
        self.bot_username: str | None = None

    async def __call__(self, handler, event, data):
        user = getattr(event, "from_user", None)
        callback = isinstance(event, CallbackQuery)
        message = event.message if callback else event
        chat = getattr(message, "chat", None)

        if not user or user.is_bot or not chat:
            return
        if not callback and getattr(event, "sender_chat", None):
            return
        if chat.type != "private":
            return

        if not self.allowed_user_ids or user.id not in self.allowed_user_ids:
            if callback:
                await event.answer("⚠️ 仅管理员可用", show_alert=True)
            else:
                await message.answer("⚠️ 抱歉，本机器人为私有频道管理机器人，仅管理员可用。")
            return

        text = getattr(event, "text", "") or ""
        command, recipient, _ = parse_command(text)
        if command.startswith("/") and recipient:
            if self.bot_username is None:
                self.bot_username = (await data["bot"].get_me()).username or ""
            if recipient.lower() != self.bot_username.lower():
                return

        return await handler(event, data)


def create_dispatcher(
    service: TaskService,
    diagnostics: Diagnostics,
    publisher: ChannelPublisher,
    allowed_user_ids: frozenset[int],
    channel_id: str = "",
    s3_client=None,
    storage_root=None,
    telegraph=None,
    publish_delay: float = 15.0,
    updater=None,
    miniapp_url: str = "",
) -> Dispatcher:
    clean_miniapp_url = (miniapp_url or "").strip()
    router = Router()
    router.message.outer_middleware(AdminAuthorization(allowed_user_ids))
    router.callback_query.outer_middleware(AdminAuthorization(allowed_user_ids))
    pending_batch: dict[tuple[int, int], dict[str, Any]] = {}

    def _pop_pending_batch(chat_id: int, user_id: int) -> dict[str, Any] | None:
        now = time.monotonic()
        for key in [k for k, v in pending_batch.items() if v["expires_at"] < now]:
            pending_batch.pop(key, None)
        return pending_batch.pop((chat_id, user_id), None)

    class BatchPromptReset(BaseMiddleware):
        async def __call__(self, handler, event, data):
            text = getattr(event, "text", "") or ""
            command, _, _ = parse_command(text)
            if command.startswith("/") and command not in {"/batch", "/cancel"}:
                chat = getattr(event, "chat", None)
                user = getattr(event, "from_user", None)
                if chat and user:
                    pending_batch.pop((chat.id, user.id), None)
            return await handler(event, data)

    router.message.middleware(BatchPromptReset())

    @router.message(Command("start", "help"))
    async def start_handler(message: Message):
        text = (
            "🤖 <b>Hentai-Telegram 频道搬运机器人</b>\n\n"
            "本机器人负责将 JMComic、ExHentai、E-Hentai 和 nHentai 漫画抓取并转存至 <b>Telegraph (Instant View)</b>，最后自动发布到指定的 Telegram 频道。\n\n"
            "📌 <b>常用指令</b>：\n"
            "• <code>/check &lt;ID或链接&gt;</code>：检查漫画信息（仅查询，不下载或发布）\n"
            "• <code>/jm &lt;ID或链接&gt;</code>：抓取漫画并发布到频道\n"
            "• <code>/ex &lt;画廊链接&gt;</code>：将 ExHentai 画廊入库并发布到频道\n"
            "• <code>/eh &lt;画廊链接&gt;</code>：将公开的 E-Hentai 画廊入库并发布到频道\n"
            "• <code>/nh &lt;ID或画廊链接&gt;</code>：下载 nHentai 画廊并发布到频道\n"
            "• <code>/batch</code>：批量下载，输入指令后每行一个车牌号或链接（支持多图源混用）\n"
            "• <code>/panel</code>：打开 Telegram Mini App 可视化管理面板\n"
            "• <code>/rp &lt;ID或链接&gt;</code>：重新生成 Telegraph 页面并延迟发布到频道（防止 Instant View 未生成）\n"
            "• <code>/del &lt;ID或链接&gt;</code>：删除漫画（清理缓存、R2存储、Telegraph页面与频道消息）\n"
            "• <code>/tasks</code>：查看正在处理和排队的任务\n"
            "• <code>/cancel &lt;任务ID&gt;</code>：取消指定任务\n"
            "• <code>/retry &lt;任务ID&gt;</code>：重试失败的任务\n"
            "• <code>/channel</code>：检查目标频道状态与发布权限\n"
            "• <code>/status</code>：查看系统运行状态与任务统计\n"
            "• <code>/nodes</code>：查看下载节点状态（多节点调度）\n"
            "• <code>/logs</code>：查看最近系统日志\n"
            "• <code>/backup</code>：立即将当前所有漫画信息备份至 R2 对象存储\n"
            "• <code>/restore</code>：从 R2 对象存储恢复漫画库记录（迁移后恢复）\n"
            "• <code>/update</code>：自动拉取最新代码并重启机器人\n\n"
            "🛠 <b>调试指令</b>：\n"
            "• <code>/list</code>：导出所有在库漫画信息的 Excel 表格\n"
            "• <code>/delall</code>：移除在库的所有内容\n\n"
            "💡 <b>提示</b>：在私聊中直接发送漫画数字 ID 或链接（支持换行每行一条批量粘贴），机器人将自动为您入队！"
        )
        markup = None
        if clean_miniapp_url:
            markup = InlineKeyboardMarkup(
                inline_keyboard=[[
                    InlineKeyboardButton(text="🖥 打开管理面板", web_app=WebAppInfo(url=clean_miniapp_url))
                ]]
            )
        await message.answer(text, reply_markup=markup, parse_mode="HTML")

    @router.message(Command("panel", "app"))
    async def panel_handler(message: Message):
        if not clean_miniapp_url:
            await message.answer(
                "⚙️ <b>Mini App 管理面板尚未启用</b>\n\n"
                "请在 <code>.env</code> 中配置以下变量后重启服务：\n"
                "• <code>MINIAPP_ENABLED=true</code>\n"
                "• <code>MINIAPP_PUBLIC_URL=https://你的公网域名</code>",
                parse_mode="HTML",
            )
            return
        markup = InlineKeyboardMarkup(
            inline_keyboard=[[
                InlineKeyboardButton(text="🖥 打开管理面板", web_app=WebAppInfo(url=clean_miniapp_url))
            ]]
        )
        await message.answer(
            "🖥 <b>Hentai-Telegram 管理面板</b>\n"
            "点击下方按钮在 Telegram 内置窗口打开四页控制台（总览 / 批量下载 / 节点状态 / 漫画管理）。",
            reply_markup=markup,
            parse_mode="HTML",
        )

    @router.message(Command("check"))
    async def check_handler(message: Message):
        _, _, arg = parse_command(message.text or "")
        if not arg.strip():
            await message.answer(
                "请输入漫画 ID 或链接，例如：\n"
                "<code>/check 123456</code> 或 <code>/check JM123456</code>\n"
                "仅查询漫画信息，不会下载或发布。",
                parse_mode="HTML",
            )
            return

        reply = await message.answer("⏳ 正在检查漫画信息...")
        try:
            manga = await service.check(arg.strip(), message.from_user.id)
            text = describe_manga(manga)
        except (ValueError, JobError) as exc:
            text = f"❌ <b>检查失败</b>\n{escape(str(exc)[:500])}"
        except Exception:
            logger.exception("check_manga_failed")
            text = "❌ <b>检查失败</b>\n系统暂时无法查询漫画信息，请稍后重试。"
        await reply.edit_text(text, parse_mode="HTML")

    @router.message(Command("channel"))
    async def channel_handler(message: Message):
        msg = await message.answer("⏳ 正在检查目标频道状态与权限...")
        try:
            info = await publisher.verify_channel()
            delete_perm = (
                "已具备管理员删帖权限"
                if info.get("can_delete_messages", True)
                else "⚠️ 缺少『删除消息』(can_delete_messages) 权限（/del 可能无法删除频道消息）"
            )
            await msg.edit_text(
                f"✅ <b>频道检查正常</b>\n\n"
                f"• 频道名称：{escape(info.get('title', '未知'))}\n"
                f"• 频道 ID：<code>{info.get('id')}</code>\n"
                f"• 用户名：@{info.get('username') or '私有频道'}\n"
                f"• 发布权限：已具备管理员发帖权限\n"
                f"• 删帖权限：{delete_perm}",
                parse_mode="HTML",
            )
        except Exception as exc:  # noqa: BLE001
            await msg.edit_text(f"❌ <b>频道检查失败</b>\n\n原因：{escape(_safe_error(exc))}", parse_mode="HTML")

    @router.message(Command("status"))
    async def status_handler(message: Message):
        text = await diagnostics.status(message.from_user.id)
        await message.answer(text, parse_mode="HTML")

    @router.message(Command("nodes"))
    async def nodes_handler(message: Message):
        text = diagnostics.nodes_summary(message.from_user.id)
        markup = None
        if clean_miniapp_url:
            markup = InlineKeyboardMarkup(
                inline_keyboard=[[
                    InlineKeyboardButton(text="🖥 在面板管理节点", web_app=WebAppInfo(url=clean_miniapp_url))
                ]]
            )
        await message.answer(text, reply_markup=markup, parse_mode="HTML")

    @router.message(Command("logs"))
    async def logs_handler(message: Message):
        logs = diagnostics.recent_logs(message.from_user.id)
        await message.answer(f"<pre>{_tail_logs_html(logs)}</pre>", parse_mode="HTML")

    @router.message(Command("backup"))
    async def backup_command_handler(message: Message):
        status_msg = await message.answer("⏳ 正在将当前所有漫画信息备份到 R2 存储...", parse_mode="HTML")
        try:
            res = await service.backup_library_to_r2(message.from_user.id, s3_client=s3_client)
            await status_msg.edit_text(
                "✅ <b>漫画库已备份至 R2</b>\n\n"
                f"• <b>漫画数量</b>：{res['manga_count']} 本\n"
                f"• <b>存储路径</b>：<code>{escape(res['key'])}</code>",
                parse_mode="HTML",
            )
        except Exception as exc:  # noqa: BLE001
            await status_msg.edit_text(f"❌ <b>备份失败</b>\n原因：{escape(_safe_error(exc))}", parse_mode="HTML")

    @router.message(Command("restore"))
    async def restore_command_handler(message: Message):
        _, _, arg = parse_command(message.text or "")
        tokens = {tok.lower() for tok in arg.split() if tok.strip()}
        overwrite = bool(tokens & {"overwrite", "force", "-f", "--force", "覆盖"})
        status_msg = await message.answer("⏳ 正在从 R2 存储拉取并恢复漫画库信息...", parse_mode="HTML")
        try:
            res = await service.restore_library_from_r2(
                message.from_user.id,
                s3_client=s3_client,
                overwrite=overwrite,
            )
            await status_msg.edit_text(
                "✅ <b>R2 漫画库恢复完成</b>\n\n"
                f"• <b>备份总计</b>：{res['manga_count']} 本\n"
                f"• <b>本次恢复</b>：{res['imported_manga']} 本（{res['imported_chapters']} 话 / {res['imported_tasks']} 条任务）\n"
                f"• <b>已存在跳过</b>：{res['skipped_manga']} 本\n"
                f"• <b>来源路径</b>：<code>{escape(res['key'])}</code>",
                parse_mode="HTML",
            )
        except Exception as exc:  # noqa: BLE001
            await status_msg.edit_text(f"❌ <b>恢复失败</b>\n原因：{escape(_safe_error(exc))}", parse_mode="HTML")

    @router.message(Command("update"))
    async def update_command_handler(message: Message):
        if updater is None:
            await message.answer("⚠️ 当前运行模式未启用自动更新服务。", parse_mode="HTML")
            return
        _, _, arg = parse_command(message.text or "")
        tokens = {tok.lower() for tok in arg.split() if tok.strip()}
        force = bool(tokens & FORCE_FLAGS)
        status_msg = await message.answer("⏳ 正在检查更新...", parse_mode="HTML")
        last_status = ""

        async def _update_status(text: str) -> None:
            nonlocal last_status
            if text == last_status:
                return
            last_status = text
            try:
                await status_msg.edit_text(text, parse_mode="HTML")
            except (TelegramBadRequest, TelegramRetryAfter):
                pass

        try:
            res = await updater.run_update(
                chat_id=message.chat.id,
                message_id=status_msg.message_id,
                force=force,
                on_progress=_update_status,
            )
            if res.get("mode") == "command":
                output = redact_secrets(res.get("output") or "")
                extra = f"\n<pre>{_tail_logs_html(output)}</pre>" if output else ""
                await status_msg.edit_text(f"✅ <b>更新命令执行完成</b>{extra}", parse_mode="HTML")
                return
            if res.get("mode") == "host_trigger":
                new_short = escape(str(res.get("new_commit", ""))[:7] or "最新")
                await status_msg.edit_text(
                    f"✅ <b>宿主机更新完成</b>\n• 目标版本：<code>{new_short}</code>",
                    parse_mode="HTML",
                )
                return
            if not res.get("updated"):
                short_rev = escape(str(res.get("new_commit", ""))[:7] or "unknown")
                await status_msg.edit_text(
                    f"✅ <b>当前已是最新版本</b>\n• 当前提交：<code>{short_rev}</code>",
                    parse_mode="HTML",
                )
                return

            old_short = escape(str(res.get("old_commit", ""))[:7])
            new_short = escape(str(res.get("new_commit", ""))[:7])
            commits = res.get("commits") or []
            lines = [
                "✅ <b>代码更新成功</b>\n",
                f"• <b>版本变化</b>：<code>{old_short}</code> → <code>{new_short}</code>",
            ]
            if commits:
                lines.append("• <b>更新内容</b>：")
                for line in commits[:5]:
                    lines.append(f"  <code>{escape(line[:120])}</code>")
            if res.get("restarting"):
                lines.append("\n🔄 <b>正在重启机器人以应用更新...</b>")
            try:
                await status_msg.edit_text("\n".join(lines), parse_mode="HTML")
            except (TelegramBadRequest, TelegramRetryAfter):
                logger.debug("update_status_edit_skipped")
            if res.get("restarting"):
                await asyncio.sleep(0.3)
                updater.trigger_restart()
        except Exception as exc:  # noqa: BLE001
            await status_msg.edit_text(f"❌ <b>更新失败</b>\n原因：{escape(_safe_error(exc))}", parse_mode="HTML")

    @router.message(Command("tasks"))
    async def tasks_handler(message: Message):
        tasks = service.list_tasks(message.from_user.id, limit=10, active_only=True)
        if not tasks:
            markup = None
            if clean_miniapp_url:
                markup = InlineKeyboardMarkup(
                    inline_keyboard=[[
                        InlineKeyboardButton(text="🖥 打开管理面板", web_app=WebAppInfo(url=clean_miniapp_url))
                    ]]
                )
            await message.answer(
                "☕ 当前暂无正在运行或排队的任务。\n发送 <code>/jm &lt;ID&gt;</code> 开始下载！",
                reply_markup=markup,
                parse_mode="HTML",
            )
            return

        lines = [f"📋 <b>当前活动任务 ({len(tasks)})</b>\n"]
        buttons = []
        for t in tasks:
            source_id = manga_display_id(t.get("source", "jmcomic"), str(t.get("jm_id", "")))
            node_tag = (
                f" | 节点: {escape(str(t.get('assigned_node_name') or t['assigned_node_id']))}"
                if t.get("assigned_node_id")
                else ""
            )
            lines.append(f"• <code>{t['id'][:8]}</code> | {escape(source_id)} | {t['status']}{node_tag}")
            if t["progress"]:
                lines.append(f"  └ <i>{escape(t['progress'])}</i>")
            buttons.append([InlineKeyboardButton(text=f"⏹ 取消 {t['id'][:8]}", callback_data=f"cancel:{t['id']}")])
        if clean_miniapp_url:
            buttons.append([InlineKeyboardButton(text="🖥 打开管理面板", web_app=WebAppInfo(url=clean_miniapp_url))])

        markup = InlineKeyboardMarkup(inline_keyboard=buttons) if buttons else None
        await message.answer("\n".join(lines), reply_markup=markup, parse_mode="HTML")

    @router.message(Command("cancel"))
    async def cancel_command_handler(message: Message):
        _, _, arg = parse_command(message.text or "")
        pending = _pop_pending_batch(message.chat.id, message.from_user.id)
        if not arg.strip():
            if pending is not None:
                await message.answer("✅ 已退出批量下载输入模式。", parse_mode="HTML")
                return
            await message.answer("请输入任务 ID，例如：<code>/cancel 12345678</code>", parse_mode="HTML")
            return
        task_id = arg.strip()
        try:
            service.cancel(task_id, message.from_user.id)
            await message.answer(f"⏳ 已提交取消请求：<code>{escape(task_id)}</code>", parse_mode="HTML")
        except Exception as exc:  # noqa: BLE001
            await message.answer(f"❌ 取消失败: {escape(_safe_error(exc))}", parse_mode="HTML")

    @router.message(Command("retry"))
    async def retry_command_handler(message: Message):
        _, _, arg = parse_command(message.text or "")
        if not arg.strip():
            await message.answer("请输入任务 ID，例如：<code>/retry 12345678</code>", parse_mode="HTML")
            return
        task_id = arg.strip()
        try:
            new_task = service.retry(task_id, message.from_user.id)
            await message.answer(f"🔄 任务已重新入队：<code>{escape(new_task['id'])}</code>", parse_mode="HTML")
        except Exception as exc:  # noqa: BLE001
            await message.answer(f"❌ 重试失败: {escape(_safe_error(exc))}", parse_mode="HTML")

    @router.message(Command("rp"))
    async def rp_command_handler(message: Message):
        _, _, arg = parse_command(message.text or "")
        if not arg.strip():
            delay_label = int(publish_delay) if float(publish_delay).is_integer() else publish_delay
            await message.answer(
                "请输入要重新生成 Telegraph 页面的漫画 ID 或链接，例如：\n"
                "<code>/rp 123456</code>、<code>/rp NH123456</code> 或画廊链接\n"
                f"将从现有 Telegraph 页面提取图片重新生成（随机 UUID 路径 + 标题替换），等待 {delay_label}s 后重新发布到频道。",
                parse_mode="HTML",
            )
            return

        ref = arg.strip()
        status_msg = await message.answer(
            f"⏳ 正在准备重新生成 <code>{escape(ref)}</code> 的 Telegraph 页面...",
            parse_mode="HTML",
        )
        last_status = ""

        async def _update_status(text: str) -> None:
            nonlocal last_status
            if text == last_status:
                return
            last_status = text
            try:
                await status_msg.edit_text(text, parse_mode="HTML")
            except (TelegramBadRequest, TelegramRetryAfter):
                pass

        try:
            res = await service.republish_telegraph(
                reference=ref,
                user_id=message.from_user.id,
                publisher=publisher,
                channel_id=channel_id,
                telegraph_client=telegraph,
                chat_id=message.chat.id,
                publish_delay=publish_delay,
                on_progress=_update_status,
            )
            source_id = manga_display_id(res.get("source", "jmcomic"), res["source_id"])
            preview_url = escape(res["new_preview_url"], quote=True)
            lines = [
                "✅ <b>Telegraph 页面已重新生成并发布</b>\n",
                f"• <b>目标名称</b>：{escape(res['title'])}",
                f"• <b>漫画 ID</b>：<code>{escape(source_id)}</code>",
                f"• <b>新生成页面</b>：{res['new_telegraph_count']} 篇",
                f'• <b>阅读链接</b>：<a href="{preview_url}">点击预览</a>',
            ]
            if res.get("new_channel_message_id") and channel_id:
                post_link = escape(channel_post_link(channel_id, res["new_channel_message_id"]), quote=True)
                lines.append(f'• <b>频道消息</b>：<a href="{post_link}">查看新推文</a>')
            if res.get("deleted_channel_msgs") or res.get("failed_channel_msgs"):
                lines.append(_format_channel_delete_line(res).replace("频道消息", "旧频道消息"))
            if res.get("kept_old_telegraph"):
                lines.append("• <b>旧 Telegraph 页面</b>：因旧频道消息未能删除，已暂留防失效")
            elif res.get("deleted_telegraph_count"):
                lines.append(f"• <b>旧 Telegraph 页面</b>：已清空 {res['deleted_telegraph_count']} 篇")
            await status_msg.edit_text("\n".join(lines), parse_mode="HTML")
        except (ValueError, JobError) as exc:
            await status_msg.edit_text(f"❌ <b>重新生成失败</b>\n原因：{escape(_safe_error(exc))}", parse_mode="HTML")
        except Exception as exc:
            logger.exception("republish_telegraph_failed ref=%s", ref)
            await status_msg.edit_text(f"❌ <b>重新生成失败</b>\n原因：{escape(_safe_error(exc))}", parse_mode="HTML")

    @router.message(Command("del", "delete", "rm"))
    async def del_command_handler(message: Message):
        _, _, arg = parse_command(message.text or "")
        if not arg.strip():
            await message.answer(
                "请输入要删除的 JM 漫画 ID、E-Hentai、ExHentai、nHentai 画廊链接或 Telegraph 链接，例如：\n"
                "<code>/del 123456</code> 或 <code>/del https://exhentai.org/g/123456/0123456789/</code>",
                parse_mode="HTML",
            )
            return

        ref = arg.strip()
        status_msg = await message.answer(f"⏳ 正在移除 <code>{escape(ref)}</code> 及其缓存、R2 存储、Telegraph 页面与频道消息...", parse_mode="HTML")
        try:
            bot = message.bot
            res = await service.delete(
                reference=ref,
                user_id=message.from_user.id,
                bot=bot,
                channel_id=channel_id,
                s3_client=s3_client,
                storage_root=storage_root,
                telegraph_client=telegraph,
            )

            if res["source_id"] == "Telegraph":
                id_line = "• <b>类型</b>：Telegraph 独立页面"
            else:
                source_id = manga_display_id(res.get("source", "jmcomic"), res["source_id"])
                id_line = f"• <b>漫画 ID</b>：<code>{escape(source_id)}</code>"
            lines = [
                "🗑 <b>删除成功</b>\n",
                f"• <b>目标名称</b>：{escape(res['title'])}",
                id_line,
                f"• <b>Telegraph 页面</b>：已清空删除 {res['deleted_telegraph_count']} 篇",
                _format_channel_delete_line(res),
                f"• <b>R2 对象存储</b>：已清理 {res['deleted_r2_count']} 个文件",
                f"• <b>数据库记录</b>：已清理 {res['deleted_chapters']} 个章节 / {res['deleted_tasks']} 个任务",
            ]
            if not res["found_in_db"] and res["source_id"] != "Telegraph":
                lines.append("\n<i>（提示：该漫画此前未在数据库中登记或已被清理）</i>")

            await status_msg.edit_text("\n".join(lines), parse_mode="HTML")
        except Exception as exc:
            logger.exception("delete_manga_failed ref=%s", ref)
            await status_msg.edit_text(f"❌ <b>删除失败</b>\n原因：{escape(_safe_error(exc))}", parse_mode="HTML")

    @router.message(Command("list"))
    async def list_command_handler(message: Message):
        try:
            mangas = service.list_library(message.from_user.id)
            if not mangas:
                await message.answer("📭 当前在库暂无任何漫画。", parse_mode="HTML")
                return

            excel_bytes = await asyncio.to_thread(build_library_excel, mangas, channel_id=channel_id)
            filename = f"manga_library_{datetime.now().strftime('%Y%m%d_%H%M%S')}.xlsx"
            caption = format_library_summary(mangas)
            try:
                await message.answer_document(
                    document=BufferedInputFile(excel_bytes, filename=filename),
                    caption=caption,
                    parse_mode="HTML",
                )
            except TelegramRetryAfter as exc:
                await asyncio.sleep(min(exc.retry_after, 30))
                await message.answer_document(
                    document=BufferedInputFile(excel_bytes, filename=filename),
                    caption=caption,
                    parse_mode="HTML",
                )
        except ValueError as exc:
            await message.answer(f"❌ <b>查询失败</b>\n{escape(str(exc))}", parse_mode="HTML")
        except Exception:
            logger.exception("list_library_failed")
            await message.answer("❌ <b>查询失败</b>\n系统暂时无法导出在库漫画表格，请稍后重试。", parse_mode="HTML")

    @router.message(Command("delall"))
    async def delall_command_handler(message: Message):
        status_msg = await message.answer(
            "⏳ 正在移除在库的所有漫画、缓存、R2 存储、Telegraph 页面与频道消息...",
            parse_mode="HTML",
        )
        try:
            res = await service.delete_all(
                user_id=message.from_user.id,
                bot=message.bot,
                channel_id=channel_id,
                s3_client=s3_client,
                storage_root=storage_root,
                telegraph_client=telegraph,
            )
            if (
                res["deleted_manga_count"] == 0
                and res["deleted_local_files"] == 0
                and res["deleted_tasks"] == 0
            ):
                await status_msg.edit_text("📭 当前在库暂无任何可移除的内容。", parse_mode="HTML")
                return

            lines = [
                "🗑 <b>全部内容已移除</b>\n",
                f"• <b>移除漫画</b>：{res['deleted_manga_count']} 本",
                f"• <b>Telegraph 页面</b>：已清空删除 {res['deleted_telegraph_count']} 篇",
                _format_channel_delete_line(res),
                f"• <b>R2 对象存储</b>：已清理 {res['deleted_r2_count']} 个文件",
                f"• <b>本地缓存/临时文件</b>：已清理 {res['deleted_local_files']} 项",
                f"• <b>数据库记录</b>：已清理 {res['deleted_chapters']} 个章节 / {res['deleted_tasks']} 个任务",
            ]
            await status_msg.edit_text("\n".join(lines), parse_mode="HTML")
        except ValueError as exc:
            await status_msg.edit_text(f"❌ <b>全部删除失败</b>\n原因：{escape(str(exc))}", parse_mode="HTML")
        except Exception as exc:
            logger.exception("delete_all_manga_failed")
            await status_msg.edit_text(f"❌ <b>全部删除失败</b>\n原因：{escape(_safe_error(exc))}", parse_mode="HTML")


    @router.callback_query(F.data.startswith("cancel:"))
    async def cancel_callback(query: CallbackQuery):
        task_id = query.data.split(":", 1)[1]
        try:
            service.cancel(task_id, query.from_user.id)
            await query.answer("已请求取消任务", show_alert=True)
        except Exception as exc:  # noqa: BLE001
            await query.answer(f"取消失败: {_safe_error(exc)}"[:200], show_alert=True)

    @router.callback_query(F.data.startswith("batch_cancel:"))
    async def batch_cancel_callback(query: CallbackQuery):
        batch_id = query.data.split(":", 1)[1]
        try:
            count = service.cancel_batch(batch_id, query.from_user.id)
            if count:
                await query.answer(f"已请求取消 {count} 个未完成任务", show_alert=True)
            else:
                await query.answer("当前批次已无待取消任务", show_alert=True)
        except Exception as exc:  # noqa: BLE001
            await query.answer(f"取消失败: {_safe_error(exc)}"[:200], show_alert=True)

    @router.callback_query(F.data.startswith("retry:"))
    async def retry_callback(query: CallbackQuery):
        task_id = query.data.split(":", 1)[1]
        try:
            new_task = service.retry(task_id, query.from_user.id)
            await query.answer("任务已重新入队", show_alert=True)
            if query.message:
                await query.message.answer(f"🔄 任务已重新入队：<code>{escape(new_task['id'])}</code>", parse_mode="HTML")
        except Exception as exc:  # noqa: BLE001
            await query.answer(f"重试失败: {_safe_error(exc)}"[:200], show_alert=True)

    async def handle_submission(message: Message, reference: str, force: bool = False, *, gallery_source: str | None = None):
        ref_clean = reference.strip()
        text = (
            f"⏳ 正在查询 {GALLERY_SOURCES[gallery_source][0]} 画廊元数据..." if gallery_source else
            f"⏳ 正在查询漫画 <code>{escape(ref_clean)}</code> 元数据..."
        )
        reply = await message.answer(text, parse_mode="HTML")
        submission = {
            "reference": ref_clean,
            "user_id": message.from_user.id,
            "chat_id": message.chat.id,
            "message_id": reply.message_id,
            "force": force,
        }
        try:
            if gallery_source:
                task = await service.download_gallery(**submission, source=gallery_source)
            else:
                task = await service.download(**submission)
            cancel_btn = [[InlineKeyboardButton(text="⏹ 取消下载", callback_data=f"cancel:{task['id']}")]]
            await reply.edit_text(
                describe_task(task, channel_id),
                reply_markup=InlineKeyboardMarkup(inline_keyboard=cancel_btn),
                parse_mode="HTML",
            )
        except JobError as exc:
            logger.warning("submit_failed source=%s stage=metadata code=%s", gallery_source or "jmcomic", exc.code)
            await reply.edit_text(f"❌ <b>提交失败</b>\n{escape(str(exc))}", parse_mode="HTML")
        except ValueError as exc:
            await reply.edit_text(f"❌ <b>提交失败</b>\n{escape(str(exc))}", parse_mode="HTML")
        except Exception:
            logger.exception("submit_error gallery_source=%s", gallery_source)
            await reply.edit_text("❌ <b>提交失败</b>\n系统暂时无法提交任务，请稍后重试。", parse_mode="HTML")

    async def handle_batch_submission(
        message: Message,
        items: list[tuple[str, bool]],
        *,
        force: bool = False,
        gallery_source: str | None = None,
    ):
        total = len(items)
        if total > MAX_BATCH_ITEMS:
            await message.answer(
                f"❌ <b>批量数量超出上限</b>\n单次最多支持 {MAX_BATCH_ITEMS} 条，当前共 {total} 条，请分批发送。",
                parse_mode="HTML",
            )
            return

        reply = await message.answer(
            f"⏳ 正在解析并批量提交 <b>{total}</b> 个任务 (0/{total})...",
            parse_mode="HTML",
        )
        domains = service.domains if isinstance(getattr(service, "domains", None), tuple) else ()
        batch_items: list[dict[str, Any]] = []
        tasks_by_id: dict[str, dict[str, Any]] = {}
        seen_keys: set[tuple[str, str]] = set()
        queued_keys: set[tuple[str, str]] = set()
        last_progress_edit = time.monotonic()

        for idx, (raw_ref, item_force) in enumerate(items, 1):
            effective_force = force or item_force
            try:
                target_source, source_id, canonical_ref = resolve_submission_reference(
                    raw_ref,
                    gallery_source=gallery_source,
                    domains=domains,
                )
            except ValueError as exc:
                batch_items.append({
                    "raw": raw_ref[:120],
                    "source": gallery_source or "",
                    "source_id": "",
                    "title": "",
                    "state": "failed",
                    "task_id": None,
                    "reason": str(exc)[:200],
                })
            else:
                dedup_key = (target_source, source_id)
                if dedup_key in seen_keys and (dedup_key in queued_keys or not effective_force):
                    batch_items.append({
                        "raw": raw_ref[:120],
                        "source": target_source,
                        "source_id": source_id,
                        "title": "",
                        "state": "skipped",
                        "task_id": None,
                        "reason": "批内重复，已跳过",
                    })
                else:
                    seen_keys.add(dedup_key)
                    submission = {
                        "reference": canonical_ref,
                        "user_id": message.from_user.id,
                        "chat_id": message.chat.id,
                        "message_id": None,
                        "force": effective_force,
                    }
                    try:
                        if target_source in GALLERY_SOURCES:
                            task = await service.download_gallery(**submission, source=target_source)
                        else:
                            task = await service.download(**submission)
                        snap = json.loads(task["snapshot"]) if isinstance(task["snapshot"], str) else task["snapshot"]
                        tasks_by_id[task["id"]] = task
                        queued_keys.add(dedup_key)
                        batch_items.append({
                            "raw": raw_ref[:120],
                            "source": snap.get("source", target_source),
                            "source_id": str(snap.get("source_id", source_id)),
                            "title": str(snap.get("title", ""))[:200],
                            "state": "queued",
                            "task_id": task["id"],
                            "reason": "",
                        })
                    except SubmissionSkippedError as exc:
                        batch_items.append({
                            "raw": raw_ref[:120],
                            "source": target_source,
                            "source_id": source_id,
                            "title": "",
                            "state": "skipped",
                            "task_id": None,
                            "reason": str(exc)[:200],
                        })
                    except (JobError, ValueError) as exc:
                        if isinstance(exc, JobError):
                            logger.warning(
                                "batch_submit_failed source=%s stage=metadata code=%s",
                                target_source,
                                exc.code,
                            )
                        msg_str = str(exc)
                        is_skip = isinstance(exc, ValueError) and any(
                            marker in msg_str for marker in ("已完成并发布到频道", "已有正在处理的任务")
                        )
                        batch_items.append({
                            "raw": raw_ref[:120],
                            "source": target_source,
                            "source_id": source_id,
                            "title": "",
                            "state": "skipped" if is_skip else "failed",
                            "task_id": None,
                            "reason": msg_str[:200],
                        })
                    except Exception:
                        logger.exception("batch_submit_error source=%s", target_source)
                        batch_items.append({
                            "raw": raw_ref[:120],
                            "source": target_source,
                            "source_id": source_id,
                            "title": "",
                            "state": "failed",
                            "task_id": None,
                            "reason": "系统暂时无法提交任务，请稍后重试",
                        })

            if idx < total and time.monotonic() - last_progress_edit >= 1.5:
                queued_so_far = sum(1 for entry in batch_items if entry["state"] == "queued")
                skipped_so_far = sum(1 for entry in batch_items if entry["state"] == "skipped")
                failed_so_far = sum(1 for entry in batch_items if entry["state"] == "failed")
                try:
                    await reply.edit_text(
                        f"⏳ 正在解析并批量提交任务 ({idx}/{total})...\n"
                        f"• 已入队：{queued_so_far} | 跳过：{skipped_so_far} | 失败：{failed_so_far}",
                        parse_mode="HTML",
                    )
                except TelegramRetryAfter as exc:
                    await asyncio.sleep(min(exc.retry_after, 10))
                except Exception as exc:  # noqa: BLE001
                    logger.debug("batch_progress_edit_skipped error=%s", exc)
                last_progress_edit = time.monotonic()

        store = getattr(service, "store", None)
        if isinstance(store, Store):
            queued_ids = [entry["task_id"] for entry in batch_items if entry.get("task_id")]
            if queued_ids:
                tasks_by_id = store.get_tasks_by_ids(queued_ids)

        text, has_active = describe_batch(batch_items, tasks_by_id, channel_id)
        markup = None
        if isinstance(store, Store) and has_active:
            batch_row = store.create_batch(
                user_id=message.from_user.id,
                chat_id=message.chat.id,
                message_id=reply.message_id,
                items=batch_items,
                completed=False,
            )
            markup = _batch_cancel_markup(batch_row["id"])

        try:
            await reply.edit_text(text, reply_markup=markup, parse_mode="HTML")
        except TelegramRetryAfter as exc:
            await asyncio.sleep(min(exc.retry_after, 30))
            try:
                await reply.edit_text(text, reply_markup=markup, parse_mode="HTML")
            except (TelegramBadRequest, TelegramRetryAfter) as retry_exc:
                logger.debug("batch_final_edit_skipped error=%s", retry_exc)
        except TelegramBadRequest as exc:
            logger.debug("batch_final_edit_skipped error=%s", exc)

    @router.message(Command("batch"))
    async def batch_handler(message: Message):
        _, _, arg = parse_command(message.text or "")
        _pop_pending_batch(message.chat.id, message.from_user.id)
        items, batch_force = parse_batch_lines(arg)
        if not items:
            pending_batch[(message.chat.id, message.from_user.id)] = {
                "force": batch_force,
                "expires_at": time.monotonic() + BATCH_PROMPT_TTL_SECONDS,
            }
            force_note = "\n⚡ 当前已开启 <b>强制重下 (force)</b> 模式。" if batch_force else ""
            await message.answer(
                "📦 <b>批量下载</b>\n\n"
                "请发送要下载的车牌号或链接，<b>每行一个</b>（支持 JM / EX / EH / NH 混用）：\n"
                "<code>123456\n"
                "JM234567\n"
                "NH654321\n"
                "https://nhentai.net/g/654321/\n"
                "https://exhentai.org/g/123456/0123456789/\n"
                "https://e-hentai.org/g/123456/0123456789/</code>\n\n"
                "💡 也可直接在 <code>/batch</code> 后换行输入；在单行或末尾单独一行加 <code>force</code> 可强制重下。\n"
                f"发送 <code>/cancel</code> 可退出批量输入模式。{force_note}",
                parse_mode="HTML",
            )
            return
        await handle_batch_submission(message, items, force=batch_force, gallery_source=None)

    @router.message(Command("jm", "download", *(command[1:] for command in GALLERY_COMMANDS)))
    async def download_command_handler(message: Message):
        command, _, arg = parse_command(message.text or "")
        gallery_source = GALLERY_COMMANDS.get(command)
        items, batch_force = parse_batch_lines(arg)
        if not items:
            if gallery_source == "nhentai":
                usage = (
                    f"请输入 nHentai 画廊 ID 或链接，例如：\n<code>{command} 123456</code>\n"
                    f"支持换行每行一个批量输入，或使用 <code>/batch</code> 混用多个图源。"
                )
            elif gallery_source:
                name, _ = GALLERY_SOURCES[gallery_source]
                host = GALLERY_HOSTS[gallery_source]
                usage = (
                    f"请输入 {name} 画廊链接，例如：\n<code>{command} https://{host}/g/123456/0123456789/</code>\n"
                    f"支持换行每行一个批量输入，或使用 <code>/batch</code> 混用多个图源。"
                )
            else:
                usage = (
                    "请输入漫画 ID 或链接，例如：\n<code>/jm 123456</code>\n"
                    "如需强制重新抓取已完成的漫画：\n<code>/jm 123456 force</code>\n"
                    "支持换行每行一个批量输入，或使用 <code>/batch</code> 混用多个图源。"
                )
            await message.answer(usage, parse_mode="HTML")
            return
        if len(items) > 1:
            batch_source = gallery_source or "jmcomic"
            await handle_batch_submission(message, items, force=batch_force, gallery_source=batch_source)
            return
        ref, item_force = items[0]
        await handle_submission(message, ref, force=batch_force or item_force, gallery_source=gallery_source)

    @router.message(F.text)
    async def text_handler(message: Message):
        text = (message.text or "").strip()
        if text.startswith("/"):
            _pop_pending_batch(message.chat.id, message.from_user.id)
            return
        pending = _pop_pending_batch(message.chat.id, message.from_user.id)
        items, batch_force = parse_batch_lines(text)
        if pending is not None:
            if not items:
                await message.answer(
                    "❌ 未识别到漫画 ID 或链接。\n请重新发送 <code>/batch</code> 开始批量下载，或直接输入每行一个 ID/链接。",
                    parse_mode="HTML",
                )
                return
            await handle_batch_submission(
                message,
                items,
                force=batch_force or bool(pending.get("force")),
                gallery_source=None,
            )
            return

        if len(items) > 1:
            if any(looks_like_submission_reference(ref) for ref, _ in items):
                await handle_batch_submission(message, items, force=batch_force, gallery_source=None)
            return

        if not items:
            return
        # If admin pastes a number or supported url in private chat
        ref, item_force = items[0]
        force = batch_force or item_force
        domains = service.domains if isinstance(getattr(service, "domains", None), tuple) else ()
        try:
            resolved_source, _, canonical_ref = resolve_submission_reference(ref, domains=domains)
        except ValueError:
            resolved_source, canonical_ref = None, ref
        if resolved_source in GALLERY_SOURCES:
            await handle_submission(message, canonical_ref, force=force, gallery_source=resolved_source)
            return
        lower = ref.lower()
        if (
            resolved_source == "jmcomic"
            or looks_like_submission_reference(ref)
            or ref.isdigit()
            or lower.startswith("jm")
            or "comic" in lower
            or "album" in lower
            or "photo" in lower
            or "http" in lower
        ):
            await handle_submission(message, ref, force=force)

    dispatcher = Dispatcher()
    dispatcher.include_router(router)
    dispatcher.startup.register(configure_commands)

    async def _setup_menu_buttons(bot: Bot):
        await configure_menu_buttons(bot, allowed_user_ids, clean_miniapp_url)

    dispatcher.startup.register(_setup_menu_buttons)
    return dispatcher


async def progress_updater(bot: Bot, store, channel_id: str):
    """Background task to update progress messages in admin chats."""
    last_text: dict[str, str] = {}
    last_batch_text: dict[str, str] = {}
    completed_tasks: dict[str, None] = {}

    while True:
        try:
            # 1. Update active tasks
            active_tasks = store.tasks(limit=30, active_only=True)
            active_ids = {t["id"] for t in active_tasks}
            for stale_id in [tid for tid in last_text if tid not in active_ids]:
                del last_text[stale_id]

            for task in active_tasks:
                completed_tasks.pop(task["id"], None)
                if not task.get("message_id") or not task.get("chat_id"):
                    continue
                text = describe_task(task, channel_id)
                if last_text.get(task["id"]) == text:
                    continue
                try:
                    cancel_btn = [[InlineKeyboardButton(text="⏹ 取消下载", callback_data=f"cancel:{task['id']}")]]
                    await bot.edit_message_text(
                        text=text,
                        chat_id=task["chat_id"],
                        message_id=task["message_id"],
                        reply_markup=InlineKeyboardMarkup(inline_keyboard=cancel_btn),
                        parse_mode="HTML",
                    )
                    last_text[task["id"]] = text
                except TelegramRetryAfter as exc:
                    await asyncio.sleep(min(exc.retry_after, 30))
                    break
                except TelegramBadRequest as exc:
                    if "message is not modified" in str(exc).lower():
                        last_text[task["id"]] = text
                except Exception as exc:  # noqa: BLE001
                    logger.debug("task_progress_edit_failed task=%s error=%s", task["id"], exc)

            # 2. Update recently finished tasks once
            for task in store.tasks(limit=20):
                if task["id"] in completed_tasks:
                    continue
                if task["status"] in {"COMPLETED", "FAILED", "CANCELLED"}:
                    if task.get("message_id") and task.get("chat_id"):
                        text = describe_task(task, channel_id)
                        try:
                            retry_btn = []
                            if task["status"] == "FAILED":
                                retry_btn = [[InlineKeyboardButton(text="🔄 重试任务", callback_data=f"retry:{task['id']}")]]
                            await bot.edit_message_text(
                                text=text,
                                chat_id=task["chat_id"],
                                message_id=task["message_id"],
                                reply_markup=InlineKeyboardMarkup(inline_keyboard=retry_btn) if retry_btn else None,
                                parse_mode="HTML",
                            )
                        except Exception as exc:  # noqa: BLE001
                            logger.debug("task_final_edit_failed task=%s error=%s", task["id"], exc)
                    completed_tasks[task["id"]] = None
                    if len(completed_tasks) > 200:
                        completed_tasks.pop(next(iter(completed_tasks)))

            # 3. Update active batch summary messages
            active_batches = store.active_batches(limit=20) if hasattr(store, "active_batches") else []
            active_batch_ids = {b["id"] for b in active_batches}
            for stale_bid in [bid for bid in last_batch_text if bid not in active_batch_ids]:
                del last_batch_text[stale_bid]

            for batch in active_batches:
                if batch.get("submit_state") == "SUBMITTING":
                    continue
                try:
                    items = json.loads(batch["items"]) if isinstance(batch["items"], str) else batch["items"]
                except (TypeError, ValueError, json.JSONDecodeError):
                    logger.warning("progress_updater_invalid_batch_items batch=%s", batch.get("id"))
                    store.mark_batch_completed(batch["id"])
                    continue
                if not isinstance(items, list):
                    store.mark_batch_completed(batch["id"])
                    continue
                task_ids = [item["task_id"] for item in items if item.get("task_id")]
                tasks_by_id = store.get_tasks_by_ids(task_ids)
                text, has_active = describe_batch(items, tasks_by_id, channel_id)
                if not batch.get("message_id") or not batch.get("chat_id"):
                    if not has_active:
                        store.mark_batch_completed(batch["id"])
                    continue
                markup = _batch_cancel_markup(batch["id"]) if has_active else None
                render_key = f"{int(has_active)}:{text}"
                if last_batch_text.get(batch["id"]) != render_key:
                    try:
                        await bot.edit_message_text(
                            text=text,
                            chat_id=batch["chat_id"],
                            message_id=batch["message_id"],
                            reply_markup=markup,
                            parse_mode="HTML",
                        )
                        last_batch_text[batch["id"]] = render_key
                    except TelegramRetryAfter as exc:
                        await asyncio.sleep(min(exc.retry_after, 30))
                        break
                    except TelegramBadRequest as exc:
                        err_low = str(exc).lower()
                        if "message is not modified" in err_low:
                            last_batch_text[batch["id"]] = render_key
                        elif (
                            not has_active
                            or "message to edit not found" in err_low
                            or "message can't be edited" in err_low
                            or "chat not found" in err_low
                        ):
                            store.mark_batch_completed(batch["id"])
                            last_batch_text.pop(batch["id"], None)
                            continue
                    except Exception as exc:  # noqa: BLE001
                        logger.debug("batch_updater_edit_failed batch=%s error=%s", batch["id"], exc)
                if not has_active and last_batch_text.get(batch["id"]) == render_key:
                    store.mark_batch_completed(batch["id"])
                    last_batch_text.pop(batch["id"], None)
        except Exception as exc:  # noqa: BLE001
            logger.warning("progress_updater_exception: %s", exc)

        await asyncio.sleep(3)
