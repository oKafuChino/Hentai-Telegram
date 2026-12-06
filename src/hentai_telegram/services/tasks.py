import asyncio
import json
import logging
import re
import shutil
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

from hentai_telegram.db.store import TERMINAL, Store, decode_manga
from hentai_telegram.domain.models import GALLERY_SOURCES, Manga, manga_display_id, manga_storage_id
from hentai_telegram.providers.reference import parse_gallery_reference, parse_reference
from hentai_telegram.storage.cbz import id_component

logger = logging.getLogger(__name__)


def _telegraph_url(value: str) -> str | None:
    value = value.strip()
    if re.search(r"[\s\x00-\x1f\x7f]", value):
        return None
    try:
        parsed = urlsplit(value)
    except ValueError:
        return None
    if parsed.scheme not in {"http", "https"} or parsed.netloc.lower() != "telegra.ph":
        return None
    if not re.fullmatch(r"/[^/\\<>'\"]+/?", parsed.path) or parsed.path.strip("/") in {".", ".."}:
        return None
    return f"https://telegra.ph{parsed.path.rstrip('/')}"


def _stored_telegraph_urls(val: Any) -> list[str]:
    if not val:
        return []
    if isinstance(val, (list, tuple)):
        return [url for v in val if isinstance(v, str) and (url := _telegraph_url(v))]
    if not isinstance(val, str):
        return []
    if val.lstrip().startswith("["):
        try:
            parsed = json.loads(val)
        except json.JSONDecodeError:
            return []
        return _stored_telegraph_urls(parsed) if isinstance(parsed, list) else []
    url = _telegraph_url(val)
    return [url] if url else []


def _cache_directory(path: Path) -> bool:
    return not path.is_symlink() and not path.is_junction() and path.is_dir()


def _remove_cache_items(candidates) -> int:
    deleted = 0
    for item in candidates:
        try:
            if item.is_symlink() or item.is_junction():
                continue
            if item.is_dir():
                shutil.rmtree(item)
            elif item.is_file():
                item.unlink()
            else:
                continue
            deleted += 1
        except OSError as exc:
            logger.warning("删除本地缓存文件失败 item=%s: %s", item, exc)
    return deleted


def _delete_cache(root: Path, source: str, source_id: str, tasks: list[dict]) -> int:
    if not root.is_dir():
        return 0

    candidates: set[Path] = set()
    staging = root / "staging"
    if _cache_directory(staging):
        for task in tasks:
            task_id = str(task["id"])
            if re.fullmatch(r"[a-f0-9]{16,64}", task_id):
                candidates.update((staging / task_id, staging / f"task_{task_id}"))

    id_comp = id_component(source_id)
    markers = (f"[{id_component(source)}-{id_comp}]",)
    legacy_names = set()
    if source not in GALLERY_SOURCES:
        markers += (f"[{id_comp}]", f"[JM{source_id}]", f"_JM{source_id}")
        legacy_names = {f"JM{source_id}", source_id}
    for directory in (root, root / "library", root / "download"):
        if not _cache_directory(directory):
            continue
        for item in directory.iterdir():
            name = item.stem if item.suffix.lower() in {".cbz", ".zip"} else item.name
            if name in legacy_names or name.endswith(markers):
                candidates.add(item)

    return _remove_cache_items(candidates)


def _clear_storage_subdirs(root: Path) -> int:
    """Remove leftover items inside managed cache/staging subdirectories without touching root files."""
    if not root.is_dir():
        return 0
    candidates = []
    for subdir_name in ("staging", "library", "download"):
        subdir = root / subdir_name
        if _cache_directory(subdir):
            candidates.extend(subdir.iterdir())
    return _remove_cache_items(candidates)


async def _diagnose_channel_delete_block(bot, target_chat) -> str:
    """Inspect bot channel permissions once when Telegram refuses deletion."""
    try:
        me = await bot.get_me()
        member = await bot.get_chat_member(target_chat, me.id)
        status = getattr(member, "status", None)
        if status not in {"creator", "administrator"}:
            return "机器人已不是频道管理员，请重新授予管理员及『删除消息』权限或手动删除"
        if status == "administrator" and getattr(member, "can_delete_messages", None) in (False, None):
            return "机器人缺少频道『删除消息』(can_delete_messages) 权限，请在频道管理员设置中开启"
    except Exception as exc:  # noqa: BLE001
        logger.debug("diagnose_channel_delete_block_failed chat_id=%s: %s", target_chat, exc)
    return "受 Telegram 限制（如缺少『删除消息』权限或消息发送已超过 48 小时），需在频道手动清理"


async def _delete_single_channel_message(bot, target_chat, message_id: int) -> None:
    try:
        await bot.delete_message(chat_id=target_chat, message_id=message_id)
    except Exception as exc:
        retry_after = getattr(exc, "retry_after", None)
        if isinstance(retry_after, (int, float)) and retry_after > 0:
            await asyncio.sleep(min(float(retry_after), 30.0))
            await bot.delete_message(chat_id=target_chat, message_id=message_id)
        else:
            raise


async def _delete_channel_messages(bot, channel_id: str, msg_ids: list) -> tuple[int, int, str | None]:
    """Delete recorded channel messages and classify non-fatal Telegram refusals."""
    if not bot or not channel_id or not msg_ids:
        return 0, 0, None
    channel_str = str(channel_id).strip()
    target_chat = int(channel_str) if channel_str.lstrip("-").isdigit() and channel_str != "-" else channel_str
    deleted_count = 0
    failed_count = 0
    blocked_reason: str | None = None
    for c_msg_id in msg_ids:
        try:
            await _delete_single_channel_message(bot, target_chat, c_msg_id)
            deleted_count += 1
        except Exception as exc:  # noqa: BLE001
            msg_lower = str(exc).lower()
            if "message to delete not found" in msg_lower or "message not found" in msg_lower:
                logger.info("频道消息已不存在，跳过清理 (chat_id=%s, msg_id=%s)", target_chat, c_msg_id)
                continue
            failed_count += 1
            if "message can't be deleted" in msg_lower or "not enough rights" in msg_lower:
                if blocked_reason is None:
                    blocked_reason = await _diagnose_channel_delete_block(bot, target_chat)
                logger.warning(
                    "无法删除频道消息 (chat_id=%s, msg_id=%s): %s (%s)",
                    target_chat,
                    c_msg_id,
                    exc,
                    blocked_reason,
                )
            else:
                logger.warning("删除频道消息失败 (chat_id=%s, msg_id=%s): %s", target_chat, c_msg_id, exc)
    return deleted_count, failed_count, blocked_reason


class TaskService:
    def __init__(
        self,
        store: Store,
        provider,
        domains: tuple[str, ...] = (),
        allowed_user_ids: frozenset[int] | None = None,
        telegraph=None,
        *,
        exhentai_provider=None,
        ehentai_provider=None,
        nhentai_provider=None,
    ):
        self.store = store
        self.provider = provider
        self.gallery_providers = {
            "exhentai": exhentai_provider, "ehentai": ehentai_provider, "nhentai": nhentai_provider,
        }
        self.domains = domains
        self.allowed_user_ids = allowed_user_ids or frozenset()
        self.telegraph = telegraph
        self._deleting: set[tuple[str, str]] = set()
        self._deleting_all: bool = False

    def _ensure_not_deleting(self, source: str, source_id: str):
        if self._deleting_all:
            raise ValueError("正在清空漫画库，请稍后重试")
        if (source, source_id) in self._deleting:
            raise ValueError("该漫画正在删除，请稍后重试")

    def authorize(self, user_id: int):
        if (
            not self.allowed_user_ids
            or not isinstance(user_id, int)
            or isinstance(user_id, bool)
            or user_id not in self.allowed_user_ids
        ):
            raise ValueError("抱歉，本机器人为私有频道管理机器人，仅管理员可用。")

    async def check(self, reference: str, user_id: int) -> Manga:
        """Fetch current manga metadata without creating a download task."""
        self.authorize(user_id)
        for source in GALLERY_SOURCES:
            try:
                _, gallery_url = parse_gallery_reference(reference, source, allow_id=False)
                break
            except ValueError:
                continue
        else:
            if re.fullmatch(r"nh[1-9][0-9]{0,15}", reference.strip(), re.IGNORECASE):
                source = "nhentai"
                _, gallery_url = parse_gallery_reference(reference, source, allow_id=True)
            else:
                source_id = parse_reference(reference, self.domains)
                manga = await self.provider.get_manga(source_id)
                self.authorize(user_id)
                return manga

        provider = self.gallery_providers[source]
        if provider is None:
            raise ValueError(f"{GALLERY_SOURCES[source][0]} 下载模块未配置")
        manga = await provider.get_manga(gallery_url)
        self.authorize(user_id)
        return manga

    async def download(
        self,
        reference: str,
        user_id: int,
        chat_id: int,
        message_id: int | None = None,
        force: bool = False,
    ) -> dict:
        self.authorize(user_id)
        source_id = parse_reference(reference, self.domains)
        source = getattr(self.provider, "source", "jmcomic")
        return await self._submit(self.provider, source, source_id, source_id, user_id, chat_id, message_id, force)

    async def download_exhentai(
        self,
        reference: str,
        user_id: int,
        chat_id: int,
        message_id: int | None = None,
        force: bool = False,
    ) -> dict:
        return await self.download_gallery(reference, user_id, chat_id, message_id, force, source="exhentai")

    async def download_gallery(
        self,
        reference: str,
        user_id: int,
        chat_id: int,
        message_id: int | None = None,
        force: bool = False,
        *,
        source: str,
    ) -> dict:
        self.authorize(user_id)
        source_id, gallery_url = parse_gallery_reference(reference, source)
        provider = self.gallery_providers[source]
        if provider is None:
            raise ValueError(f"{GALLERY_SOURCES[source][0]} 下载模块未配置")
        return await self._submit(
            provider, source, source_id, gallery_url, user_id, chat_id, message_id, force,
        )

    async def _submit(self, provider, source, source_id, reference, user_id, chat_id, message_id, force):
        self._ensure_not_deleting(source, source_id)
        self.store.check_submission(source, source_id, user_id, force=force)
        manga: Manga = await provider.get_manga(reference)
        self.authorize(user_id)
        self._ensure_not_deleting(source, source_id)
        self.store.check_submission(source, source_id, user_id, force=force)
        return self.store.submit(manga, user_id, chat_id, message_id=message_id, force=force)

    def get(self, task_id: str, user_id: int) -> dict:
        self.authorize(user_id)
        task = self.store.resolve_task(task_id)
        if not task:
            raise ValueError("任务不存在")
        return task

    def cancel(self, task_id: str, user_id: int):
        self.authorize(user_id)
        self.store.request_cancel(task_id, user_id)

    def cancel_batch(self, batch_id: str, user_id: int) -> int:
        self.authorize(user_id)
        batch = self.store.get_batch(batch_id)
        if not batch:
            raise ValueError("批量任务记录不存在或已清理")
        items = json.loads(batch["items"]) if isinstance(batch["items"], str) else batch["items"]
        task_ids = [item["task_id"] for item in items if item.get("task_id")]
        if hasattr(self.store, "cancel_tasks"):
            return self.store.cancel_tasks(task_ids)
        cancelled = 0
        for task_id in task_ids:
            task = self.store.get(task_id)
            if not task or task["status"] in TERMINAL or task["status"] == "CANCEL_REQUESTED":
                continue
            self.store.request_cancel(task_id, user_id)
            cancelled += 1
        return cancelled

    def retry(self, task_id: str, user_id: int) -> dict:
        self.authorize(user_id)
        task = self.get(task_id, user_id)
        if task["status"] != "FAILED":
            raise ValueError("只能重试失败的任务")
        manga = decode_manga(task["snapshot"])
        self._ensure_not_deleting(manga.source, manga.source_id)
        self.store.check_submission(manga.source, manga.source_id, user_id)
        return self.store.submit(
            manga,
            user_id,
            task["chat_id"],
            message_id=task.get("message_id"),
            retry_of=task["id"],
        )

    def list_tasks(self, user_id: int, limit: int = 20, active_only: bool = False) -> list[dict]:
        self.authorize(user_id)
        return self.store.tasks(limit=limit, active_only=active_only)

    def list_library(self, user_id: int) -> list[dict]:
        self.authorize(user_id)
        return self.store.list_manga_with_details()

    async def delete(
        self,
        reference: str,
        user_id: int,
        bot=None,
        channel_id: str = "",
        s3_client=None,
        storage_root=None,
        telegraph_client=None,
    ) -> dict:
        self.authorize(user_id)
        active_telegraph = telegraph_client or self.telegraph

        clean_url = _telegraph_url(reference)
        if clean_url:
            if not active_telegraph:
                raise ValueError("未配置 Telegraph 客户端，无法清空 Telegraph 页面")
            deleted = await active_telegraph.delete_page(clean_url)
            if not deleted:
                raise ValueError(f"清空 Telegraph 页面失败，请确认链接有效且由本账号创建: {clean_url}")
            return {
                "source_id": "Telegraph",
                "title": clean_url,
                "found_in_db": False,
                "deleted_channel_msgs": 0,
                "failed_channel_msgs": 0,
                "channel_delete_reason": None,
                "deleted_telegraph_count": 1,
                "deleted_r2_count": 0,
                "deleted_chapters": 0,
                "deleted_tasks": 0,
                "deleted_local_files": 0,
            }

        for source in GALLERY_SOURCES:
            try:
                source_id, _ = parse_gallery_reference(reference, source, allow_id=False)
                break
            except ValueError:
                continue
        else:
            prefix_match = re.fullmatch(r"(eh|ex|nh)([1-9][0-9]{0,15})", reference.strip(), re.IGNORECASE)
            if prefix_match:
                prefix_map = {"eh": "ehentai", "ex": "exhentai", "nh": "nhentai"}
                source = prefix_map[prefix_match[1].lower()]
                source_id = prefix_match[2]
            else:
                source_id = parse_reference(reference, self.domains)
                source = getattr(self.provider, "source", "jmcomic")
        self._ensure_not_deleting(source, source_id)
        key = (source, source_id)
        self._deleting.add(key)
        try:
            return await self._delete_manga(source, source_id, bot, channel_id, s3_client, storage_root, active_telegraph)
        finally:
            self._deleting.remove(key)

    async def delete_all(
        self,
        user_id: int,
        bot=None,
        channel_id: str = "",
        s3_client=None,
        storage_root=None,
        telegraph_client=None,
    ) -> dict:
        self.authorize(user_id)
        if self._deleting_all or self._deleting:
            raise ValueError("当前有删除操作正在进行，请稍后重试")
        active_count = self.store.count_active_tasks()
        if active_count:
            raise ValueError(f"当前还有 {active_count} 个未结束的任务，请先取消或等待任务结束")

        active_telegraph = telegraph_client or self.telegraph
        self._deleting_all = True
        totals = {
            "deleted_manga_count": 0,
            "deleted_channel_msgs": 0,
            "failed_channel_msgs": 0,
            "channel_delete_reason": None,
            "deleted_telegraph_count": 0,
            "deleted_r2_count": 0,
            "deleted_chapters": 0,
            "deleted_tasks": 0,
            "deleted_local_files": 0,
        }
        try:
            mangas = self.store.list_manga_with_details()
            for manga_info in mangas:
                res = await self._delete_manga_record(
                    manga_info["source"],
                    manga_info["source_id"],
                    manga_info,
                    bot,
                    channel_id,
                    s3_client,
                    storage_root,
                    active_telegraph,
                )
                totals["deleted_manga_count"] += 1
                for key in (
                    "deleted_channel_msgs",
                    "failed_channel_msgs",
                    "deleted_telegraph_count",
                    "deleted_r2_count",
                    "deleted_chapters",
                    "deleted_tasks",
                    "deleted_local_files",
                ):
                    totals[key] += res[key]
                if not totals["channel_delete_reason"] and res.get("channel_delete_reason"):
                    totals["channel_delete_reason"] = res["channel_delete_reason"]

            if storage_root:
                totals["deleted_local_files"] += _clear_storage_subdirs(Path(storage_root).resolve())
            self.store.clear_batches()
            return totals
        finally:
            self._deleting_all = False

    async def _delete_manga(self, source, source_id, bot, channel_id, s3_client, storage_root, active_telegraph):
        # 1. Fetch details before database deletion
        manga_info = self.store.get_manga_with_details(source, source_id)
        return await self._delete_manga_record(
            source, source_id, manga_info, bot, channel_id, s3_client, storage_root, active_telegraph,
        )

    async def _delete_manga_record(
        self, source, source_id, manga_info, bot, channel_id, s3_client, storage_root, active_telegraph,
    ):
        title = manga_info["title"] if manga_info else manga_display_id(source, source_id)
        tasks = manga_info.get("tasks", []) if manga_info else []
        chapters = manga_info.get("chapters", []) if manga_info else []
        if any(task["status"] not in TERMINAL for task in tasks):
            raise ValueError("该漫画还有未结束的任务，请先取消或等待任务结束")

        # 2. Telegraph pages deletion
        deleted_telegraph_count = 0
        if active_telegraph and manga_info:
            telegraph_urls = _stored_telegraph_urls(manga_info.get("index_url"))
            for ch in chapters:
                telegraph_urls.extend(_stored_telegraph_urls(ch.get("telegraph_url")))
                telegraph_urls.extend(_stored_telegraph_urls(ch.get("telegraph_urls")))

            unique_telegraph_urls = list(dict.fromkeys(telegraph_urls))
            if unique_telegraph_urls:
                try:
                    if hasattr(active_telegraph, "delete_pages"):
                        deleted_telegraph_count = await active_telegraph.delete_pages(unique_telegraph_urls)
                    elif hasattr(active_telegraph, "delete_page"):
                        for u in unique_telegraph_urls:
                            if await active_telegraph.delete_page(u):
                                deleted_telegraph_count += 1
                except Exception as exc:  # noqa: BLE001
                    logger.warning("删除 Telegraph 页面异常 (source_id=%s): %s", source_id, exc)

        # 3. Channel message deletion
        msg_ids = list(dict.fromkeys(c_msg_id for t in tasks if (c_msg_id := t.get("channel_message_id"))))
        deleted_channel_msgs, failed_channel_msgs, channel_delete_reason = await _delete_channel_messages(
            bot, channel_id, msg_ids
        )

        # 4. R2 / S3 storage deletion
        deleted_r2_count = 0
        if s3_client and s3_client.is_configured():
            try:
                deleted_r2_count = await s3_client.delete_manga_objects(manga_storage_id(source, source_id))
            except Exception as exc:  # noqa: BLE001
                logger.warning("删除R2对象失败 (source_id=%s): %s", source_id, exc)

        # 5. Local cache and staging deletion
        deleted_local_files = _delete_cache(Path(storage_root).resolve(), source, source_id, tasks) if storage_root else 0

        # 6. Database record deletion
        self.store.delete_manga(source, source_id)

        return {
            "source": source,
            "source_id": source_id,
            "title": title,
            "found_in_db": bool(manga_info),
            "deleted_channel_msgs": deleted_channel_msgs,
            "failed_channel_msgs": failed_channel_msgs,
            "channel_delete_reason": channel_delete_reason,
            "deleted_telegraph_count": deleted_telegraph_count,
            "deleted_r2_count": deleted_r2_count,
            "deleted_chapters": len(chapters),
            "deleted_tasks": len(tasks),
            "deleted_local_files": deleted_local_files,
        }
