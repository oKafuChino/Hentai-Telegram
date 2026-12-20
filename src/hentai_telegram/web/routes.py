"""REST API routes and background job runner for the Telegram Mini App."""

from __future__ import annotations

import asyncio
import json
import logging
import math
import re
import time
import uuid
from datetime import datetime
from html import escape
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

from aiogram.types import BufferedInputFile
from aiohttp import web

from hentai_telegram.bot.app import MAX_BATCH_ITEMS, _batch_cancel_markup, parse_batch_lines
from hentai_telegram.bot.presentation import (
    build_library_excel,
    describe_batch,
    format_library_summary,
)
from hentai_telegram.db.store import _SOURCE_ALIASES, Store
from hentai_telegram.domain.errors import JobError, LeaseConflictError, SubmissionSkippedError
from hentai_telegram.domain.models import (
    GALLERY_SOURCES,
    manga_display_id,
    manga_storage_id,
    normalize_tags,
)
from hentai_telegram.providers.reference import (
    GALLERY_ID,
    parse_gallery_reference,
    resolve_submission_reference,
)
from hentai_telegram.services.channel_push import channel_post_link
from hentai_telegram.services.diagnostics import redact_secrets
from hentai_telegram.services.tasks import sync_library_to_r2
from hentai_telegram.web.auth import TG_SESSION_KEY, USER_ID_KEY, WORKER_NODE_KEY
from hentai_telegram.workers.pipeline import ImagePolicy

logger = logging.getLogger(__name__)


def _safe_error(exc: BaseException) -> str:
    return redact_secrets(exc, max_len=500)


def _strict_bool(value: Any, name: str) -> bool:
    if isinstance(value, bool):
        return value
    raise ValueError(f"{name} 必须是布尔值")


def _json_ok(data: Any = None, *, status: int = 200) -> web.Response:
    payload = {"ok": True}
    if data is not None:
        payload["data"] = data
    return web.json_response(payload, status=status)


def _json_error(message: str, *, status: int = 400, code: str = "BAD_REQUEST") -> web.Response:
    return web.json_response({"ok": False, "code": code, "error": message}, status=status)


async def _read_json(request: web.Request) -> dict[str, Any]:
    if not request.can_read_body:
        return {}
    try:
        data = await request.json()
    except (ValueError, UnicodeDecodeError) as exc:
        raise web.HTTPBadRequest(
            text=json.dumps({"ok": False, "code": "INVALID_JSON", "error": "请求 JSON 格式无效"}),
            content_type="application/json",
        ) from exc
    if not isinstance(data, dict):
        raise web.HTTPBadRequest(
            text=json.dumps({"ok": False, "code": "INVALID_JSON", "error": "请求体必须是 JSON 对象"}),
            content_type="application/json",
        )
    return data


def _normalize_source(raw: str) -> str:
    key = (raw or "").strip().lower()
    if key in _SOURCE_ALIASES:
        return _SOURCE_ALIASES[key]
    raise ValueError(f"不支持的图源: {raw}")


def _original_work_url(source: str, source_id: str, chapters: list[dict] | None = None) -> str | None:
    clean_id = str(source_id or "").strip()
    if source in {"jmcomic", "jm"}:
        album_id = clean_id[2:] if clean_id.upper().startswith("JM") else clean_id
        if re.fullmatch(GALLERY_ID, album_id):
            return f"https://18comic.vip/album/{album_id}/"
    elif source == "nhentai":
        if re.fullmatch(GALLERY_ID, clean_id):
            return f"https://nhentai.net/g/{clean_id}/"
    elif source in GALLERY_SOURCES and chapters:
        for ch in chapters:
            ref = str(ch.get("source_id") or "")
            try:
                gid, url = parse_gallery_reference(ref, source, allow_id=False)
                if gid == clean_id:
                    return url
            except ValueError:
                continue
    return None


def _parse_telegraph_urls(ch: dict) -> list[str]:
    urls: list[str] = []
    raw_multi = ch.get("telegraph_urls")
    if isinstance(raw_multi, str) and raw_multi.strip().startswith("["):
        try:
            parsed = json.loads(raw_multi)
            if isinstance(parsed, list):
                urls.extend(str(u).strip() for u in parsed if isinstance(u, str) and u.strip())
        except json.JSONDecodeError:
            pass
    elif isinstance(raw_multi, list):
        urls.extend(str(u).strip() for u in raw_multi if isinstance(u, str) and u.strip())
    single = str(ch.get("telegraph_url") or "").strip()
    if single and single not in urls:
        urls.insert(0, single)
    return urls


def _format_task_summary(task: dict, channel_id: str) -> dict[str, Any]:
    snap = {}
    raw_snap = task.get("snapshot")
    if isinstance(raw_snap, str):
        try:
            snap = json.loads(raw_snap)
        except json.JSONDecodeError:
            snap = {}
    elif isinstance(raw_snap, dict):
        snap = raw_snap

    source = task.get("source") or snap.get("source") or "jmcomic"
    source_id = str(task.get("jm_id") or snap.get("source_id") or "")
    title = task.get("title") or snap.get("title") or ""
    c_msg_id = task.get("channel_message_id")
    c_link = channel_post_link(channel_id, c_msg_id) if (c_msg_id and channel_id) else None
    return {
        "id": task["id"],
        "manga_id": task.get("manga_id"),
        "source": source,
        "source_id": source_id,
        "display_id": manga_display_id(source, source_id) if source_id else "",
        "title": title,
        "status": task["status"],
        "phase": task.get("phase") or "",
        "progress": task.get("progress") or "",
        "error_code": task.get("error_code"),
        "error": task.get("error"),
        "channel_message_id": c_msg_id,
        "channel_link": c_link,
        "assigned_node_id": task.get("assigned_node_id"),
        "assigned_node_name": task.get("assigned_node_name"),
        "created_at": task.get("created_at"),
        "updated_at": task.get("updated_at"),
    }


def _serialize_batch(batch: dict, store: Store, channel_id: str) -> dict[str, Any]:
    raw_items = batch.get("items")
    if isinstance(raw_items, str):
        try:
            items = json.loads(raw_items)
        except json.JSONDecodeError:
            items = []
    elif isinstance(raw_items, list):
        items = raw_items
    else:
        items = []

    task_ids = [str(it["task_id"]) for it in items if isinstance(it, dict) and it.get("task_id")]
    tasks_by_id = store.get_tasks_by_ids(task_ids) if task_ids else {}

    stats = {
        "total": len(items),
        "pending": 0,
        "queued": 0,
        "skipped": 0,
        "submit_failed": 0,
        "completed": 0,
        "active": 0,
        "failed": 0,
        "cancelled": 0,
    }
    enriched_items: list[dict[str, Any]] = []
    for idx, entry in enumerate(items, 1):
        if not isinstance(entry, dict):
            continue
        state = str(entry.get("state") or "pending")
        task_id = entry.get("task_id")
        task = tasks_by_id.get(task_id) if task_id else None
        source = (task or {}).get("source") or entry.get("source") or ""
        source_id = str((task or {}).get("jm_id") or entry.get("source_id") or "")
        display_id = manga_display_id(source, source_id) if (source and source_id) else str(entry.get("raw") or "")
        title = (task or {}).get("title") or entry.get("title") or ""
        task_status = (task or {}).get("status")
        c_msg_id = (task or {}).get("channel_message_id")
        c_link = channel_post_link(channel_id, c_msg_id) if (c_msg_id and channel_id) else None

        if state == "pending":
            stats["pending"] += 1
        elif state == "skipped":
            stats["skipped"] += 1
        elif state == "failed":
            stats["submit_failed"] += 1
        else:
            stats["queued"] += 1
            if task_status == "COMPLETED":
                stats["completed"] += 1
            elif task_status == "FAILED":
                stats["failed"] += 1
            elif task_status == "CANCELLED":
                stats["cancelled"] += 1
            elif task is not None:
                stats["active"] += 1

        enriched_items.append({
            "index": idx,
            "raw": entry.get("raw", ""),
            "source": source,
            "source_id": source_id,
            "display_id": display_id,
            "title": title,
            "state": state,
            "reason": entry.get("reason", ""),
            "task_id": task_id,
            "task_status": task_status,
            "assigned_node_id": (task or {}).get("assigned_node_id"),
            "assigned_node_name": (task or {}).get("assigned_node_name"),
            "progress": (task or {}).get("progress") or "",
            "error": (task or {}).get("error") or "",
            "channel_link": c_link,
        })

    submit_state = str(batch.get("submit_state") or "READY")
    has_active = submit_state == "SUBMITTING" or stats["active"] > 0
    return {
        "id": batch["id"],
        "user_id": batch["user_id"],
        "completed": bool(batch.get("completed")),
        "submit_state": submit_state,
        "submit_progress": batch.get("submit_progress") or "",
        "has_active": has_active,
        "stats": stats,
        "items": enriched_items,
        "created_at": batch["created_at"],
        "updated_at": batch["updated_at"],
    }


class JobTracker:
    """In-memory tracker for short-lived asynchronous management actions."""

    def __init__(self, max_jobs: int = 100):
        self._jobs: dict[str, dict[str, Any]] = {}
        self._max_jobs = max_jobs

    def create(self, kind: str, user_id: int, progress: str = "准备中...") -> dict[str, Any]:
        now = time.time()
        job_id = uuid.uuid4().hex
        job = {
            "id": job_id,
            "kind": kind,
            "user_id": user_id,
            "status": "RUNNING",
            "progress": progress,
            "result": None,
            "error": None,
            "created_at": now,
            "updated_at": now,
        }
        self._jobs[job_id] = job
        while len(self._jobs) > self._max_jobs:
            oldest_finished = next(
                (jid for jid, j in self._jobs.items() if j["status"] != "RUNNING"),
                next(iter(self._jobs)),
            )
            self._jobs.pop(oldest_finished, None)
        return dict(job)

    def update(self, job_id: str, **kwargs):
        job = self._jobs.get(job_id)
        if not job:
            return
        job.update(kwargs)
        job["updated_at"] = time.time()

    def get(self, job_id: str) -> dict[str, Any] | None:
        job = self._jobs.get(job_id)
        return dict(job) if job else None


class MiniAppHandlers:
    """Route handlers backed by existing TaskService, Store, and NodeInspector."""

    def __init__(
        self,
        *,
        settings,
        store: Store,
        service,
        diagnostics,
        publisher,
        node_inspector,
        bot=None,
        s3_client=None,
        storage_root: Path | None = None,
        telegraph=None,
        updater=None,
    ):
        self.settings = settings
        self.store = store
        self.service = service
        self.diagnostics = diagnostics
        self.publisher = publisher
        self.node_inspector = node_inspector
        self.bot = bot
        self.s3_client = s3_client
        self.storage_root = storage_root
        self.telegraph = telegraph
        self.updater = updater
        self.jobs = JobTracker()
        self.background_tasks: set[asyncio.Task] = set()

    def spawn_background(self, coro) -> asyncio.Task:
        task = asyncio.create_task(coro)
        self.background_tasks.add(task)
        task.add_done_callback(self.background_tasks.discard)
        return task

    async def shutdown(self):
        pending = list(self.background_tasks)
        for t in pending:
            t.cancel()
        if pending:
            await asyncio.gather(*pending, return_exceptions=True)

    async def get_me(self, request: web.Request) -> web.Response:
        session = request[TG_SESSION_KEY]
        channel_id = str(self.settings.telegram_channel_id or "").strip()
        channel_url = f"https://t.me/{channel_id[1:]}" if channel_id.startswith("@") else None
        revision = await self.node_inspector.get_git_revision()
        return _json_ok({
            "user": session["user"],
            "channel_id": channel_id,
            "channel_url": channel_url,
            "send_bot_notifications": self.settings.miniapp_send_bot_notifications,
            "r2_configured": bool(self.s3_client and self.s3_client.is_configured()),
            "updater_configured": self.updater is not None,
            "git_revision": revision,
            "max_batch_items": MAX_BATCH_ITEMS,
            "features": {
                "multi_node": bool(getattr(self.settings, "multi_node_enabled", False)),
                "metadata_edit": True,
            },
        })

    async def get_overview(self, request: web.Request) -> web.Response:
        stats = self.store.overview_stats()
        local_node = await self.node_inspector.collect_local_snapshot()
        channel_id = str(self.settings.telegram_channel_id or "").strip()
        recent_rows = self.store.tasks(limit=10, active_only=False)
        recent_tasks = [_format_task_summary(row, channel_id) for row in recent_rows]
        return _json_ok({
            "stats": stats,
            "local_node": local_node,
            "recent_tasks": recent_tasks,
        })

    async def preview_batch(self, request: web.Request) -> web.Response:
        body = await _read_json(request)
        text = str(body.get("text") or "")
        raw_source = str(body.get("gallery_source") or "").strip()
        gallery_source = None
        if raw_source:
            try:
                gallery_source = _normalize_source(raw_source)
                if gallery_source == "jmcomic":
                    gallery_source = None
            except ValueError as exc:
                return _json_error(str(exc), status=400)

        items, global_force = parse_batch_lines(text)
        domains = self.service.domains if isinstance(getattr(self.service, "domains", None), tuple) else ()
        seen: set[tuple[str, str]] = set()
        parsed_items: list[dict[str, Any]] = []
        valid_count = 0
        duplicate_count = 0
        invalid_count = 0

        for idx, (raw_ref, line_force) in enumerate(items[:MAX_BATCH_ITEMS], 1):
            eff_force = global_force or line_force
            try:
                target_source, source_id, canonical_ref = resolve_submission_reference(
                    raw_ref,
                    gallery_source=gallery_source,
                    domains=domains,
                )
            except ValueError as exc:
                invalid_count += 1
                parsed_items.append({
                    "index": idx,
                    "raw": raw_ref[:120],
                    "valid": False,
                    "duplicate": False,
                    "force": eff_force,
                    "source": gallery_source or "",
                    "source_id": "",
                    "display_id": raw_ref[:40],
                    "existing_status": None,
                    "reason": str(exc),
                })
                continue

            key = (target_source, source_id)
            is_dup = key in seen
            if is_dup and not eff_force:
                duplicate_count += 1
            else:
                valid_count += 1
                seen.add(key)

            existing = self.store.get_manga_with_details(target_source, source_id)
            existing_status = None
            if existing and existing.get("tasks"):
                existing_status = existing["tasks"][0].get("status")

            parsed_items.append({
                "index": idx,
                "raw": raw_ref[:120],
                "valid": True,
                "duplicate": is_dup,
                "force": eff_force,
                "source": target_source,
                "source_id": source_id,
                "display_id": manga_display_id(target_source, source_id),
                "canonical_ref": canonical_ref,
                "existing_status": existing_status,
                "reason": "批内重复（未启用 force 将跳过）" if (is_dup and not eff_force) else (
                    "已在库中（未启用 force 将跳过）" if (existing_status == "COMPLETED" and not eff_force) else ""
                ),
            })

        return _json_ok({
            "total": len(items),
            "exceeds_limit": len(items) > MAX_BATCH_ITEMS,
            "max_items": MAX_BATCH_ITEMS,
            "global_force": global_force,
            "valid_count": valid_count,
            "duplicate_count": duplicate_count,
            "invalid_count": invalid_count,
            "items": parsed_items,
        })

    async def create_batch(self, request: web.Request) -> web.Response:
        user_id = int(request[USER_ID_KEY])
        body = await _read_json(request)
        text = str(body.get("text") or "")
        force = bool(body.get("force", False))
        notify_bot = (
            bool(body["notify_bot"])
            if isinstance(body.get("notify_bot"), bool)
            else self.settings.miniapp_send_bot_notifications
        )
        raw_source = str(body.get("gallery_source") or "").strip()
        gallery_source = None
        if raw_source:
            try:
                gallery_source = _normalize_source(raw_source)
                if gallery_source == "jmcomic":
                    gallery_source = None
            except ValueError as exc:
                return _json_error(str(exc), status=400)

        items, global_force = parse_batch_lines(text)
        effective_global_force = force or global_force
        if not items:
            return _json_error("请至少输入一条有效漫画 ID 或链接", status=400)
        if len(items) > MAX_BATCH_ITEMS:
            return _json_error(
                f"批量数量超出上限：单次最多 {MAX_BATCH_ITEMS} 条，当前共 {len(items)} 条",
                status=400,
                code="BATCH_LIMIT_EXCEEDED",
            )

        initial_items = [
            {
                "raw": raw_ref[:120],
                "source": gallery_source or "",
                "source_id": "",
                "title": "",
                "state": "pending",
                "task_id": None,
                "reason": "等待解析入队",
            }
            for raw_ref, _ in items
        ]
        batch_row = self.store.create_batch(
            user_id=user_id,
            chat_id=user_id,
            message_id=None,
            items=initial_items,
            completed=False,
            submit_state="SUBMITTING",
            submit_progress=f"0/{len(items)}",
        )
        batch_id = batch_row["id"]
        channel_id = str(self.settings.telegram_channel_id or "").strip()

        async def _submit_worker():
            bot_message_id: int | None = None
            total = len(items)
            if notify_bot and self.bot is not None:
                try:
                    sent = await self.bot.send_message(
                        chat_id=user_id,
                        text=f"⏳ <b>已通过管理面板发起批量下载</b>\n正在解析并提交 <b>{total}</b> 个任务 (0/{total})...",
                        parse_mode="HTML",
                    )
                    bot_message_id = sent.message_id
                    self.store.update_batch(batch_id, message_id=bot_message_id)
                except Exception as exc:  # noqa: BLE001
                    logger.debug("miniapp_batch_bot_notify_failed error=%s", exc)

            domains = self.service.domains if isinstance(getattr(self.service, "domains", None), tuple) else ()
            working_items = [dict(it) for it in initial_items]
            seen_keys: set[tuple[str, str]] = set()
            queued_keys: set[tuple[str, str]] = set()
            last_bot_edit = time.monotonic()

            for idx, (raw_ref, line_force) in enumerate(items):
                eff_force = effective_global_force or line_force
                try:
                    target_source, source_id, canonical_ref = resolve_submission_reference(
                        raw_ref,
                        gallery_source=gallery_source,
                        domains=domains,
                    )
                except ValueError as exc:
                    working_items[idx] = {
                        "raw": raw_ref[:120],
                        "source": gallery_source or "",
                        "source_id": "",
                        "title": "",
                        "state": "failed",
                        "task_id": None,
                        "reason": str(exc)[:200],
                    }
                else:
                    dedup_key = (target_source, source_id)
                    if dedup_key in seen_keys and (dedup_key in queued_keys or not eff_force):
                        working_items[idx] = {
                            "raw": raw_ref[:120],
                            "source": target_source,
                            "source_id": source_id,
                            "title": "",
                            "state": "skipped",
                            "task_id": None,
                            "reason": "批内重复，已跳过",
                        }
                    else:
                        seen_keys.add(dedup_key)
                        submission = {
                            "reference": canonical_ref,
                            "user_id": user_id,
                            "chat_id": user_id,
                            "message_id": None,
                            "force": eff_force,
                        }
                        try:
                            if target_source in GALLERY_SOURCES:
                                task = await self.service.download_gallery(**submission, source=target_source)
                            else:
                                task = await self.service.download(**submission)
                            snap = (
                                json.loads(task["snapshot"])
                                if isinstance(task["snapshot"], str)
                                else task["snapshot"]
                            )
                            queued_keys.add(dedup_key)
                            working_items[idx] = {
                                "raw": raw_ref[:120],
                                "source": snap.get("source", target_source),
                                "source_id": str(snap.get("source_id", source_id)),
                                "title": str(snap.get("title", ""))[:200],
                                "state": "queued",
                                "task_id": task["id"],
                                "reason": "",
                            }
                        except SubmissionSkippedError as exc:
                            working_items[idx] = {
                                "raw": raw_ref[:120],
                                "source": target_source,
                                "source_id": source_id,
                                "title": "",
                                "state": "skipped",
                                "task_id": None,
                                "reason": str(exc)[:200],
                            }
                        except (JobError, ValueError) as exc:
                            msg_str = str(exc)
                            is_skip = isinstance(exc, ValueError) and any(
                                marker in msg_str for marker in ("已完成并发布到频道", "已有正在处理的任务")
                            )
                            working_items[idx] = {
                                "raw": raw_ref[:120],
                                "source": target_source,
                                "source_id": source_id,
                                "title": "",
                                "state": "skipped" if is_skip else "failed",
                                "task_id": None,
                                "reason": msg_str[:200],
                            }
                        except Exception:
                            logger.exception("miniapp_batch_submit_error source=%s", target_source)
                            working_items[idx] = {
                                "raw": raw_ref[:120],
                                "source": target_source,
                                "source_id": source_id,
                                "title": "",
                                "state": "failed",
                                "task_id": None,
                                "reason": "系统暂时无法提交任务，请稍后重试",
                            }

                self.store.update_batch(
                    batch_id,
                    items=working_items,
                    submit_progress=f"{idx + 1}/{total}",
                )

                if (
                    bot_message_id is not None
                    and self.bot is not None
                    and (idx + 1) < total
                    and time.monotonic() - last_bot_edit >= 2.0
                ):
                    queued_so_far = sum(1 for e in working_items if e["state"] == "queued")
                    skipped_so_far = sum(1 for e in working_items if e["state"] == "skipped")
                    failed_so_far = sum(1 for e in working_items if e["state"] == "failed")
                    try:
                        await self.bot.edit_message_text(
                            chat_id=user_id,
                            message_id=bot_message_id,
                            text=(
                                f"⏳ 正在解析并批量提交任务 ({idx + 1}/{total})...\n"
                                f"• 已入队：{queued_so_far} | 跳过：{skipped_so_far} | 失败：{failed_so_far}"
                            ),
                            parse_mode="HTML",
                        )
                    except Exception as exc:  # noqa: BLE001
                        logger.debug("miniapp_batch_progress_bot_edit_failed error=%s", exc)
                    last_bot_edit = time.monotonic()

            queued_ids = [entry["task_id"] for entry in working_items if entry.get("task_id")]
            tasks_by_id = self.store.get_tasks_by_ids(queued_ids) if queued_ids else {}
            text_html, has_active = describe_batch(working_items, tasks_by_id, channel_id)
            self.store.update_batch(
                batch_id,
                items=working_items,
                submit_state="READY",
                submit_progress=f"{total}/{total}",
                completed=not has_active,
            )

            if bot_message_id is not None and self.bot is not None:
                try:
                    await self.bot.edit_message_text(
                        chat_id=user_id,
                        message_id=bot_message_id,
                        text=text_html,
                        reply_markup=_batch_cancel_markup(batch_id) if has_active else None,
                        parse_mode="HTML",
                    )
                except Exception as exc:  # noqa: BLE001
                    logger.debug("miniapp_batch_final_bot_edit_failed error=%s", exc)

        self.spawn_background(_submit_worker())
        fresh = self.store.get_batch(batch_id) or batch_row
        return _json_ok(_serialize_batch(fresh, self.store, channel_id), status=202)

    async def list_batches(self, request: web.Request) -> web.Response:
        status_filter = request.query.get("status", "all").strip().lower()
        active_only: bool | None = None
        if status_filter == "active":
            active_only = True
        elif status_filter == "history":
            active_only = False

        try:
            page = max(1, min(int(request.query.get("page", "1")), 1_000_000))
            page_size = max(1, min(int(request.query.get("page_size", "20")), 50))
        except ValueError:
            return _json_error("分页参数无效", status=400)

        rows, total = self.store.list_batches(
            active_only=active_only,
            limit=page_size,
            offset=(page - 1) * page_size,
        )
        channel_id = str(self.settings.telegram_channel_id or "").strip()
        serialized = [_serialize_batch(r, self.store, channel_id) for r in rows]
        total_pages = max(1, (total + page_size - 1) // page_size) if total else 1
        return _json_ok({
            "items": serialized,
            "total": total,
            "page": page,
            "page_size": page_size,
            "total_pages": total_pages,
        })

    async def get_batch(self, request: web.Request) -> web.Response:
        batch_id = request.match_info["batch_id"]
        batch = self.store.get_batch(batch_id)
        if not batch:
            return _json_error("批次不存在", status=404, code="NOT_FOUND")
        channel_id = str(self.settings.telegram_channel_id or "").strip()
        return _json_ok(_serialize_batch(batch, self.store, channel_id))

    async def cancel_batch(self, request: web.Request) -> web.Response:
        user_id = int(request[USER_ID_KEY])
        batch_id = request.match_info["batch_id"]
        try:
            cancelled = self.service.cancel_batch(batch_id, user_id)
        except ValueError as exc:
            return _json_error(str(exc), status=404, code="NOT_FOUND")
        return _json_ok({"batch_id": batch_id, "cancelled_count": cancelled})

    async def list_tasks(self, request: web.Request) -> web.Response:
        user_id = int(request[USER_ID_KEY])
        active_only = request.query.get("active_only", "").lower() in {"1", "true", "yes"}
        try:
            limit = max(1, min(int(request.query.get("limit", "50")), 100))
        except ValueError:
            return _json_error("limit 参数无效", status=400)
        rows = self.service.list_tasks(user_id, limit=limit, active_only=active_only)
        channel_id = str(self.settings.telegram_channel_id or "").strip()
        return _json_ok([_format_task_summary(row, channel_id) for row in rows])

    async def cancel_task(self, request: web.Request) -> web.Response:
        user_id = int(request[USER_ID_KEY])
        task_id = request.match_info["task_id"]
        try:
            self.service.cancel(task_id, user_id)
        except ValueError as exc:
            return _json_error(str(exc), status=400)
        channel_id = str(self.settings.telegram_channel_id or "").strip()
        updated = self.store.resolve_task(task_id)
        return _json_ok(_format_task_summary(updated, channel_id) if updated else {"id": task_id})

    async def retry_task(self, request: web.Request) -> web.Response:
        user_id = int(request[USER_ID_KEY])
        task_id = request.match_info["task_id"]
        try:
            new_task = self.service.retry(task_id, user_id)
        except ValueError as exc:
            return _json_error(str(exc), status=400)
        channel_id = str(self.settings.telegram_channel_id or "").strip()
        return _json_ok(_format_task_summary(new_task, channel_id))

    async def get_nodes(self, request: web.Request) -> web.Response:
        payload = await self.node_inspector.list_nodes_payload()
        return _json_ok(payload)

    async def create_node(self, request: web.Request) -> web.Response:
        body = await _read_json(request)
        name = str(body.get("name") or "").strip()
        raw_caps = body.get("capabilities")
        if raw_caps is not None and not isinstance(raw_caps, list):
            return _json_error("capabilities 必须是数组", status=400)
        priority_val = body.get("priority", 0)
        try:
            row, raw_token = self.store.create_worker_node(
                name,
                capabilities=raw_caps if raw_caps else ("jmcomic", "exhentai", "ehentai", "nhentai"),
                priority=priority_val,
            )
        except (ValueError, TypeError) as exc:
            return _json_error(str(exc), status=400)
        return _json_ok(
            {
                "node": self.node_inspector.format_worker_node(row),
                "token": raw_token,
            },
            status=201,
        )

    async def update_node(self, request: web.Request) -> web.Response:
        node_id = request.match_info["node_id"]
        if node_id == "local":
            await self.node_inspector.collect_local_snapshot()
        body = await _read_json(request)
        raw_caps = body.get("capabilities") if "capabilities" in body else None
        if raw_caps is not None and not isinstance(raw_caps, list):
            return _json_error("capabilities 必须是数组", status=400)
        try:
            drain_req = _strict_bool(body["drain_requested"], "drain_requested") if "drain_requested" in body else None
            enabled_val = _strict_bool(body["enabled"], "enabled") if "enabled" in body else None
            if "priority" in body and body["priority"] is None:
                raise TypeError("priority 必须是整数")
            row = self.store.update_node_config(
                node_id,
                name=body.get("name") if "name" in body else None,
                capabilities=raw_caps,
                drain_requested=drain_req,
                enabled=enabled_val,
                affinity_mode=body.get("affinity_mode") if "affinity_mode" in body else None,
                priority=body.get("priority"),
            )
        except (ValueError, TypeError) as exc:
            status = 404 if "不存在" in str(exc) else 400
            return _json_error(str(exc), status=status)

        if node_id == "local":
            node_payload = await self.node_inspector.collect_local_snapshot()
        else:
            node_payload = self.node_inspector.format_worker_node(
                row,
                self.store.get_node_active_tasks(),
            )
        return _json_ok({"node": node_payload})

    async def rotate_node_token(self, request: web.Request) -> web.Response:
        node_id = request.match_info["node_id"]
        try:
            row, raw_token = self.store.rotate_node_token(node_id)
        except ValueError as exc:
            status = 404 if "不存在" in str(exc) else 400
            return _json_error(str(exc), status=status)
        return _json_ok({
            "node": self.node_inspector.format_worker_node(row, self.store.get_node_active_tasks()),
            "token": raw_token,
        })

    async def delete_node(self, request: web.Request) -> web.Response:
        node_id = request.match_info["node_id"]
        try:
            self.store.delete_node(node_id)
        except ValueError as exc:
            status = 404 if "不存在" in str(exc) else 400
            return _json_error(str(exc), status=status)
        return _json_ok({"deleted": True, "node_id": node_id})

    async def run_node_probes(self, request: web.Request) -> web.Response:
        body = await _read_json(request)
        force = bool(body.get("force", True))
        payload = await self.node_inspector.run_probes(force=force)
        return _json_ok(payload)

    async def get_logs(self, request: web.Request) -> web.Response:
        user_id = int(request[USER_ID_KEY])
        level = request.query.get("level", "ALL").strip().upper()
        keyword = request.query.get("q", "").strip().lower()
        raw = self.diagnostics.recent_logs(user_id)
        lines = [] if raw == "暂无日志" else raw.splitlines()
        filtered: list[str] = []
        for line in lines:
            if level not in {"", "ALL"} and f" {level} " not in line:
                continue
            if keyword and keyword not in line.lower():
                continue
            filtered.append(line)
        return _json_ok({"lines": filtered[-100:], "total": len(filtered)})

    async def list_manga(self, request: web.Request) -> web.Response:
        query = request.query.get("q", "")
        source = request.query.get("source", "")
        status = request.query.get("status", "")
        sort = request.query.get("sort", "newest")
        try:
            page = max(1, min(int(request.query.get("page", "1")), 1_000_000))
            page_size = max(1, min(int(request.query.get("page_size", "20")), 100))
        except ValueError:
            return _json_error("分页参数无效", status=400)

        data = self.store.search_manga(
            query=query,
            source=source,
            status=status,
            sort=sort,
            page=page,
            page_size=page_size,
        )
        channel_id = str(self.settings.telegram_channel_id or "").strip()
        for item in data["items"]:
            c_msg_id = item.get("channel_message_id")
            item["channel_link"] = channel_post_link(channel_id, c_msg_id) if (c_msg_id and channel_id) else None
            item["source_url"] = _original_work_url(item["source"], item["source_id"])
        return _json_ok(data)

    async def get_manga_detail(self, request: web.Request) -> web.Response:
        try:
            source = _normalize_source(request.match_info["source"])
        except ValueError as exc:
            return _json_error(str(exc), status=400)
        source_id = request.match_info["source_id"].strip()
        detail = self.store.get_manga_with_details(source, source_id)
        if not detail:
            return _json_error("漫画不存在", status=404, code="NOT_FOUND")

        channel_id = str(self.settings.telegram_channel_id or "").strip()
        chapters = []
        for ch in detail.get("chapters", []):
            pages_raw = self.store._decode_json_field(ch.get("pages"), [])
            page_count = len(pages_raw) if isinstance(pages_raw, list) else 0
            tg_urls = _parse_telegraph_urls(ch)
            chapters.append({
                "id": ch["id"],
                "source_id": ch["source_id"],
                "ordinal": ch["ordinal"],
                "title": ch["title"],
                "page_count": page_count,
                "status": ch.get("status") or "PENDING",
                "telegraph_url": ch.get("telegraph_url"),
                "telegraph_urls": tg_urls,
            })

        tasks = [_format_task_summary(t, channel_id) for t in detail.get("tasks", [])]
        c_msg_id = next((t["channel_message_id"] for t in tasks if t.get("channel_message_id")), None)
        return _json_ok({
            "id": detail["id"],
            "source": detail["source"],
            "source_id": detail["source_id"],
            "display_id": manga_display_id(detail["source"], str(detail["source_id"])),
            "title": detail["title"],
            "authors": self.store._decode_json_field(detail.get("authors"), []),
            "tags": self.store._decode_json_field(detail.get("tags"), []),
            "cover_url": detail.get("cover_url"),
            "index_url": detail.get("index_url"),
            "telegraph_preview_url": detail.get("index_url") or next((c["telegraph_url"] for c in chapters if c.get("telegraph_url")), None),
            "source_url": _original_work_url(detail["source"], str(detail["source_id"]), detail.get("chapters", [])),
            "channel_message_id": c_msg_id,
            "channel_link": channel_post_link(channel_id, c_msg_id) if (c_msg_id and channel_id) else None,
            "created_at": detail["created_at"],
            "chapters": chapters,
            "tasks": tasks,
        })

    async def patch_manga(self, request: web.Request) -> web.Response:
        try:
            source = _normalize_source(request.match_info["source"])
        except ValueError as exc:
            return _json_error(str(exc), status=400)
        source_id = request.match_info["source_id"].strip()
        existing = self.store.get_manga(source, source_id)
        if not existing:
            return _json_error("漫画不存在", status=404, code="NOT_FOUND")

        body = await _read_json(request)
        updates: dict[str, Any] = {}
        if "title" in body:
            title = " ".join(str(body.get("title") or "").split())[:200]
            if not title:
                return _json_error("漫画标题不能为空", status=400)
            updates["title"] = title
        if "authors" in body:
            raw_authors = body.get("authors")
            if isinstance(raw_authors, str):
                authors = [a.strip()[:100] for a in re.split(r"[,，、\n]", raw_authors) if a.strip()]
            elif isinstance(raw_authors, list):
                authors = [str(a).strip()[:100] for a in raw_authors if str(a).strip()]
            else:
                return _json_error("authors 字段格式无效", status=400)
            updates["authors"] = json.dumps(authors[:30], ensure_ascii=False)
        if "tags" in body:
            raw_tags = body.get("tags")
            if isinstance(raw_tags, str):
                tag_list = [t.strip() for t in re.split(r"[,，、\n]", raw_tags) if t.strip()]
            elif isinstance(raw_tags, list):
                tag_list = raw_tags
            else:
                return _json_error("tags 字段格式无效", status=400)
            updates["tags"] = json.dumps(list(normalize_tags(tag_list)), ensure_ascii=False)

        if not updates:
            return _json_error("未提供需要修改的字段", status=400)

        self.store.update_manga(existing["id"], **updates)
        if self.s3_client and self.s3_client.is_configured():
            self.spawn_background(sync_library_to_r2(self.store, self.s3_client))
        return await self.get_manga_detail(request)

    async def republish_manga(self, request: web.Request) -> web.Response:
        user_id = int(request[USER_ID_KEY])
        try:
            source = _normalize_source(request.match_info["source"])
        except ValueError as exc:
            return _json_error(str(exc), status=400)
        source_id = request.match_info["source_id"].strip()
        existing = self.store.get_manga(source, source_id)
        if not existing:
            return _json_error("漫画不存在", status=404, code="NOT_FOUND")

        target_ref = manga_display_id(source, source_id)
        channel_id = str(self.settings.telegram_channel_id or "").strip()
        job = self.jobs.create("republish", user_id, f"正在准备重新生成 {target_ref} 的 Telegraph 页面...")
        job_id = job["id"]

        async def _progress(text: str):
            plain = re.sub(r"<[^>]+>", "", text)
            self.jobs.update(job_id, progress=plain[:300])

        async def _run():
            try:
                res = await self.service.republish_telegraph(
                    reference=target_ref,
                    user_id=user_id,
                    publisher=self.publisher,
                    channel_id=channel_id,
                    telegraph_client=self.telegraph,
                    chat_id=user_id,
                    publish_delay=self.settings.telegraph_publish_delay,
                    on_progress=_progress,
                )
                if res.get("new_channel_message_id") and channel_id:
                    res["new_channel_link"] = channel_post_link(channel_id, res["new_channel_message_id"])
                self.jobs.update(
                    job_id,
                    status="COMPLETED",
                    progress="Telegraph 页面已重新生成并发布",
                    result=res,
                )
            except Exception as exc:  # noqa: BLE001
                self.jobs.update(
                    job_id,
                    status="FAILED",
                    progress="重新生成失败",
                    error=_safe_error(exc),
                )

        self.spawn_background(_run())
        return _json_ok(job, status=202)

    async def redownload_manga(self, request: web.Request) -> web.Response:
        user_id = int(request[USER_ID_KEY])
        try:
            source = _normalize_source(request.match_info["source"])
        except ValueError as exc:
            return _json_error(str(exc), status=400)
        source_id = request.match_info["source_id"].strip()
        detail = self.store.get_manga_with_details(source, source_id)
        if not detail:
            return _json_error("漫画不存在", status=404, code="NOT_FOUND")

        if source in {"ehentai", "exhentai"}:
            reference = _original_work_url(source, source_id, detail.get("chapters", []))
            if not reference:
                return _json_error("缺少原始画廊链接（含 Token），无法直接重新抓取", status=400)
        elif source == "nhentai":
            reference = f"https://nhentai.net/g/{source_id}/"
        else:
            reference = source_id

        try:
            if source in GALLERY_SOURCES:
                task = await self.service.download_gallery(
                    reference=reference,
                    user_id=user_id,
                    chat_id=user_id,
                    message_id=None,
                    force=True,
                    source=source,
                )
            else:
                task = await self.service.download(
                    reference=reference,
                    user_id=user_id,
                    chat_id=user_id,
                    message_id=None,
                    force=True,
                )
        except (ValueError, JobError) as exc:
            return _json_error(_safe_error(exc), status=400)

        channel_id = str(self.settings.telegram_channel_id or "").strip()
        return _json_ok(_format_task_summary(task, channel_id))

    async def delete_manga(self, request: web.Request) -> web.Response:
        user_id = int(request[USER_ID_KEY])
        try:
            source = _normalize_source(request.match_info["source"])
        except ValueError as exc:
            return _json_error(str(exc), status=400)
        source_id = request.match_info["source_id"].strip()
        ref = manga_display_id(source, source_id)
        channel_id = str(self.settings.telegram_channel_id or "").strip()
        try:
            res = await self.service.delete(
                reference=ref,
                user_id=user_id,
                bot=self.bot,
                channel_id=channel_id,
                s3_client=self.s3_client,
                storage_root=self.storage_root,
                telegraph_client=self.telegraph,
            )
        except (ValueError, JobError) as exc:
            return _json_error(_safe_error(exc), status=400)
        return _json_ok(res)

    async def export_manga_excel(self, request: web.Request) -> web.Response:
        user_id = int(request[USER_ID_KEY])
        if self.bot is None:
            return _json_error("Bot 实例未就绪，无法发送导出文件", status=503)

        mangas = self.service.list_library(user_id)
        if not mangas:
            return _json_ok({"sent": False, "count": 0, "message": "当前在库暂无任何漫画"})

        channel_id = str(self.settings.telegram_channel_id or "").strip()
        excel_bytes = await asyncio.to_thread(build_library_excel, mangas, channel_id=channel_id)
        filename = f"manga_library_{datetime.now().strftime('%Y%m%d_%H%M%S')}.xlsx"
        caption = format_library_summary(mangas)
        try:
            await self.bot.send_document(
                chat_id=user_id,
                document=BufferedInputFile(excel_bytes, filename=filename),
                caption=caption,
                parse_mode="HTML",
            )
        except Exception as exc:  # noqa: BLE001
            return _json_error(f"通过 Bot 发送导出文件失败: {_safe_error(exc)}", status=502)

        return _json_ok({"sent": True, "count": len(mangas), "filename": filename})

    async def backup_r2(self, request: web.Request) -> web.Response:
        user_id = int(request[USER_ID_KEY])
        try:
            res = await self.service.backup_library_to_r2(user_id, s3_client=self.s3_client)
        except (ValueError, RuntimeError) as exc:
            return _json_error(_safe_error(exc), status=400)
        except Exception as exc:  # noqa: BLE001
            return _json_error(f"备份失败: {_safe_error(exc)}", status=500)
        return _json_ok(res)

    async def trigger_update(self, request: web.Request) -> web.Response:
        user_id = int(request[USER_ID_KEY])
        if self.updater is None:
            return _json_error("当前运行模式未启用自动更新服务", status=400)
        body = await _read_json(request)
        force = bool(body.get("force", False))
        job = self.jobs.create("update", user_id, "正在检查更新...")
        job_id = job["id"]

        async def _progress(text: str):
            self.jobs.update(job_id, progress=re.sub(r"<[^>]+>", "", text)[:300])

        async def _run():
            try:
                res = await self.updater.run_update(
                    chat_id=user_id,
                    message_id=None,
                    force=force,
                    on_progress=_progress,
                )
                if res.get("updated") and res.get("restarting"):
                    self.jobs.update(
                        job_id,
                        status="COMPLETED",
                        progress="代码更新完成，正在重启机器人...",
                        result=res,
                    )
                    if self.bot is not None:
                        try:
                            new_rev = escape(str(res.get("new_commit", ""))[:7])
                            await self.bot.send_message(
                                chat_id=user_id,
                                text=f"🔄 <b>已通过管理面板触发更新重启</b>\n• 目标版本：<code>{new_rev}</code>",
                                parse_mode="HTML",
                            )
                        except Exception as exc:  # noqa: BLE001
                            logger.debug("miniapp_update_notify_failed error=%s", exc)
                    await asyncio.sleep(0.8)
                    self.updater.trigger_restart()
                else:
                    if not res.get("updated"):
                        msg = "当前已是最新版本"
                    elif res.get("mode") == "host_trigger":
                        msg = "宿主机更新已完成"
                    else:
                        msg = "更新命令执行完成"
                    self.jobs.update(job_id, status="COMPLETED", progress=msg, result=res)
            except Exception as exc:  # noqa: BLE001
                self.jobs.update(job_id, status="FAILED", progress="更新失败", error=_safe_error(exc))

        self.spawn_background(_run())
        return _json_ok(job, status=202)

    async def delete_all(self, request: web.Request) -> web.Response:
        user_id = int(request[USER_ID_KEY])
        body = await _read_json(request)
        if str(body.get("confirm_phrase") or "").strip() != "DELETE ALL":
            return _json_error('请输入确认口令 "DELETE ALL" 以清空全部内容', status=400, code="CONFIRM_REQUIRED")

        channel_id = str(self.settings.telegram_channel_id or "").strip()
        job = self.jobs.create("delete_all", user_id, "正在清理全部漫画、缓存、R2 对象、Telegraph 页面与频道消息...")
        job_id = job["id"]

        async def _run():
            try:
                res = await self.service.delete_all(
                    user_id=user_id,
                    bot=self.bot,
                    channel_id=channel_id,
                    s3_client=self.s3_client,
                    storage_root=self.storage_root,
                    telegraph_client=self.telegraph,
                )
                self.jobs.update(job_id, status="COMPLETED", progress="全部内容已清理", result=res)
            except Exception as exc:  # noqa: BLE001
                self.jobs.update(job_id, status="FAILED", progress="清空失败", error=_safe_error(exc))

        self.spawn_background(_run())
        return _json_ok(job, status=202)

    async def get_job(self, request: web.Request) -> web.Response:
        job_id = request.match_info["job_id"]
        job = self.jobs.get(job_id)
        if not job:
            return _json_error("作业不存在或已过期", status=404, code="NOT_FOUND")
        return _json_ok(job)


def _validate_image_urls(raw_urls: Any) -> list[str]:
    if not isinstance(raw_urls, list) or not raw_urls:
        raise ValueError("image_urls 必须是非空 URL 列表")
    if len(raw_urls) > 5000:
        raise ValueError("单章节 image_urls 数量超出上限")
    cleaned: list[str] = []
    for raw in raw_urls:
        if not isinstance(raw, str):
            raise TypeError("image_urls 必须全为字符串")
        url = raw.strip()
        if not url or len(url) > 2048 or re.search(r"[\s\x00-\x1f\x7f]", url):
            raise ValueError(f"无效的图片 URL: {url[:80]}")
        try:
            parsed = urlsplit(url)
        except ValueError as exc:
            raise ValueError(f"无效的图片 URL: {url[:80]}") from exc
        if (
            parsed.scheme.lower() not in {"http", "https"}
            or not parsed.hostname
            or parsed.username is not None
            or parsed.password is not None
        ):
            raise ValueError(f"无效的图片 URL: {url[:80]}")
        cleaned.append(url)
    return cleaned


def _validate_pages(raw_pages: Any) -> list[dict[str, Any]]:
    if not isinstance(raw_pages, list):
        raise TypeError("pages 必须是数组")
    if len(raw_pages) > 5000:
        raise ValueError("单章节 pages 数量超出上限")
    cleaned: list[dict[str, Any]] = []
    for entry in raw_pages:
        if not isinstance(entry, dict):
            raise TypeError("pages 条目必须是对象")
        number = entry.get("number")
        if isinstance(number, bool) or not isinstance(number, int) or number <= 0:
            raise ValueError("pages.number 必须是正整数")
        url = entry.get("url")
        if not isinstance(url, str) or not url.strip() or len(url) > 2048:
            raise ValueError("pages.url 必须是非空字符串")
        item: dict[str, Any] = {"number": number, "url": url.strip()}
        if "expected_name" in entry and entry["expected_name"] is not None:
            if not isinstance(entry["expected_name"], str) or len(entry["expected_name"]) > 256:
                raise ValueError("pages.expected_name 格式无效")
            item["expected_name"] = entry["expected_name"]
        cleaned.append(item)
    return cleaned


INSTALL_SCRIPT_PATH = Path(__file__).resolve().parent / "install_agent.sh"


class WorkerApiHandlers:
    """Pull-based multi-node worker protocol handlers authenticated via Bearer token."""

    def __init__(self, *, settings, store: Store, s3_client=None):
        self.settings = settings
        self.store = store
        self.s3_client = s3_client

    async def install_script(self, request: web.Request) -> web.Response:
        exists = await asyncio.to_thread(INSTALL_SCRIPT_PATH.is_file)
        if not exists:
            return web.Response(text="#!/bin/sh\necho 'install script missing' >&2\nexit 1\n", status=404)
        content = await asyncio.to_thread(INSTALL_SCRIPT_PATH.read_text, encoding="utf-8")
        return web.Response(
            text=content,
            status=200,
            content_type="text/x-shellscript",
            charset="utf-8",
            headers={"Cache-Control": "no-cache"},
        )

    async def heartbeat(self, request: web.Request) -> web.Response:
        node = request[WORKER_NODE_KEY]
        body = await _read_json(request)
        status = str(body.get("status") or "ONLINE").strip().upper()
        caps = body.get("capabilities") if isinstance(body.get("capabilities"), list) else None
        meta = body.get("meta") if isinstance(body.get("meta"), dict) else None
        last_error = body.get("last_error") if "last_error" in body else None
        active_task_id = str(body.get("active_task_id") or "").strip() or None
        updated = self.store.record_node_heartbeat(
            node["id"],
            status=status,
            worker_capabilities=caps,
            meta=meta,
            last_error=last_error,
            active_task_id=active_task_id,
        )
        return _json_ok({
            "node_id": updated["id"],
            "status": updated["status"],
            "drain_requested": bool(updated.get("drain_requested", 0)),
            "enabled": bool(updated.get("enabled", 1)),
            "cancel_requested": bool(updated.get("cancel_requested", False)),
            "lease_seconds": int(getattr(self.settings, "node_lease_seconds", 120)),
            "heartbeat_interval": int(getattr(self.settings, "node_heartbeat_interval", 20)),
        })

    async def claim_task(self, request: web.Request) -> web.Response:
        node = request[WORKER_NODE_KEY]
        if not getattr(self.settings, "multi_node_enabled", False):
            return web.Response(status=204)
        body = await _read_json(request)
        caps = body.get("capabilities") if isinstance(body.get("capabilities"), list) else None
        if caps is not None or isinstance(body.get("meta"), dict):
            self.store.record_node_heartbeat(
                node["id"],
                status="ONLINE",
                worker_capabilities=caps,
                meta=body.get("meta") if isinstance(body.get("meta"), dict) else None,
            )
        task = self.store.claim_task(
            node["id"],
            worker_capabilities=caps,
            lease_seconds=float(getattr(self.settings, "node_lease_seconds", 120)),
            dispatch_policy=str(getattr(self.settings, "node_dispatch_policy", "affinity")),
        )
        if task is None:
            return web.Response(status=204)

        snap = self.store._decode_json_field(task.get("snapshot"), {})
        chapters = []
        for ch in task.get("chapters", []):
            chapters.append({
                "id": ch["id"],
                "source_id": ch["source_id"],
                "ordinal": ch["ordinal"],
                "title": ch["title"],
                "pages": self.store._decode_json_field(ch.get("pages"), None),
                "image_urls": self.store._decode_json_field(ch.get("image_urls"), None),
                "telegraph_url": ch.get("telegraph_url"),
            })

        s3_ready = bool(self.s3_client and self.s3_client.is_configured())
        storage_cfg = (
            {"mode": "presigned_s3"}
            if s3_ready
            else {"mode": "http", "upload_url": self.settings.telegraph_upload_url}
        )
        source = str(task.get("source") or snap.get("source") or "jmcomic")
        source_id = str(task.get("jm_id") or snap.get("source_id") or "")
        return _json_ok({
            "task": {
                "id": task["id"],
                "manga_id": task["manga_id"],
                "source": source,
                "source_id": source_id,
                "display_id": manga_display_id(source, source_id) if source_id else "",
                "snapshot": snap,
                "attempts": int(task.get("attempts") or 0),
                "lease_token": task["lease_token"],
                "lease_expires_at": task["lease_expires_at"],
            },
            "chapters": chapters,
            "policy": ImagePolicy.from_settings(self.settings).to_dict(),
            "storage": storage_cfg,
            "lease_seconds": int(getattr(self.settings, "node_lease_seconds", 120)),
            "heartbeat_interval": int(getattr(self.settings, "node_heartbeat_interval", 20)),
        })

    async def task_progress(self, request: web.Request) -> web.Response:
        node = request[WORKER_NODE_KEY]
        task_id = request.match_info["task_id"]
        body = await _read_json(request)
        lease_token = str(body.get("lease_token") or "").strip()
        try:
            res = self.store.renew_task_lease(
                task_id,
                node["id"],
                lease_token,
                lease_seconds=float(getattr(self.settings, "node_lease_seconds", 120)),
                status=body.get("status"),
                phase=body.get("phase"),
                progress=body.get("progress"),
            )
        except LeaseConflictError as exc:
            return _json_error(str(exc), status=409, code="LEASE_CONFLICT")
        return _json_ok(res)

    async def chapter_checkpoint(self, request: web.Request) -> web.Response:
        node = request[WORKER_NODE_KEY]
        task_id = request.match_info["task_id"]
        try:
            chapter_id = int(request.match_info["chapter_id"])
        except ValueError:
            return _json_error("chapter_id 必须是整数", status=400)
        body = await _read_json(request)
        lease_token = str(body.get("lease_token") or "").strip()

        pages = None
        if "pages" in body and body["pages"] is not None:
            try:
                pages = _validate_pages(body["pages"])
            except (TypeError, ValueError) as exc:
                return _json_error(str(exc), status=400)

        image_urls = None
        if "image_urls" in body and body["image_urls"] is not None:
            try:
                image_urls = _validate_image_urls(body["image_urls"])
            except (TypeError, ValueError) as exc:
                return _json_error(str(exc), status=400)

        try:
            res = self.store.save_chapter_checkpoint(
                task_id,
                node["id"],
                lease_token,
                chapter_id,
                pages=pages,
                image_urls=image_urls,
                lease_seconds=float(getattr(self.settings, "node_lease_seconds", 120)),
            )
        except LeaseConflictError as exc:
            return _json_error(str(exc), status=409, code="LEASE_CONFLICT")
        except ValueError as exc:
            return _json_error(str(exc), status=400)
        return _json_ok(res)

    async def complete_task(self, request: web.Request) -> web.Response:
        node = request[WORKER_NODE_KEY]
        task_id = request.match_info["task_id"]
        body = await _read_json(request)
        lease_token = str(body.get("lease_token") or "").strip()
        raw_chapters = body.get("chapters")
        validated_chapters: list[dict[str, Any]] | None = None
        if raw_chapters is not None:
            if not isinstance(raw_chapters, list):
                return _json_error("chapters 必须是数组", status=400)
            validated_chapters = []
            for entry in raw_chapters:
                if not isinstance(entry, dict) or "chapter_id" not in entry:
                    return _json_error("chapters 条目格式无效", status=400)
                raw_cid = entry["chapter_id"]
                if isinstance(raw_cid, bool):
                    return _json_error("chapter_id 必须是整数", status=400)
                try:
                    cid = int(raw_cid)
                except (TypeError, ValueError):
                    return _json_error("chapter_id 必须是整数", status=400)
                item: dict[str, Any] = {"chapter_id": cid}
                if entry.get("pages") is not None:
                    try:
                        item["pages"] = _validate_pages(entry["pages"])
                    except (TypeError, ValueError) as exc:
                        return _json_error(str(exc), status=400)
                if entry.get("image_urls") is not None:
                    try:
                        item["image_urls"] = _validate_image_urls(entry["image_urls"])
                    except (TypeError, ValueError) as exc:
                        return _json_error(str(exc), status=400)
                validated_chapters.append(item)

        try:
            task = self.store.complete_task_download(
                task_id,
                node["id"],
                lease_token,
                chapters_payload=validated_chapters,
            )
        except LeaseConflictError as exc:
            return _json_error(str(exc), status=409, code="LEASE_CONFLICT")
        except ValueError as exc:
            return _json_error(str(exc), status=400)

        return _json_ok({"task_id": task["id"], "status": task["status"]})

    async def fail_task(self, request: web.Request) -> web.Response:
        node = request[WORKER_NODE_KEY]
        task_id = request.match_info["task_id"]
        body = await _read_json(request)
        lease_token = str(body.get("lease_token") or "").strip()
        try:
            retryable = _strict_bool(body.get("retryable", False), "retryable")
            cancelled = _strict_bool(body.get("cancelled", False), "cancelled")
            raw_delay = body.get("delay")
            if isinstance(raw_delay, bool):
                raise TypeError("delay 必须是数字")
            delay = 0.0 if raw_delay is None else float(raw_delay)
            if not math.isfinite(delay):
                raise ValueError("delay 必须是有限数字")
            delay = max(0.0, min(delay, 3600.0))
        except (TypeError, ValueError) as exc:
            return _json_error(f"参数无效: {exc}", status=400)
        try:
            task = self.store.fail_task_lease(
                task_id,
                node["id"],
                lease_token,
                error_code=str(body.get("error_code") or "WORKER_ERROR"),
                error=str(body.get("error") or "工作节点下载失败"),
                retryable=retryable,
                delay=delay,
                cancelled=cancelled,
                retry_max_attempts=int(getattr(self.settings, "retry_max_attempts", 3)),
            )
        except LeaseConflictError as exc:
            return _json_error(str(exc), status=409, code="LEASE_CONFLICT")
        return _json_ok({"task_id": task["id"], "status": task["status"]})

    async def presign_upload(self, request: web.Request) -> web.Response:
        node = request[WORKER_NODE_KEY]
        if not self.s3_client or not self.s3_client.is_configured():
            return _json_error("Master 未配置 S3/R2 对象存储", status=400, code="S3_NOT_CONFIGURED")

        body = await _read_json(request)
        task_id = str(body.get("task_id") or "").strip()
        lease_token = str(body.get("lease_token") or "").strip()
        try:
            task = self.store.verify_task_lease(task_id, node["id"], lease_token)
        except LeaseConflictError as exc:
            return _json_error(str(exc), status=409, code="LEASE_CONFLICT")

        snap = self.store._decode_json_field(task.get("snapshot"), {})
        source = str(snap.get("source") or "jmcomic")
        source_id = str(snap.get("source_id") or "")
        if not source_id:
            return _json_error("任务缺少有效 source_id", status=400)
        storage_id = manga_storage_id(source, source_id)
        version = re.sub(r"[^A-Za-z0-9_-]", "", lease_token)[:8] or "v1"

        raw_items = body.get("items")
        if raw_items is None:
            raw_items = [body]
        if not isinstance(raw_items, list) or not raw_items or len(raw_items) > 100:
            return _json_error("items 必须是 1-100 条上传请求", status=400)

        key_specs: list[tuple[str, str]] = []
        for entry in raw_items:
            if not isinstance(entry, dict):
                return _json_error("presign 条目格式无效", status=400)
            try:
                raw_ordinal = entry["chapter_ordinal"]
                if isinstance(raw_ordinal, bool):
                    raise TypeError("invalid chapter_ordinal")
                ordinal = int(raw_ordinal)
                if ordinal < 0 or ordinal > 100_000:
                    raise ValueError("chapter_ordinal 超出有效范围")
                page_token = entry["page_token"]
                if isinstance(page_token, bool):
                    raise TypeError("invalid page_token")
                ext = str(entry.get("ext") or ".webp").strip().lower()
                if ext not in {".jpg", ".jpeg", ".png", ".webp", ".gif"}:
                    raise ValueError(f"不支持的图片扩展名: {ext}")
                key = self.s3_client.build_key(
                    storage_id,
                    ordinal,
                    page_token,
                    ext,
                    version=version,
                )
            except (KeyError, TypeError, ValueError) as exc:
                return _json_error(f"预签名参数无效: {exc}", status=400)
            key_specs.append((key, ext))

        def _sign_all():
            return [self.s3_client.generate_presigned_put_sync(key, ext) for key, ext in key_specs]

        results = await asyncio.to_thread(_sign_all)

        if "items" in body:
            return _json_ok({"items": results})
        return _json_ok(results[0])
