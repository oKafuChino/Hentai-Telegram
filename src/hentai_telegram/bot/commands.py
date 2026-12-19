import logging

from aiogram import Bot
from aiogram.exceptions import TelegramAPIError
from aiogram.types import (
    BotCommand,
    BotCommandScopeAllGroupChats,
    BotCommandScopeAllPrivateChats,
    BotCommandScopeDefault,
)

logger = logging.getLogger(__name__)

COMMANDS = (
    ("start", "启动并查看使用说明"),
    ("help", "使用帮助与指令说明"),
    ("check", "检查漫画信息：/check 123456"),
    ("jm", "下载并发布到频道：/jm 123456"),
    ("ex", "下载 ExHentai 画廊：/ex 链接"),
    ("eh", "下载公开 E-Hentai 画廊：/eh 链接"),
    ("nh", "下载 nHentai 画廊：/nh 123456"),
    ("batch", "批量下载：/batch 后每行一个 ID 或链接"),
    ("rp", "重新生成 Telegraph 页面：/rp 123456"),
    ("del", "删除指定漫画：/del 123456"),
    ("list", "导出所有在库漫画 Excel 表格（调试）"),
    ("delall", "移除在库的所有内容（调试）"),
    ("tasks", "查看当前任务列表"),
    ("cancel", "取消任务：/cancel 任务ID"),
    ("retry", "重试任务：/retry 任务ID"),
    ("channel", "检查目标频道状态与权限"),
    ("status", "查看系统运行状态"),
    ("logs", "查看最近系统日志"),
    ("backup", "备份当前所有漫画信息到 R2 存储"),
    ("restore", "从 R2 存储恢复漫画库记录"),
    ("update", "检查更新并自动重启机器人"),
)


async def configure_commands(bot: Bot):
    commands = [BotCommand(command=cmd, description=desc) for cmd, desc in COMMANDS]
    for scope in (BotCommandScopeDefault(), BotCommandScopeAllGroupChats()):
        try:
            await bot.delete_my_commands(scope=scope)
        except (TelegramAPIError, TimeoutError, OSError) as exc:
            logger.warning("clear_commands_failed scope=%s error=%s", scope.type, exc)
    try:
        await bot.set_my_commands(commands, scope=BotCommandScopeAllPrivateChats())
    except (TelegramAPIError, TimeoutError, OSError) as exc:
        logger.warning("configure_commands_failed error=%s", exc)
