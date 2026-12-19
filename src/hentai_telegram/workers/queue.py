import asyncio
import errno
import json
import logging
import random
import re
import shutil
import time
import uuid
from dataclasses import asdict, replace
from pathlib import Path

import aiohttp

from hentai_telegram.db.store import Store, decode_manga
from hentai_telegram.domain.errors import Cancelled, DiskLow, JobError
from hentai_telegram.domain.models import GALLERY_SOURCES, Manga, Page, manga_storage_id
from hentai_telegram.integrations.telegraph import TelegraphClient
from hentai_telegram.services.channel_push import ChannelPublisher
from hentai_telegram.services.tasks import sync_library_to_r2
from hentai_telegram.storage.cbz import contained, staged_pages, validate_image
from hentai_telegram.storage.optimizer import optimize_image, slice_tall_image

logger = logging.getLogger(__name__)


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
            "exhentai": exhentai_provider, "ehentai": ehentai_provider, "nhentai": nhentai_provider,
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

    def check(self, task_id: str):
        self.heartbeat = time.monotonic()
        task = self.store.get(task_id)
        if not task or task.get("cancel_requested"):
            raise Cancelled()
        if (
            self.settings.disk_space_check_enabled
            and shutil.disk_usage(self.root).free < self.settings.min_free_space_gb * 1024**3
        ):
            raise DiskLow()

    async def guarded(self, task_id: str, awaitable):
        operation = asyncio.ensure_future(awaitable)
        try:
            while not operation.done():
                self.check(task_id)
                await asyncio.wait({operation}, timeout=0.25)
            self.check(task_id)
            return await operation
        finally:
            if not operation.done():
                operation.cancel()
            await asyncio.gather(operation, return_exceptions=True)

    async def run_once(self) -> bool:
        self.heartbeat = time.monotonic()
        if (
            self.settings.disk_space_check_enabled
            and shutil.disk_usage(self.root).free >= self.settings.resume_free_space_gb * 1024**3
        ):
            self.store.resume_paused_disk()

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

    async def execute(self, task: dict):
        task_id = task["id"]
        self.check(task_id)
        manga: Manga = decode_manga(task["snapshot"])
        provider = self.gallery_providers.get(manga.source, self.provider)
        if provider is None:
            source_name = GALLERY_SOURCES.get(manga.source, (manga.source,))[0]
            raise JobError(f"{manga.source.upper()}_CONFIG", f"{source_name} 下载模块未配置")
        manga_id = task["manga_id"]
        chapter_map = {c.source_id: c for c in manga.chapters}
        records = [r for r in self.store.chapters(manga_id) if r["source_id"] in chapter_map]

        task_stage = contained(self.staging, task_id)
        task_stage.mkdir(parents=True, exist_ok=True)
        cover_path: Path | None = None

        channel_url = ""
        if self.settings.telegram_channel_id:
            ch_id = self.settings.telegram_channel_id.strip()
            if ch_id.startswith("@"):
                channel_url = f"https://t.me/{ch_id[1:]}"

        async with aiohttp.ClientSession(trust_env=True) as http_session:
            # 1. Process each chapter
            for idx, record in enumerate(records, 1):
                self.check(task_id)
                # Resumable check
                if record.get("telegraph_url"):
                    continue

                chapter = chapter_map[record["source_id"]]
                pages = tuple(Page(**p) for p in json.loads(record["pages"])) if record.get("pages") else None

                if pages is None:
                    self.store.update(
                        task_id,
                        status="DOWNLOADING",
                        phase="download",
                        progress=f"章节 {chapter.ordinal}/{len(records)}: 正在获取分页信息",
                    )
                    pages = await self.guarded(task_id, provider.get_pages(chapter.source_id))
                    if not pages or len(pages) > self.settings.max_chapter_pages:
                        raise JobError("PAGE_LIMIT", "章节为空或页数超出限制")
                    self.store.update_chapter(record["id"], pages=json.dumps([asdict(p) for p in pages]))

                if not pages or [p.number for p in pages] != list(range(1, len(pages) + 1)):
                    raise JobError("BAD_PAGES", "章节页清单无效")

                chapter_stage = task_stage / str(record["id"])
                chapter_stage.mkdir(parents=True, exist_ok=True)

                # Download chapter pages
                self.store.update(
                    task_id,
                    status="DOWNLOADING",
                    phase="download",
                    progress=f"章节 {chapter.ordinal}/{len(records)}: 正在下载图片 (0/{len(pages)})",
                )
                if hasattr(provider, "download_batch"):
                    pending = []
                    for page in pages:
                        candidates = staged_pages(chapter_stage, page.number)
                        if len(candidates) != 1:
                            pending.append(page)
                    if pending:
                        await self.guarded(
                            task_id,
                            provider.download_batch(
                                pending,
                                chapter_stage,
                                self.settings.max_page_bytes,
                                self.settings.max_pixels,
                                self.settings.max_task_bytes,
                            ),
                        )
                else:
                    semaphore = asyncio.Semaphore(self.settings.download_concurrency)

                    async def download_one(p: Page, stage: Path = chapter_stage, sem: asyncio.Semaphore = semaphore):
                        async with sem:
                            self.check(task_id)
                            candidates = staged_pages(stage, p.number)
                            if candidates:
                                return
                            partial = stage / f"{p.number:06d}.part"
                            try:
                                await self.guarded(
                                    task_id,
                                    provider.download(p, partial, self.settings.max_page_bytes),
                                )
                                ext = validate_image(partial, self.settings.max_page_bytes, self.settings.max_pixels)
                                partial.replace(stage / f"{p.number:06d}{ext}")
                            finally:
                                partial.unlink(missing_ok=True)

                    await asyncio.gather(*(download_one(p) for p in pages))

                # Upload chapter images
                self.store.update(
                    task_id,
                    status="UPLOADING",
                    phase="upload",
                    progress=f"章节 {chapter.ordinal}/{len(records)}: 正在上传图片 (0/{len(pages)})",
                )

                raw_format = str(getattr(self.settings, "image_format", "WEBP") or "WEBP").strip().upper()
                if raw_format == "JPG":
                    raw_format = "JPEG"
                cover_jpeg = bool(getattr(self.settings, "telegraph_cover_jpeg", True))
                max_slice_height = int(getattr(self.settings, "max_slice_height", 2400))

                image_urls: list[str] = []
                for p in pages:
                    self.check(task_id)
                    candidates = staged_pages(chapter_stage, p.number)
                    if len(candidates) != 1:
                        raise JobError("BAD_IMAGE", f"缺少图片 {p.number}")
                    img_file = candidates[0]

                    is_first_image = idx == 1 and p.number == 1
                    page_format = "JPEG" if (is_first_image and cover_jpeg) else raw_format

                    # Optimize image once before upload if enabled
                    if self.settings.image_optimize_enabled:
                        img_file = optimize_image(
                            img_file,
                            max_width_bw=self.settings.max_width_bw,
                            max_width_color=self.settings.max_width_color,
                            quality_bw=self.settings.quality_bw,
                            quality_color=self.settings.quality_color,
                            grayscale_threshold=self.settings.grayscale_threshold,
                            min_bytes=self.settings.image_min_compress_bytes,
                            image_format=page_format,
                        )
                        upload_files = slice_tall_image(
                            img_file,
                            max_slice_height=max_slice_height,
                            quality_bw=self.settings.quality_bw,
                            quality_color=self.settings.quality_color,
                            grayscale_threshold=self.settings.grayscale_threshold,
                            image_format=raw_format,
                            first_slice_format=page_format,
                        )
                    else:
                        if is_first_image and cover_jpeg and img_file.suffix.lower() == ".webp":
                            img_file = optimize_image(
                                img_file,
                                max_width_bw=0,
                                max_width_color=0,
                                quality_bw=90,
                                quality_color=90,
                                min_bytes=0,
                                image_format="JPEG",
                            )
                        upload_files = [img_file]

                    for slice_idx, upload_file in enumerate(upload_files, start=1):
                        # Save cover from the first available optimized page 1
                        if cover_path is None and p.number == 1:
                            candidate_cover = task_stage / f"cover{upload_file.suffix}"
                            shutil.copy2(upload_file, candidate_cover)
                            cover_path = candidate_cover

                        s3_key = None
                        if self.telegraph.s3_client and self.telegraph.s3_client.is_configured():
                            page_key_token: int | str = (
                                p.number if len(upload_files) == 1 else f"{p.number:04d}_{slice_idx:02d}"
                            )
                            task_version = (
                                re.sub(r"[^A-Za-z0-9_-]", "", str(task.get("id") or ""))[:8]
                                or uuid.uuid4().hex[:8]
                            )
                            s3_key = self.telegraph.s3_client.build_key(
                                manga_storage_id(manga.source, manga.source_id),
                                chapter.ordinal,
                                page_key_token,
                                upload_file.suffix,
                                version=task_version,
                            )

                        img_url = await self.guarded(
                            task_id,
                            self.telegraph.upload_image(http_session, upload_file, key=s3_key),
                        )
                        image_urls.append(img_url)
                        # Clean up local image file right after upload
                        upload_file.unlink(missing_ok=True)
                    self.store.update(
                        task_id,
                        progress=f"章节 {chapter.ordinal}/{len(records)}: 正在上传图片 ({p.number}/{len(pages)})",
                    )

                # Create Telegraph page for this chapter
                page_url = await self.guarded(
                    task_id,
                    self.telegraph.create_chapter_page(
                        http_session,
                        manga_title=manga.title,
                        chapter_title=chapter.title,
                        ordinal=chapter.ordinal,
                        image_urls=image_urls,
                        channel_url=channel_url,
                    ),
                )
                all_page_urls = getattr(self.telegraph, "chapter_page_urls", {}).pop(page_url, None)
                chapter_update = {"telegraph_url": page_url, "status": "COMPLETED"}
                if all_page_urls and len(all_page_urls) > 1:
                    chapter_update["telegraph_urls"] = json.dumps(list(all_page_urls))
                self.store.update_chapter(record["id"], **chapter_update)
                shutil.rmtree(chapter_stage, ignore_errors=True)

            # 2. Reload chapters with telegraph_url
            updated_chapters = [r for r in self.store.chapters(manga_id) if r["source_id"] in chapter_map]

            # 3. If multiple chapters, create an Index page
            index_url = None
            if len(updated_chapters) > 1:
                self.store.update(
                    task_id,
                    status="UPLOADING",
                    phase="upload",
                    progress="正在生成全本目录页面",
                )
                index_url = await self.guarded(
                    task_id,
                    self.telegraph.create_index_page(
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
                self.store.update_manga(manga_id, index_url=index_url)
                manga = replace(manga, index_url=index_url)

            # 4. Wait for Telegraph propagation, then publish to Telegram Channel
            self.check(task_id)
            publish_delay = max(0.0, float(getattr(self.settings, "telegraph_publish_delay", 15.0)))
            if publish_delay > 0:
                delay_label = int(publish_delay) if publish_delay.is_integer() else publish_delay
                self.store.update(
                    task_id,
                    status="PUBLISHING",
                    phase="publish",
                    progress=f"已生成 Telegraph 页面，等待 {delay_label}s 后发布到频道",
                )
                await self.guarded(task_id, asyncio.sleep(publish_delay))
            self.check(task_id)
            self.store.update(
                task_id,
                status="PUBLISHING",
                phase="publish",
                progress="正在发布到 Telegram 频道",
            )
            base_delay = float(getattr(self.settings, "instant_view_prewarm_delay", 3.0))
            first_ch_pages = 0
            if updated_chapters and updated_chapters[0].get("pages"):
                try:
                    first_ch_pages = len(json.loads(updated_chapters[0]["pages"]))
                except (TypeError, ValueError, json.JSONDecodeError):
                    first_ch_pages = 0
            prewarm_delay = min(12.0, max(base_delay, 3.0 + first_ch_pages * 0.12)) if base_delay > 0 else 0.0
            publish_op = asyncio.ensure_future(
                self.publisher.publish(
                    manga=manga,
                    chapters=updated_chapters,
                    cover_path=cover_path if cover_path and cover_path.exists() else None,
                    prewarm_chat_id=task.get("chat_id"),
                    http_session=http_session,
                    prewarm_delay=prewarm_delay,
                )
            )
            while not publish_op.done():
                self.heartbeat = time.monotonic()
                await asyncio.wait({publish_op}, timeout=5.0)
            channel_msg_id = await publish_op
            self.heartbeat = time.monotonic()
            self.store.update(
                task_id,
                channel_message_id=channel_msg_id,
                progress="已成功发布到频道",
            )

    def _cleanup_orphaned_staging(self):
        if not self.staging.is_dir():
            return
        for item in self.staging.iterdir():
            if item.is_symlink() or not item.is_dir():
                continue
            task = self.store.get(item.name)
            if not task or task["status"] in {"COMPLETED", "FAILED", "CANCELLED", "PAUSED_DISK"}:
                shutil.rmtree(item, ignore_errors=True)

    async def run(self):
        self.store.recover()
        self._cleanup_orphaned_staging()
        while True:
            if not await self.run_once():
                await asyncio.sleep(2)
