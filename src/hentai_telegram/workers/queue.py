import asyncio
import errno
import json
import logging
import os
import platform
import random
import re
import shutil
import sys
import time
import uuid
from dataclasses import replace
from pathlib import Path

import aiohttp

from hentai_telegram.db.store import ALL_SOURCES, Store, decode_manga
from hentai_telegram.domain.errors import (
    Cancelled,
    DiskLow,
    JobError,
    LeaseConflictError,
    LeaseLostError,
)
from hentai_telegram.domain.models import GALLERY_SOURCES, Manga, manga_storage_id
from hentai_telegram.integrations.telegraph import TelegraphClient
from hentai_telegram.services.channel_push import ChannelPublisher
from hentai_telegram.services.tasks import sync_library_to_r2
from hentai_telegram.storage.cbz import contained
from hentai_telegram.workers.pipeline import (
    ImagePolicy,
    decode_json_list,
    download_and_upload_manga,
    guarded_call,
)

logger = logging.getLogger(__name__)


async def _publish_manga_from_chapters(
    *,
    task: dict,
    manga: Manga,
    store: Store,
    telegraph: TelegraphClient,
    publisher: ChannelPublisher,
    settings,
    s3_client,
    http_session: aiohttp.ClientSession,
    check_fn,
    heartbeat_cb,
    cover_path: Path | None = None,
) -> None:
    """Create Telegraph pages from uploaded chapter image URLs and publish to Telegram channel."""
    task_id = task["id"]
    manga_id = task["manga_id"]
    chapter_map = {c.source_id: c for c in manga.chapters}
    records = [r for r in store.chapters(manga_id) if r["source_id"] in chapter_map]

    channel_url = ""
    if settings.telegram_channel_id:
        ch_id = settings.telegram_channel_id.strip()
        if ch_id.startswith("@"):
            channel_url = f"https://t.me/{ch_id[1:]}"

    for record in records:
        check_fn(task_id)
        if record.get("telegraph_url"):
            continue
        chapter = chapter_map[record["source_id"]]
        image_urls = [str(u).strip() for u in decode_json_list(record.get("image_urls")) if str(u).strip()]
        if not image_urls:
            raise JobError("BAD_IMAGE", f"章节 {chapter.ordinal} 缺少已上传图片链接", retryable=False)

        page_url = await guarded_call(
            check_fn,
            task_id,
            telegraph.create_chapter_page(
                http_session,
                manga_title=manga.title,
                chapter_title=chapter.title,
                ordinal=chapter.ordinal,
                image_urls=image_urls,
                channel_url=channel_url,
            ),
        )
        all_page_urls = getattr(telegraph, "chapter_page_urls", {}).pop(page_url, None)
        chapter_update = {"telegraph_url": page_url, "status": "COMPLETED"}
        if all_page_urls and len(all_page_urls) > 1:
            chapter_update["telegraph_urls"] = json.dumps(list(all_page_urls))
        store.update_chapter(record["id"], **chapter_update)

    updated_chapters = [r for r in store.chapters(manga_id) if r["source_id"] in chapter_map]

    index_url = None
    if len(updated_chapters) > 1:
        store.update(
            task_id,
            status="UPLOADING" if task.get("status") != "PUBLISHING" else "PUBLISHING",
            phase="publish" if task.get("status") == "PUBLISHING" else "upload",
            progress="正在生成全本目录页面",
        )
        index_url = await guarded_call(
            check_fn,
            task_id,
            telegraph.create_index_page(
                http_session,
                manga_title=manga.title,
                authors=manga.authors,
                tags=manga.tags,
                source_id=manga.source_id,
                chapters=updated_chapters,
                channel_url=channel_url,
                source=manga.source,
            ),
        )
        store.update_manga(manga_id, index_url=index_url)
        manga = replace(manga, index_url=index_url)

    check_fn(task_id)
    publish_delay = max(0.0, float(getattr(settings, "telegraph_publish_delay", 15.0)))
    if publish_delay > 0:
        delay_label = int(publish_delay) if publish_delay.is_integer() else publish_delay
        store.update(
            task_id,
            status="PUBLISHING",
            phase="publish",
            progress=f"已生成 Telegraph 页面，等待 {delay_label}s 后发布到频道",
        )
        await guarded_call(check_fn, task_id, asyncio.sleep(publish_delay))

    check_fn(task_id)
    store.update(
        task_id,
        status="PUBLISHING",
        phase="publish",
        progress="正在发布到 Telegram 频道",
    )
    base_delay = float(getattr(settings, "instant_view_prewarm_delay", 3.0))
    first_ch_pages = 0
    if updated_chapters and updated_chapters[0].get("pages"):
        try:
            first_ch_pages = len(json.loads(updated_chapters[0]["pages"]))
        except (TypeError, ValueError, json.JSONDecodeError):
            first_ch_pages = 0
    prewarm_delay = min(12.0, max(base_delay, 3.0 + first_ch_pages * 0.12)) if base_delay > 0 else 0.0
    publish_op = asyncio.ensure_future(
        publisher.publish(
            manga=manga,
            chapters=updated_chapters,
            cover_path=cover_path if cover_path and cover_path.exists() else None,
            prewarm_chat_id=task.get("chat_id"),
            http_session=http_session,
            prewarm_delay=prewarm_delay,
        )
    )
    while not publish_op.done():
        heartbeat_cb()
        await asyncio.wait({publish_op}, timeout=5.0)
    channel_msg_id = await publish_op
    heartbeat_cb()
    store.update(
        task_id,
        channel_message_id=channel_msg_id,
        progress="已成功发布到频道",
    )


class Worker:
    def __init__(
        self,
        store: Store,
        provider,
        telegraph: TelegraphClient,
        publisher: ChannelPublisher,
        settings,
        *,
        exhentai_provider=None,
        ehentai_provider=None,
        nhentai_provider=None,
        s3_client=None,
    ):
        self.store = store
        self.provider = provider
        self.gallery_providers = {
            "exhentai": exhentai_provider,
            "ehentai": ehentai_provider,
            "nhentai": nhentai_provider,
        }
        self.telegraph = telegraph
        self.publisher = publisher
        self.settings = settings
        self.s3_client = s3_client
        self.root = Path(settings.storage_root).resolve()
        self.staging = self.root / "staging"
        self.staging.mkdir(parents=True, exist_ok=True)
        self.heartbeat = time.monotonic()
        self.current_task: str | None = None
        self._active_lease_token: str | None = None

    def _local_capabilities(self) -> list[str]:
        return list(ALL_SOURCES)

    def _ensure_local_node(self) -> dict:
        existing = self.store.get_node("local")
        caps = self._local_capabilities()
        if existing is not None:
            return existing
        return self.store.upsert_node(
            "local",
            name="主节点 (Local)",
            role="master",
            status="ONLINE",
            capabilities=caps,
            concurrency_limit=1 if getattr(self.settings, "local_worker_enabled", True) else 0,
            active_tasks=0,
            meta={
                "python_version": sys.version.split()[0],
                "platform": platform.system(),
                "pid": os.getpid(),
            },
        )

    def _has_low_disk(self) -> bool:
        return bool(
            self.settings.disk_space_check_enabled
            and shutil.disk_usage(self.root).free < self.settings.min_free_space_gb * 1024**3
        )

    def check(self, task_id: str):
        self.heartbeat = time.monotonic()
        task = self.store.get(task_id)
        if not task or task.get("cancel_requested"):
            raise Cancelled()
        if self._active_lease_token is not None and (
            task.get("assigned_node_id") != "local"
            or task.get("lease_token") != self._active_lease_token
        ):
            raise LeaseLostError()
        if self._has_low_disk():
            raise DiskLow()

    async def guarded(self, task_id: str, awaitable):
        return await guarded_call(self.check, task_id, awaitable)

    async def _lease_heartbeat_loop(self, task_id: str, lease_token: str, interval: float):
        lease_sec = float(getattr(self.settings, "node_lease_seconds", 120))
        safe_interval = max(1.0, float(interval))
        while True:
            await asyncio.sleep(safe_interval)
            self.heartbeat = time.monotonic()
            try:
                res = self.store.renew_task_lease(
                    task_id,
                    "local",
                    lease_token,
                    lease_seconds=lease_sec,
                )
                if res.get("cancel_requested"):
                    break
            except LeaseConflictError:
                break
            except Exception as exc:  # noqa: BLE001
                logger.debug("local_lease_renew_failed task=%s error=%s", task_id, exc)

    async def run_once(self) -> bool:
        self.heartbeat = time.monotonic()
        if (
            self.settings.disk_space_check_enabled
            and shutil.disk_usage(self.root).free >= self.settings.resume_free_space_gb * 1024**3
        ):
            self.store.resume_paused_disk()

        multi_node = bool(getattr(self.settings, "multi_node_enabled", False))
        if multi_node:
            if not getattr(self.settings, "local_worker_enabled", True):
                return False
            self._ensure_local_node()
            if self._has_low_disk():
                return False
            task = self.store.claim_task(
                "local",
                self._local_capabilities(),
                lease_seconds=float(getattr(self.settings, "node_lease_seconds", 120)),
                dispatch_policy=str(getattr(self.settings, "node_dispatch_policy", "affinity")),
            )
            if task is None:
                return False
            return await self._run_multi_node_download_task(task)

        task = self.store.next_task()
        if task is None:
            return False

        task_id = task["id"]
        self.current_task = task_id
        preserve_staging = False
        try:
            await self.execute(task)
            self.store.finish(task_id, "COMPLETED")
            await sync_library_to_r2(self.store, self.s3_client)
        except Cancelled as exc:
            self.store.finish(task_id, "CANCELLED", exc.code, str(exc))
        except DiskLow as exc:
            self.store.update(task_id, status="PAUSED_DISK", error_code=exc.code, error=str(exc))
        except JobError as exc:
            attempts = task.get("attempts", 0) + 1
            message = str(exc)
            logger.warning("task_error task=%s code=%s attempt=%s", task_id, exc.code, attempts)
            if exc.retryable and attempts < self.settings.retry_max_attempts:
                preserve_staging = True
                delay = max(exc.delay, min(300, 2**attempts + random.random()))
                self.store.update(
                    task_id,
                    status="RETRY_WAIT",
                    attempts=attempts,
                    next_at=time.time() + delay,
                    error_code=exc.code,
                    error=message,
                    progress=f"重试等待中 (第 {attempts}/{self.settings.retry_max_attempts} 次): {message}",
                )
            else:
                self.store.finish(task_id, "FAILED", exc.code, message)
        except OSError as exc:
            if exc.errno == errno.ENOSPC:
                self.store.finish(task_id, "FAILED", "DISK_FULL", "服务器磁盘已满")
            else:
                self.store.finish(task_id, "FAILED", "FILESYSTEM", "文件系统读写失败")
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            logger.exception("task_failure task=%s", task_id)
            self.store.finish(task_id, "FAILED", "INTERNAL", f"内部错误: {exc}")
        finally:
            self.current_task = None
            if not preserve_staging:
                task_stage = contained(self.staging, task_id)
                if task_stage.exists():
                    shutil.rmtree(task_stage, ignore_errors=True)

        return True

    async def _run_multi_node_download_task(self, task: dict) -> bool:
        task_id = task["id"]
        lease_token = str(task.get("lease_token") or "")
        self.current_task = task_id
        self._active_lease_token = lease_token
        preserve_staging = False
        hb_interval = float(getattr(self.settings, "node_heartbeat_interval", 20))
        renew_task = asyncio.create_task(self._lease_heartbeat_loop(task_id, lease_token, hb_interval))

        try:
            await self.execute_download_only(task, lease_token=lease_token)
            self.store.complete_task_download(task_id, "local", lease_token)
        except LeaseConflictError:
            logger.warning("local_lease_conflict task=%s", task_id)
        except LeaseLostError as exc:
            logger.warning("local_lease_lost task=%s reason=%s", task_id, exc)
        except Cancelled as exc:
            try:
                self.store.fail_task_lease(
                    task_id, "local", lease_token,
                    error_code=exc.code, error=str(exc), cancelled=True,
                )
            except LeaseConflictError:
                pass
        except DiskLow as exc:
            try:
                self.store.fail_task_lease(
                    task_id, "local", lease_token,
                    error_code=exc.code, error=str(exc), retryable=True,
                    retry_max_attempts=self.settings.retry_max_attempts,
                )
            except LeaseConflictError:
                pass
        except JobError as exc:
            attempts = task.get("attempts", 0) + 1
            logger.warning("task_error task=%s code=%s attempt=%s", task_id, exc.code, attempts)
            if exc.retryable and attempts < self.settings.retry_max_attempts:
                preserve_staging = True
            try:
                self.store.fail_task_lease(
                    task_id,
                    "local",
                    lease_token,
                    error_code=exc.code,
                    error=str(exc),
                    retryable=exc.retryable,
                    delay=max(exc.delay, min(300, 2**attempts + random.random())) if exc.retryable else 0.0,
                    retry_max_attempts=self.settings.retry_max_attempts,
                )
            except LeaseConflictError:
                pass
        except OSError as exc:
            code = "DISK_FULL" if exc.errno == errno.ENOSPC else "FILESYSTEM"
            msg = "服务器磁盘已满" if exc.errno == errno.ENOSPC else "文件系统读写失败"
            try:
                self.store.fail_task_lease(
                    task_id, "local", lease_token,
                    error_code=code, error=msg, retryable=False,
                )
            except LeaseConflictError:
                pass
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            logger.exception("task_failure task=%s", task_id)
            try:
                self.store.fail_task_lease(
                    task_id, "local", lease_token,
                    error_code="INTERNAL", error=f"内部错误: {exc}", retryable=False,
                )
            except LeaseConflictError:
                pass
        finally:
            renew_task.cancel()
            await asyncio.gather(renew_task, return_exceptions=True)
            self._active_lease_token = None
            self.current_task = None
            if not preserve_staging:
                task_stage = contained(self.staging, task_id)
                if task_stage.exists():
                    shutil.rmtree(task_stage, ignore_errors=True)

        return True

    def _build_upload_fn(self, task: dict, manga: Manga, http_session: aiohttp.ClientSession, *, lease_token: str | None = None):
        version_source = lease_token or task.get("lease_token") or task.get("id") or ""
        task_version = (
            re.sub(r"[^A-Za-z0-9_-]", "", str(version_source))[:8]
            or uuid.uuid4().hex[:8]
        )

        async def _upload(upload_file: Path, chapter_ordinal: int, page_number: int, slice_idx: int, total_slices: int) -> str:
            s3_key = None
            if self.telegraph.s3_client and self.telegraph.s3_client.is_configured():
                page_key_token: int | str = (
                    page_number if total_slices == 1 else f"{page_number:04d}_{slice_idx:02d}"
                )
                s3_key = self.telegraph.s3_client.build_key(
                    manga_storage_id(manga.source, manga.source_id),
                    chapter_ordinal,
                    page_key_token,
                    upload_file.suffix,
                    version=task_version,
                )
            return await self.telegraph.upload_image(http_session, upload_file, key=s3_key)

        return _upload

    async def execute_download_only(self, task: dict, *, lease_token: str) -> Path | None:
        task_id = task["id"]
        self.check(task_id)
        manga: Manga = decode_manga(task["snapshot"])
        provider = self.gallery_providers.get(manga.source, self.provider)
        if provider is None:
            source_name = GALLERY_SOURCES.get(manga.source, (manga.source,))[0]
            raise JobError(f"{manga.source.upper()}_CONFIG", f"{source_name} 下载模块未配置")

        records = self.store.chapters(task["manga_id"])
        task_stage = contained(self.staging, task_id)
        policy = ImagePolicy.from_settings(self.settings)
        lease_sec = float(getattr(self.settings, "node_lease_seconds", 120))

        async def _on_progress(status: str, phase: str, progress: str) -> None:
            try:
                self.store.renew_task_lease(
                    task_id, "local", lease_token,
                    lease_seconds=lease_sec, status=status, phase=phase, progress=progress,
                )
            except LeaseConflictError as exc:
                raise LeaseLostError(str(exc)) from exc

        async def _on_pages(record: dict, pages_dicts: list[dict]) -> None:
            try:
                self.store.save_chapter_checkpoint(
                    task_id, "local", lease_token, int(record["id"]),
                    pages=pages_dicts, lease_seconds=lease_sec,
                )
            except LeaseConflictError as exc:
                raise LeaseLostError(str(exc)) from exc

        async def _on_chapter_uploaded(record: dict, pages_dicts: list[dict], image_urls: list[str]) -> None:
            try:
                self.store.save_chapter_checkpoint(
                    task_id, "local", lease_token, int(record["id"]),
                    pages=pages_dicts, image_urls=image_urls, lease_seconds=lease_sec,
                )
            except LeaseConflictError as exc:
                raise LeaseLostError(str(exc)) from exc

        async with aiohttp.ClientSession(trust_env=True) as http_session:
            _, cover_path = await download_and_upload_manga(
                task_id=task_id,
                manga=manga,
                chapter_records=records,
                provider=provider,
                policy=policy,
                task_stage=task_stage,
                check_fn=self.check,
                upload_fn=self._build_upload_fn(task, manga, http_session, lease_token=lease_token),
                on_progress=_on_progress,
                on_pages_resolved=_on_pages,
                on_chapter_uploaded=_on_chapter_uploaded,
                capture_cover=False,
            )
            return cover_path

    async def execute(self, task: dict):
        task_id = task["id"]
        self.check(task_id)
        manga: Manga = decode_manga(task["snapshot"])
        provider = self.gallery_providers.get(manga.source, self.provider)
        if provider is None:
            source_name = GALLERY_SOURCES.get(manga.source, (manga.source,))[0]
            raise JobError(f"{manga.source.upper()}_CONFIG", f"{source_name} 下载模块未配置")

        records = self.store.chapters(task["manga_id"])
        task_stage = contained(self.staging, task_id)
        policy = ImagePolicy.from_settings(self.settings)

        async def _on_progress(status: str, phase: str, progress: str) -> None:
            self.store.update(task_id, status=status, phase=phase, progress=progress)

        async def _on_pages(record: dict, pages_dicts: list[dict]) -> None:
            self.store.update_chapter(record["id"], pages=json.dumps(pages_dicts))

        async def _on_chapter_uploaded(record: dict, pages_dicts: list[dict], image_urls: list[str]) -> None:
            self.store.update_chapter(
                record["id"],
                pages=json.dumps(pages_dicts),
                image_urls=json.dumps(image_urls, ensure_ascii=False),
            )

        async with aiohttp.ClientSession(trust_env=True) as http_session:
            _, cover_path = await download_and_upload_manga(
                task_id=task_id,
                manga=manga,
                chapter_records=records,
                provider=provider,
                policy=policy,
                task_stage=task_stage,
                check_fn=self.check,
                upload_fn=self._build_upload_fn(task, manga, http_session),
                on_progress=_on_progress,
                on_pages_resolved=_on_pages,
                on_chapter_uploaded=_on_chapter_uploaded,
                capture_cover=True,
            )

            await _publish_manga_from_chapters(
                task=task,
                manga=manga,
                store=self.store,
                telegraph=self.telegraph,
                publisher=self.publisher,
                settings=self.settings,
                s3_client=self.s3_client,
                http_session=http_session,
                check_fn=self.check,
                heartbeat_cb=lambda: setattr(self, "heartbeat", time.monotonic()),
                cover_path=cover_path,
            )

    def _cleanup_orphaned_staging(self):
        if not self.staging.is_dir():
            return
        for item in self.staging.iterdir():
            if item.is_symlink() or not item.is_dir():
                continue
            task = self.store.get(item.name)
            if not task or task["status"] in {"COMPLETED", "FAILED", "CANCELLED", "PAUSED_DISK", "READY_TO_PUBLISH"}:
                shutil.rmtree(item, ignore_errors=True)

    async def run(self):
        self.store.recover(multi_node=bool(getattr(self.settings, "multi_node_enabled", False)))
        self._cleanup_orphaned_staging()
        while True:
            if not await self.run_once():
                await asyncio.sleep(2)


class MasterPublisher:
    """Centralized Telegraph creation and Telegram Channel publish loop for multi-node mode."""

    def __init__(
        self,
        store: Store,
        telegraph: TelegraphClient,
        publisher: ChannelPublisher,
        settings,
        *,
        s3_client=None,
    ):
        self.store = store
        self.telegraph = telegraph
        self.publisher = publisher
        self.settings = settings
        self.s3_client = s3_client
        self.heartbeat = time.monotonic()
        self.current_task: str | None = None

    def check(self, task_id: str):
        self.heartbeat = time.monotonic()
        task = self.store.get(task_id)
        if not task or task.get("cancel_requested"):
            raise Cancelled()

    async def run_once(self) -> bool:
        self.heartbeat = time.monotonic()
        task = self.store.claim_publish_task()
        if task is None:
            return False

        task_id = task["id"]
        self.current_task = task_id
        try:
            manga = decode_manga(task["snapshot"])
            async with aiohttp.ClientSession(trust_env=True) as http_session:
                await _publish_manga_from_chapters(
                    task=task,
                    manga=manga,
                    store=self.store,
                    telegraph=self.telegraph,
                    publisher=self.publisher,
                    settings=self.settings,
                    s3_client=self.s3_client,
                    http_session=http_session,
                    check_fn=self.check,
                    heartbeat_cb=lambda: setattr(self, "heartbeat", time.monotonic()),
                    cover_path=None,
                )
            self.store.finish(task_id, "COMPLETED")
            await sync_library_to_r2(self.store, self.s3_client)
        except Cancelled as exc:
            self.store.finish(task_id, "CANCELLED", exc.code, str(exc))
        except JobError as exc:
            attempts = task.get("attempts", 0) + 1
            message = str(exc)
            logger.warning("publish_task_error task=%s code=%s attempt=%s", task_id, exc.code, attempts)
            if exc.retryable and attempts < self.settings.retry_max_attempts:
                delay = max(exc.delay, min(300, 2**attempts + random.random()))
                self.store.update(
                    task_id,
                    status="RETRY_WAIT",
                    phase="publish",
                    attempts=attempts,
                    next_at=time.time() + delay,
                    error_code=exc.code,
                    error=message,
                    progress=f"发布重试等待中 (第 {attempts}/{self.settings.retry_max_attempts} 次): {message}",
                )
            else:
                self.store.finish(task_id, "FAILED", exc.code, message)
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            logger.exception("publish_task_failure task=%s", task_id)
            self.store.finish(task_id, "FAILED", "INTERNAL", f"发布内部错误: {exc}")
        finally:
            self.current_task = None

        return True

    async def run(self):
        while True:
            if not await self.run_once():
                await asyncio.sleep(1.5)
