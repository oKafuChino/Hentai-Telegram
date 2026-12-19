"""Shared single-book download, optimization, and image-upload pipeline."""

from __future__ import annotations

import asyncio
import json
import shutil
from collections.abc import Awaitable, Callable
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

from hentai_telegram.domain.errors import JobError
from hentai_telegram.domain.models import Manga, Page
from hentai_telegram.storage.cbz import staged_pages, validate_image
from hentai_telegram.storage.optimizer import optimize_image, slice_tall_image


@dataclass(frozen=True, slots=True)
class ImagePolicy:
    download_concurrency: int = 2
    max_page_bytes: int = 30 * 1024 * 1024
    max_pixels: int = 50_000_000
    max_chapter_pages: int = 2000
    max_task_bytes: int = 10 * 1024**3
    image_format: str = "WEBP"
    image_optimize_enabled: bool = True
    max_width_bw: int = 1280
    max_width_color: int = 1440
    max_slice_height: int = 2400
    quality_bw: int = 75
    quality_color: int = 80
    grayscale_threshold: float = 3.5
    image_min_compress_bytes: int = 100 * 1024
    telegraph_cover_jpeg: bool = True

    @classmethod
    def from_settings(cls, settings: Any, *, download_concurrency: int | None = None) -> ImagePolicy:
        raw_format = str(getattr(settings, "image_format", "WEBP") or "WEBP").strip().upper()
        if raw_format == "JPG":
            raw_format = "JPEG"
        return cls(
            download_concurrency=max(1, int(download_concurrency or getattr(settings, "download_concurrency", 2))),
            max_page_bytes=int(getattr(settings, "max_page_bytes", 30 * 1024 * 1024)),
            max_pixels=int(getattr(settings, "max_pixels", 50_000_000)),
            max_chapter_pages=int(getattr(settings, "max_chapter_pages", 2000)),
            max_task_bytes=int(getattr(settings, "max_task_bytes", 10 * 1024**3)),
            image_format=raw_format,
            image_optimize_enabled=bool(getattr(settings, "image_optimize_enabled", True)),
            max_width_bw=int(getattr(settings, "max_width_bw", 1280)),
            max_width_color=int(getattr(settings, "max_width_color", 1440)),
            max_slice_height=max(0, int(getattr(settings, "max_slice_height", 2400))),
            quality_bw=int(getattr(settings, "quality_bw", 75)),
            quality_color=int(getattr(settings, "quality_color", 80)),
            grayscale_threshold=float(getattr(settings, "grayscale_threshold", 3.5)),
            image_min_compress_bytes=int(getattr(settings, "image_min_compress_bytes", 100 * 1024)),
            telegraph_cover_jpeg=bool(getattr(settings, "telegraph_cover_jpeg", True)),
        )

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)

    @classmethod
    def from_dict(cls, data: dict[str, Any] | None, *, local_concurrency: int | None = None) -> ImagePolicy:
        raw = data if isinstance(data, dict) else {}
        raw_format = str(raw.get("image_format", "WEBP") or "WEBP").strip().upper()
        if raw_format == "JPG":
            raw_format = "JPEG"
        return cls(
            download_concurrency=max(1, int(local_concurrency or raw.get("download_concurrency") or 2)),
            max_page_bytes=int(raw.get("max_page_bytes", 30 * 1024 * 1024)),
            max_pixels=int(raw.get("max_pixels", 50_000_000)),
            max_chapter_pages=int(raw.get("max_chapter_pages", 2000)),
            max_task_bytes=int(raw.get("max_task_bytes", 10 * 1024**3)),
            image_format=raw_format,
            image_optimize_enabled=bool(raw.get("image_optimize_enabled", True)),
            max_width_bw=int(raw.get("max_width_bw", 1280)),
            max_width_color=int(raw.get("max_width_color", 1440)),
            max_slice_height=max(0, int(raw.get("max_slice_height", 2400))),
            quality_bw=int(raw.get("quality_bw", 75)),
            quality_color=int(raw.get("quality_color", 80)),
            grayscale_threshold=float(raw.get("grayscale_threshold", 3.5)),
            image_min_compress_bytes=int(raw.get("image_min_compress_bytes", 100 * 1024)),
            telegraph_cover_jpeg=bool(raw.get("telegraph_cover_jpeg", True)),
        )


@dataclass(slots=True)
class ChapterUploadResult:
    chapter_id: int
    source_id: str
    ordinal: int
    title: str
    pages: list[dict[str, Any]]
    image_urls: list[str]
    telegraph_url: str | None = None


def decode_json_list(raw: Any) -> list[Any]:
    if not raw:
        return []
    if isinstance(raw, list):
        return list(raw)
    if isinstance(raw, str):
        try:
            parsed = json.loads(raw)
        except json.JSONDecodeError:
            return []
        return parsed if isinstance(parsed, list) else []
    return []


async def guarded_call(check_fn: Callable[[str], None], task_id: str, awaitable):
    operation = asyncio.ensure_future(awaitable)
    try:
        while not operation.done():
            check_fn(task_id)
            await asyncio.wait({operation}, timeout=0.25)
        check_fn(task_id)
        return await operation
    finally:
        if not operation.done():
            operation.cancel()
        await asyncio.gather(operation, return_exceptions=True)


async def download_and_upload_manga(
    *,
    task_id: str,
    manga: Manga,
    chapter_records: list[dict[str, Any]],
    provider,
    policy: ImagePolicy,
    task_stage: Path,
    check_fn: Callable[[str], None],
    upload_fn: Callable[[Path, int, int, int, int], Awaitable[str]],
    on_progress: Callable[[str, str, str], Awaitable[None]] | None = None,
    on_pages_resolved: Callable[[dict[str, Any], list[dict[str, Any]]], Awaitable[None]] | None = None,
    on_chapter_uploaded: Callable[[dict[str, Any], list[dict[str, Any]], list[str]], Awaitable[None]] | None = None,
    capture_cover: bool = True,
) -> tuple[list[ChapterUploadResult], Path | None]:
    """Download, optimize, slice, and upload all pending chapters of a single book."""
    chapter_map = {c.source_id: c for c in manga.chapters}
    records = [r for r in chapter_records if r["source_id"] in chapter_map]
    task_stage.mkdir(parents=True, exist_ok=True)
    cover_path: Path | None = None
    results: list[ChapterUploadResult] = []

    async def _report(status: str, phase: str, progress: str) -> None:
        if on_progress is not None:
            await on_progress(status, phase, progress)

    for idx, record in enumerate(records, 1):
        check_fn(task_id)
        chapter = chapter_map[record["source_id"]]

        if record.get("telegraph_url"):
            results.append(
                ChapterUploadResult(
                    chapter_id=int(record["id"]),
                    source_id=str(record["source_id"]),
                    ordinal=int(chapter.ordinal),
                    title=str(chapter.title),
                    pages=decode_json_list(record.get("pages")),
                    image_urls=[str(u) for u in decode_json_list(record.get("image_urls")) if str(u).strip()],
                    telegraph_url=str(record["telegraph_url"]),
                )
            )
            continue

        existing_urls = [str(u).strip() for u in decode_json_list(record.get("image_urls")) if str(u).strip()]
        existing_pages = decode_json_list(record.get("pages"))
        if existing_urls:
            results.append(
                ChapterUploadResult(
                    chapter_id=int(record["id"]),
                    source_id=str(record["source_id"]),
                    ordinal=int(chapter.ordinal),
                    title=str(chapter.title),
                    pages=existing_pages,
                    image_urls=existing_urls,
                    telegraph_url=None,
                )
            )
            continue

        pages = tuple(Page(**p) for p in existing_pages) if existing_pages else None
        if pages is None:
            await _report(
                "DOWNLOADING",
                "download",
                f"章节 {chapter.ordinal}/{len(records)}: 正在获取分页信息",
            )
            pages = await guarded_call(check_fn, task_id, provider.get_pages(chapter.source_id))
            if not pages or len(pages) > policy.max_chapter_pages:
                raise JobError("PAGE_LIMIT", "章节为空或页数超出限制")
            pages_dicts = [asdict(p) for p in pages]
            if on_pages_resolved is not None:
                await on_pages_resolved(record, pages_dicts)
        else:
            pages_dicts = existing_pages

        if not pages or [p.number for p in pages] != list(range(1, len(pages) + 1)):
            raise JobError("BAD_PAGES", "章节页清单无效")

        chapter_stage = task_stage / str(record["id"])
        chapter_stage.mkdir(parents=True, exist_ok=True)

        await _report(
            "DOWNLOADING",
            "download",
            f"章节 {chapter.ordinal}/{len(records)}: 正在下载图片 (0/{len(pages)})",
        )
        if hasattr(provider, "download_batch"):
            pending = []
            for page in pages:
                candidates = staged_pages(chapter_stage, page.number)
                if len(candidates) != 1:
                    pending.append(page)
            if pending:
                await guarded_call(
                    check_fn,
                    task_id,
                    provider.download_batch(
                        pending,
                        chapter_stage,
                        policy.max_page_bytes,
                        policy.max_pixels,
                        policy.max_task_bytes,
                    ),
                )
        else:
            semaphore = asyncio.Semaphore(policy.download_concurrency)

            async def download_one(
                p: Page,
                stage: Path = chapter_stage,
                sem: asyncio.Semaphore = semaphore,
            ):
                async with sem:
                    check_fn(task_id)
                    candidates = staged_pages(stage, p.number)
                    if candidates:
                        return
                    partial = stage / f"{p.number:06d}.part"
                    try:
                        await guarded_call(
                            check_fn,
                            task_id,
                            provider.download(p, partial, policy.max_page_bytes),
                        )
                        ext = await asyncio.to_thread(validate_image, partial, policy.max_page_bytes, policy.max_pixels)
                        partial.replace(stage / f"{p.number:06d}{ext}")
                    finally:
                        partial.unlink(missing_ok=True)

            download_tasks = [asyncio.create_task(download_one(p)) for p in pages]
            try:
                await asyncio.gather(*download_tasks)
            except BaseException:
                for task in download_tasks:
                    task.cancel()
                await asyncio.gather(*download_tasks, return_exceptions=True)
                raise

        await _report(
            "UPLOADING",
            "upload",
            f"章节 {chapter.ordinal}/{len(records)}: 正在上传图片 (0/{len(pages)})",
        )

        image_urls: list[str] = []
        for p in pages:
            check_fn(task_id)
            candidates = staged_pages(chapter_stage, p.number)
            if len(candidates) != 1:
                raise JobError("BAD_IMAGE", f"缺少图片 {p.number}")
            img_file = candidates[0]

            is_first_image = idx == 1 and p.number == 1
            page_format = "JPEG" if (is_first_image and policy.telegraph_cover_jpeg) else policy.image_format

            if policy.image_optimize_enabled:
                img_file = await asyncio.to_thread(
                    optimize_image,
                    img_file,
                    max_width_bw=policy.max_width_bw,
                    max_width_color=policy.max_width_color,
                    quality_bw=policy.quality_bw,
                    quality_color=policy.quality_color,
                    grayscale_threshold=policy.grayscale_threshold,
                    min_bytes=policy.image_min_compress_bytes,
                    image_format=page_format,
                )
                upload_files = await asyncio.to_thread(
                    slice_tall_image,
                    img_file,
                    max_slice_height=policy.max_slice_height,
                    quality_bw=policy.quality_bw,
                    quality_color=policy.quality_color,
                    grayscale_threshold=policy.grayscale_threshold,
                    image_format=policy.image_format,
                    first_slice_format=page_format,
                )
            else:
                if is_first_image and policy.telegraph_cover_jpeg and img_file.suffix.lower() == ".webp":
                    img_file = await asyncio.to_thread(
                        optimize_image,
                        img_file,
                        max_width_bw=0,
                        max_width_color=0,
                        quality_bw=90,
                        quality_color=90,
                        min_bytes=0,
                        image_format="JPEG",
                    )
                upload_files = [img_file]

            total_slices = len(upload_files)
            for slice_idx, upload_file in enumerate(upload_files, start=1):
                if capture_cover and cover_path is None and p.number == 1:
                    candidate_cover = task_stage / f"cover{upload_file.suffix}"
                    await asyncio.to_thread(shutil.copy2, upload_file, candidate_cover)
                    cover_path = candidate_cover

                img_url = await guarded_call(
                    check_fn,
                    task_id,
                    upload_fn(upload_file, chapter.ordinal, p.number, slice_idx, total_slices),
                )
                image_urls.append(img_url)
                upload_file.unlink(missing_ok=True)

            await _report(
                "UPLOADING",
                "upload",
                f"章节 {chapter.ordinal}/{len(records)}: 正在上传图片 ({p.number}/{len(pages)})",
            )

        if on_chapter_uploaded is not None:
            await on_chapter_uploaded(record, pages_dicts, image_urls)

        results.append(
            ChapterUploadResult(
                chapter_id=int(record["id"]),
                source_id=str(record["source_id"]),
                ordinal=int(chapter.ordinal),
                title=str(chapter.title),
                pages=pages_dicts,
                image_urls=image_urls,
                telegraph_url=None,
            )
        )
        await asyncio.to_thread(shutil.rmtree, chapter_stage, ignore_errors=True)

    return results, cover_path
