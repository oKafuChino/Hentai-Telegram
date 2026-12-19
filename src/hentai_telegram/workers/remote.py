"""Stateless remote worker client and runner for multi-node download."""

from __future__ import annotations

import asyncio
import errno
import logging
import os
import platform
import random
import re
import shutil
import sys
import time
from pathlib import Path
from typing import Any

import aiohttp

from hentai_telegram.config import WorkerNodeSettings
from hentai_telegram.db.store import decode_manga
from hentai_telegram.domain.errors import Cancelled, DiskLow, JobError, LeaseLostError
from hentai_telegram.domain.models import GALLERY_SOURCES
from hentai_telegram.integrations.telegraph import TelegraphClient, TelegraphError
from hentai_telegram.providers.builtin import JmProvider
from hentai_telegram.providers.command import CommandProvider
from hentai_telegram.providers.ehentai import EHentaiProvider
from hentai_telegram.providers.exhentai import ExHentaiProvider
from hentai_telegram.providers.nhentai import NHentaiProvider
from hentai_telegram.storage.cbz import contained
from hentai_telegram.web.node_info import _read_git_revision, _read_process_memory_mb
from hentai_telegram.workers.pipeline import (
    ImagePolicy,
    download_and_upload_manga,
)

logger = logging.getLogger(__name__)


class RemoteWorkerClient:
    """HTTPS Pull API client talking to the Master node."""

    def __init__(
        self,
        master_url: str,
        token: str,
        session: aiohttp.ClientSession,
        *,
        timeout_seconds: float = 30.0,
    ):
        self.master_url = master_url.rstrip("/")
        self.token = token
        self.session = session
        self.timeout = aiohttp.ClientTimeout(total=timeout_seconds)

    def _headers(self) -> dict[str, str]:
        return {"Authorization": f"Bearer {self.token}"}

    async def _post_json(
        self,
        path: str,
        payload: dict[str, Any] | None = None,
        *,
        allow_no_content: bool = False,
    ) -> dict[str, Any] | None:
        url = f"{self.master_url}{path}" if self.master_url else path
        async with self.session.post(
            url,
            json=payload if payload is not None else {},
            headers=self._headers(),
            timeout=self.timeout,
        ) as resp:
            if allow_no_content and resp.status == 204:
                return None
            try:
                body = await resp.json(content_type=None)
            except (ValueError, aiohttp.ClientError):
                body = None
            if resp.status == 409:
                msg = (body or {}).get("error") if isinstance(body, dict) else "任务租约冲突"
                raise LeaseLostError(str(msg))
            if resp.status >= 400 or not isinstance(body, dict) or not body.get("ok"):
                err = (body or {}).get("error") if isinstance(body, dict) else f"HTTP {resp.status}"
                raise JobError(
                    "MASTER_API_ERROR",
                    f"Master 接口请求失败 ({resp.status}): {err}",
                    retryable=resp.status >= 500 or resp.status == 429,
                )
            return body.get("data")

    async def heartbeat(self, payload: dict[str, Any]) -> dict[str, Any]:
        res = await self._post_json("/api/worker/v1/heartbeat", payload)
        return res or {}

    async def claim_task(
        self,
        capabilities: list[str] | tuple[str, ...],
        *,
        meta: dict[str, Any] | None = None,
    ) -> dict[str, Any] | None:
        return await self._post_json(
            "/api/worker/v1/tasks/claim",
            {"capabilities": list(capabilities), "meta": meta or {}},
            allow_no_content=True,
        )

    async def report_progress(
        self,
        task_id: str,
        lease_token: str,
        *,
        status: str | None = None,
        phase: str | None = None,
        progress: str | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {"lease_token": lease_token}
        if status is not None:
            payload["status"] = status
        if phase is not None:
            payload["phase"] = phase
        if progress is not None:
            payload["progress"] = progress
        res = await self._post_json(f"/api/worker/v1/tasks/{task_id}/progress", payload)
        return res or {}

    async def checkpoint_chapter(
        self,
        task_id: str,
        chapter_id: int,
        lease_token: str,
        *,
        pages: list[dict[str, Any]] | None = None,
        image_urls: list[str] | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {"lease_token": lease_token}
        if pages is not None:
            payload["pages"] = pages
        if image_urls is not None:
            payload["image_urls"] = image_urls
        res = await self._post_json(
            f"/api/worker/v1/tasks/{task_id}/chapters/{chapter_id}/checkpoint",
            payload,
        )
        return res or {}

    async def complete_task(
        self,
        task_id: str,
        lease_token: str,
        chapters_payload: list[dict[str, Any]],
    ) -> dict[str, Any]:
        res = await self._post_json(
            f"/api/worker/v1/tasks/{task_id}/complete",
            {"lease_token": lease_token, "chapters": chapters_payload},
        )
        return res or {}

    async def fail_task(
        self,
        task_id: str,
        lease_token: str,
        *,
        error_code: str,
        error: str,
        retryable: bool = False,
        delay: float = 0.0,
        cancelled: bool = False,
    ) -> dict[str, Any]:
        res = await self._post_json(
            f"/api/worker/v1/tasks/{task_id}/fail",
            {
                "lease_token": lease_token,
                "error_code": error_code,
                "error": error,
                "retryable": retryable,
                "delay": delay,
                "cancelled": cancelled,
            },
        )
        return res or {}

    async def presign_upload(
        self,
        task_id: str,
        lease_token: str,
        *,
        chapter_ordinal: int,
        page_token: int | str,
        ext: str,
    ) -> dict[str, Any]:
        res = await self._post_json(
            "/api/worker/v1/storage/presign",
            {
                "task_id": task_id,
                "lease_token": lease_token,
                "chapter_ordinal": chapter_ordinal,
                "page_token": page_token,
                "ext": ext,
            },
        )
        assert res is not None
        return res


def build_worker_providers(settings: WorkerNodeSettings) -> dict[str, Any]:
    caps = set(settings.capabilities)
    providers: dict[str, Any] = {}
    if "jmcomic" in caps:
        provider_type = CommandProvider if os.getenv("PROVIDER_COMMAND") else JmProvider
        providers["jmcomic"] = provider_type(settings.provider_command, settings.operation_timeout)
    if "exhentai" in caps:
        providers["exhentai"] = ExHentaiProvider(
            settings.exhentai_cookie,
            settings.operation_timeout,
            settings.max_chapter_pages,
        )
    if "ehentai" in caps:
        providers["ehentai"] = EHentaiProvider(
            settings.operation_timeout,
            settings.max_chapter_pages,
        )
    if "nhentai" in caps:
        providers["nhentai"] = NHentaiProvider(
            settings.operation_timeout,
            settings.max_chapter_pages,
            api_key=settings.nhentai_api_key,
        )
    return providers


class RemoteWorkerRunner:
    """Stateless download worker that pulls at most 1 book at a time from Master."""

    def __init__(
        self,
        settings: WorkerNodeSettings,
        *,
        providers: dict[str, Any] | None = None,
        client: RemoteWorkerClient | None = None,
        s3_client=None,
        upload_session: aiohttp.ClientSession | None = None,
    ):
        self.settings = settings
        self.providers = providers if providers is not None else build_worker_providers(settings)
        self.client = client
        self.s3_client = s3_client
        self.upload_session = upload_session
        self.root = Path(settings.storage_root).resolve()
        self.staging = self.root / "staging"
        self.staging.mkdir(parents=True, exist_ok=True)
        self.started_monotonic = time.monotonic()
        self.heartbeat = time.monotonic()
        self.current_task: str | None = None
        self._cancel_requested = False
        self._lease_lost = False
        self._git_revision: str | None = None

    def _has_low_disk(self) -> bool:
        return bool(
            self.settings.disk_space_check_enabled
            and shutil.disk_usage(self.root).free < self.settings.min_free_space_gb * 1024**3
        )

    def check(self, _task_id: str):
        self.heartbeat = time.monotonic()
        if self._cancel_requested:
            raise Cancelled()
        if self._lease_lost:
            raise LeaseLostError()
        if self._has_low_disk():
            raise DiskLow()

    async def collect_telemetry(self) -> dict[str, Any]:
        if self._git_revision is None:
            self._git_revision = await asyncio.to_thread(_read_git_revision)
        try:
            usage = await asyncio.to_thread(shutil.disk_usage, self.root)
            disk = {
                "free_bytes": int(usage.free),
                "total_bytes": int(usage.total),
                "used_bytes": int(usage.used),
                "free_gb": round(usage.free / (1024**3), 2),
                "total_gb": round(usage.total / (1024**3), 2),
                "used_percent": round((usage.used / usage.total) * 100, 1) if usage.total else 0.0,
            }
        except OSError:
            disk = {
                "free_bytes": None,
                "total_bytes": None,
                "used_bytes": None,
                "free_gb": None,
                "total_gb": None,
                "used_percent": None,
            }
        memory = await asyncio.to_thread(_read_process_memory_mb)
        return {
            "uptime_seconds": max(0, int(time.monotonic() - self.started_monotonic)),
            "disk": disk,
            "memory": memory,
            "python_version": sys.version.split()[0],
            "platform": platform.system(),
            "git_revision": self._git_revision,
            "download_concurrency": self.settings.download_concurrency,
            "pid": os.getpid(),
        }

    async def _upload_presigned_put(
        self,
        client: RemoteWorkerClient,
        http_session: aiohttp.ClientSession,
        task_id: str,
        lease_token: str,
        upload_file: Path,
        chapter_ordinal: int,
        page_token: int | str,
    ) -> str:
        ext = upload_file.suffix.lower() or ".webp"
        file_bytes = await asyncio.to_thread(upload_file.read_bytes)
        signed = await client.presign_upload(
            task_id,
            lease_token,
            chapter_ordinal=chapter_ordinal,
            page_token=page_token,
            ext=ext,
        )
        for attempt in range(3):
            try:
                async with http_session.put(
                    signed["upload_url"],
                    data=file_bytes,
                    headers=signed.get("headers") or {},
                    timeout=aiohttp.ClientTimeout(total=120),
                ) as resp:
                    if resp.status in (200, 201, 204):
                        return str(signed["public_url"])
                    text = await resp.text()
                    if resp.status == 403 and attempt == 0:
                        signed = await client.presign_upload(
                            task_id,
                            lease_token,
                            chapter_ordinal=chapter_ordinal,
                            page_token=page_token,
                            ext=ext,
                        )
                        continue
                    if (resp.status == 429 or resp.status >= 500) and attempt < 2:
                        await asyncio.sleep(1 + attempt)
                        continue
                    raise TelegraphError(f"预签名直传失败 HTTP {resp.status}: {text[:200]}")
            except (TimeoutError, aiohttp.ClientError) as exc:
                if attempt == 2:
                    raise TelegraphError(f"预签名直传连接失败: {exc}") from exc
                await asyncio.sleep(1 + attempt)
        raise TelegraphError("预签名直传重试耗尽")

    async def _lease_keepalive(
        self,
        client: RemoteWorkerClient,
        task_id: str,
        lease_token: str,
        interval: float,
    ) -> None:
        failures = 0
        safe_interval = max(1.0, float(interval))
        while True:
            await asyncio.sleep(safe_interval)
            self.heartbeat = time.monotonic()
            try:
                res = await client.report_progress(task_id, lease_token)
                failures = 0
                if res.get("cancel_requested"):
                    self._cancel_requested = True
                    break
            except LeaseLostError:
                self._lease_lost = True
                break
            except Exception as exc:  # noqa: BLE001
                failures += 1
                logger.warning("worker_lease_keepalive_failed task=%s count=%s error=%s", task_id, failures, exc)
                if failures >= 3:
                    self._lease_lost = True
                    break

    async def run_once(self) -> bool:
        if self.client is not None:
            return await self._run_once_with_client(self.client, self.upload_session)

        async with aiohttp.ClientSession(trust_env=True) as session:
            client = RemoteWorkerClient(
                self.settings.master_url,
                self.settings.worker_token,
                session,
            )
            return await self._run_once_with_client(client, session)

    async def _run_once_with_client(
        self,
        client: RemoteWorkerClient,
        upload_session: aiohttp.ClientSession | None,
    ) -> bool:
        self.heartbeat = time.monotonic()
        telemetry = await self.collect_telemetry()
        low_disk = self._has_low_disk()
        hb = await client.heartbeat({
            "status": "DEGRADED" if low_disk else "ONLINE",
            "capabilities": list(self.settings.capabilities),
            "meta": telemetry,
            "last_error": "本地磁盘空间不足" if low_disk else "",
        })
        if low_disk or hb.get("drain_requested") or not hb.get("enabled", True):
            return False

        claimed = await client.claim_task(self.settings.capabilities, meta=telemetry)
        if claimed is None:
            return False

        task_info = claimed["task"]
        task_id = str(task_info["id"])
        lease_token = str(task_info["lease_token"])
        manga = decode_manga(task_info["snapshot"])
        chapter_records = list(claimed.get("chapters") or [])
        policy = ImagePolicy.from_dict(
            claimed.get("policy"),
            local_concurrency=self.settings.download_concurrency,
        )
        storage_cfg = claimed.get("storage") or {}
        storage_mode = str(storage_cfg.get("mode") or "http")
        hb_interval = float(claimed.get("heartbeat_interval") or self.settings.heartbeat_interval)

        self.current_task = task_id
        self._cancel_requested = False
        self._lease_lost = False
        task_stage = contained(self.staging, task_id)
        keepalive = asyncio.create_task(self._lease_keepalive(client, task_id, lease_token, hb_interval))

        own_session: aiohttp.ClientSession | None = None
        if upload_session is None:
            own_session = aiohttp.ClientSession(trust_env=True)
            http_session = own_session
        else:
            http_session = upload_session

        last_progress_sent = 0.0
        last_status_phase: tuple[str, str] | None = None

        async def _on_progress(status: str, phase: str, progress: str) -> None:
            nonlocal last_progress_sent, last_status_phase
            now_mono = time.monotonic()
            changed_state = (status, phase) != last_status_phase
            if not changed_state and (now_mono - last_progress_sent) < 2.0:
                return
            last_progress_sent = now_mono
            last_status_phase = (status, phase)
            res = await client.report_progress(
                task_id,
                lease_token,
                status=status,
                phase=phase,
                progress=progress,
            )
            if res.get("cancel_requested"):
                self._cancel_requested = True

        async def _on_pages(record: dict, pages_dicts: list[dict]) -> None:
            res = await client.checkpoint_chapter(
                task_id,
                int(record["id"]),
                lease_token,
                pages=pages_dicts,
            )
            if res.get("cancel_requested"):
                self._cancel_requested = True

        async def _on_chapter_uploaded(record: dict, pages_dicts: list[dict], image_urls: list[str]) -> None:
            res = await client.checkpoint_chapter(
                task_id,
                int(record["id"]),
                lease_token,
                pages=pages_dicts,
                image_urls=image_urls,
            )
            if res.get("cancel_requested"):
                self._cancel_requested = True

        telegraph_fallback = TelegraphClient(
            upload_url=str(storage_cfg.get("upload_url") or self.settings.telegraph_upload_url),
            catbox_userhash=self.settings.catbox_userhash,
            s3_client=self.s3_client,
        )
        version_token = re.sub(r"[^A-Za-z0-9_-]", "", lease_token)[:8] or "v1"

        async def _upload_fn(
            upload_file: Path,
            chapter_ordinal: int,
            page_number: int,
            slice_idx: int,
            total_slices: int,
        ) -> str:
            page_token: int | str = (
                page_number if total_slices == 1 else f"{page_number:04d}_{slice_idx:02d}"
            )
            if storage_mode == "presigned_s3":
                return await self._upload_presigned_put(
                    client,
                    http_session,
                    task_id,
                    lease_token,
                    upload_file,
                    chapter_ordinal,
                    page_token,
                )
            key = None
            if self.s3_client and self.s3_client.is_configured():
                from hentai_telegram.domain.models import manga_storage_id

                key = self.s3_client.build_key(
                    manga_storage_id(manga.source, manga.source_id),
                    chapter_ordinal,
                    page_token,
                    upload_file.suffix,
                    version=version_token,
                )
            return await telegraph_fallback.upload_image(http_session, upload_file, key=key)

        async def _safe_fail(**kwargs) -> None:
            try:
                await client.fail_task(task_id, lease_token, **kwargs)
            except (LeaseLostError, JobError, aiohttp.ClientError, TimeoutError) as fail_exc:
                logger.warning("remote_worker_fail_report_skipped task=%s error=%s", task_id, fail_exc)

        try:
            provider = self.providers.get(manga.source)
            if provider is None:
                source_name = GALLERY_SOURCES.get(manga.source, (manga.source,))[0]
                raise JobError(
                    f"{manga.source.upper()}_CONFIG",
                    f"工作节点未启用或未配置 {source_name}",
                    retryable=True,
                )

            results, _ = await download_and_upload_manga(
                task_id=task_id,
                manga=manga,
                chapter_records=chapter_records,
                provider=provider,
                policy=policy,
                task_stage=task_stage,
                check_fn=self.check,
                upload_fn=_upload_fn,
                on_progress=_on_progress,
                on_pages_resolved=_on_pages,
                on_chapter_uploaded=_on_chapter_uploaded,
                capture_cover=False,
            )

            # Chapters were already checkpointed individually via on_chapter_uploaded;
            # avoid re-sending full pages/image_urls arrays against the 2 MiB body limit.
            chapters_payload = [
                {"chapter_id": r.chapter_id}
                for r in results
                if not r.telegraph_url
            ]
            await client.complete_task(task_id, lease_token, chapters_payload)
        except LeaseLostError as exc:
            logger.warning("remote_worker_lease_lost task=%s reason=%s", task_id, exc)
        except Cancelled as exc:
            await _safe_fail(
                error_code=exc.code,
                error=str(exc),
                cancelled=True,
            )
        except DiskLow as exc:
            await _safe_fail(
                error_code=exc.code,
                error=str(exc),
                retryable=True,
            )
        except JobError as exc:
            attempts = int(task_info.get("attempts") or 0) + 1
            delay = max(exc.delay, min(300, 2**attempts + random.random())) if exc.retryable else 0.0
            await _safe_fail(
                error_code=exc.code,
                error=str(exc),
                retryable=exc.retryable,
                delay=delay,
            )
        except OSError as exc:
            code = "DISK_FULL" if exc.errno == errno.ENOSPC else "FILESYSTEM"
            msg = "工作节点磁盘已满" if exc.errno == errno.ENOSPC else "工作节点文件系统读写失败"
            await _safe_fail(
                error_code=code,
                error=msg,
                retryable=True,
            )
        except (TimeoutError, aiohttp.ClientError) as exc:
            attempts = int(task_info.get("attempts") or 0) + 1
            delay = min(300.0, 2**attempts + random.random())
            await _safe_fail(
                error_code="NETWORK",
                error=f"与主节点或图床通信失败: {exc}",
                retryable=True,
                delay=delay,
            )
        except asyncio.CancelledError:
            try:
                await asyncio.shield(
                    asyncio.wait_for(
                        _safe_fail(
                            error_code="WORKER_SHUTDOWN",
                            error="工作节点关闭，释放任务租约",
                            retryable=True,
                            delay=1.0,
                        ),
                        timeout=3.0,
                    )
                )
            except Exception:  # noqa: BLE001, S110
                pass
            raise
        except Exception as exc:
            logger.exception("remote_worker_failure task=%s", task_id)
            await _safe_fail(
                error_code="INTERNAL",
                error=f"工作节点内部错误: {exc}",
                retryable=False,
            )
        finally:
            keepalive.cancel()
            await asyncio.gather(keepalive, return_exceptions=True)
            if own_session is not None:
                await own_session.close()
            self.current_task = None
            self._cancel_requested = False
            self._lease_lost = False
            if task_stage.exists():
                shutil.rmtree(task_stage, ignore_errors=True)

        return True

    async def run(self):
        logger.info(
            "worker_node_started master=%s sources=%s",
            self.settings.master_url,
            ",".join(self.settings.capabilities),
        )
        while True:
            try:
                did_work = await self.run_once()
                if not did_work:
                    await asyncio.sleep(self.settings.poll_interval)
            except asyncio.CancelledError:
                raise
            except Exception as exc:  # noqa: BLE001
                logger.warning("worker_node_loop_error error=%s", exc)
                await asyncio.sleep(self.settings.poll_interval)
