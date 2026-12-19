"""Node telemetry collection, master node registration, and dependency probes."""

from __future__ import annotations

import asyncio
import os
import platform
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

import aiohttp

from hentai_telegram.services.updater import find_repo_root

NODE_STALE_SECONDS = 90.0
PROBE_CACHE_TTL_SECONDS = 30.0


def _read_process_memory_mb() -> dict[str, float | None]:
    rss_mb: float | None = None
    limit_mb: float | None = None

    proc_status = Path("/proc/self/status")
    if proc_status.is_file():
        try:
            for line in proc_status.read_text(encoding="utf-8", errors="ignore").splitlines():
                if line.startswith("VmRSS:"):
                    parts = line.split()
                    if len(parts) >= 2 and parts[1].isdigit():
                        rss_mb = round(int(parts[1]) / 1024.0, 1)
                    break
        except OSError:
            pass

    for cgroup_file in (
        Path("/sys/fs/cgroup/memory.max"),
        Path("/sys/fs/cgroup/memory/memory.limit_in_bytes"),
    ):
        if cgroup_file.is_file():
            try:
                raw = cgroup_file.read_text(encoding="utf-8", errors="ignore").strip()
                if raw.isdigit():
                    val = int(raw)
                    # Ignore kernel sentinel "unlimited" values near 2^63
                    if 0 < val < 1 << 50:
                        limit_mb = round(val / (1024.0 * 1024.0), 1)
                        break
            except OSError:
                pass

    return {"rss_mb": rss_mb, "limit_mb": limit_mb}


def _read_git_revision() -> str:
    root = find_repo_root()
    if root is None or not (root / ".git").exists() or not shutil.which("git"):
        return ""
    try:
        out = subprocess.check_output(
            ["git", "rev-parse", "--short", "HEAD"],
            cwd=str(root),
            stderr=subprocess.DEVNULL,
            timeout=3,
        )
        return out.decode("utf-8", errors="ignore").strip()
    except (OSError, subprocess.SubprocessError):
        return ""


def _safe_error(exc: BaseException) -> str:
    return re.sub(r"\b\d{5,}:[A-Za-z0-9_-]{20,}\b", "[REDACTED]", str(exc))[:300]


class NodeInspector:
    """Inspects local master node runtime health and caches external dependency probes."""

    def __init__(
        self,
        *,
        settings,
        store,
        worker,
        publisher=None,
        s3_client=None,
        telegraph=None,
        started_monotonic: float | None = None,
    ):
        self.settings = settings
        self.store = store
        self.worker = worker
        self.publisher = publisher
        self.s3_client = s3_client
        self.telegraph = telegraph
        self.started_monotonic = time.monotonic() if started_monotonic is None else started_monotonic
        self._git_revision: str | None = None
        self._probe_cache: dict[str, Any] | None = None
        self._probe_cache_at: float = 0.0
        self._probe_lock = asyncio.Lock()

    async def get_git_revision(self) -> str:
        if self._git_revision is None:
            self._git_revision = await asyncio.to_thread(_read_git_revision)
        return self._git_revision

    def _source_capabilities(self) -> list[str]:
        return ["jmcomic", "ehentai", "exhentai", "nhentai"]

    async def collect_local_snapshot(self) -> dict[str, Any]:
        now = time.time()
        hb_age = max(0.0, time.monotonic() - float(self.worker.heartbeat))
        if hb_age < 30:
            node_status = "ONLINE"
        elif hb_age < NODE_STALE_SECONDS:
            node_status = "DEGRADED"
        else:
            node_status = "OFFLINE"

        try:
            usage = await asyncio.to_thread(shutil.disk_usage, self.worker.root)
            disk = {
                "free_bytes": int(usage.free),
                "total_bytes": int(usage.total),
                "used_bytes": int(usage.used),
                "free_gb": round(usage.free / (1024**3), 2),
                "total_gb": round(usage.total / (1024**3), 2),
                "used_percent": round((usage.used / usage.total) * 100, 1) if usage.total else 0.0,
            }
        except OSError:
            disk = {"free_bytes": None, "total_bytes": None, "used_bytes": None, "free_gb": None, "total_gb": None, "used_percent": None}

        memory = await asyncio.to_thread(_read_process_memory_mb)
        revision = await self.get_git_revision()

        current_task_info = None
        active_tasks = 0
        current_task_id = getattr(self.worker, "current_task", None)
        if current_task_id:
            active_tasks = 1
            task_row = self.store.get(current_task_id)
            if task_row:
                snap = self.store._decode_json_field(task_row.get("snapshot"), {})
                current_task_info = {
                    "id": task_row["id"],
                    "status": task_row["status"],
                    "progress": task_row.get("progress") or "",
                    "title": str(snap.get("title") or "")[:120],
                    "source": snap.get("source") or "",
                    "source_id": str(snap.get("source_id") or ""),
                }

        uptime_seconds = max(0, int(time.monotonic() - self.started_monotonic))
        meta = {
            "uptime_seconds": uptime_seconds,
            "heartbeat_age_seconds": round(hb_age, 1),
            "disk": disk,
            "memory": memory,
            "python_version": sys.version.split()[0],
            "platform": platform.system(),
            "git_revision": revision,
            "current_task": current_task_info,
            "pid": os.getpid(),
            "image_format": self.settings.image_format,
            "image_optimize_enabled": self.settings.image_optimize_enabled,
        }

        last_hb_epoch = max(0.0, now - hb_age)
        self.store.upsert_node(
            "local",
            name="主节点 (Local)",
            role="master",
            status=node_status,
            capabilities=self._source_capabilities(),
            concurrency_limit=1,
            active_tasks=active_tasks,
            last_heartbeat_at=last_hb_epoch,
            meta=meta,
        )
        return {
            "id": "local",
            "name": "主节点 (Local)",
            "role": "master",
            "status": node_status,
            "capabilities": self._source_capabilities(),
            "concurrency_limit": 1,
            "download_concurrency": self.settings.download_concurrency,
            "active_tasks": active_tasks,
            "last_heartbeat_at": last_hb_epoch,
            "heartbeat_age_seconds": round(hb_age, 1),
            "meta": meta,
        }

    async def list_nodes_payload(self) -> dict[str, Any]:
        local_node = await self.collect_local_snapshot()
        now = time.time()
        rows = self.store.list_nodes()
        nodes: list[dict[str, Any]] = []
        for row in rows:
            if row["id"] == "local":
                nodes.append(local_node)
                continue
            caps = self.store._decode_json_field(row.get("capabilities"), [])
            meta = self.store._decode_json_field(row.get("meta"), {})
            hb_at = float(row.get("last_heartbeat_at") or 0.0)
            hb_age = max(0.0, now - hb_at) if hb_at > 0 else None
            status = row.get("status") or "OFFLINE"
            if status in {"ONLINE", "DEGRADED"} and hb_age is not None and hb_age > NODE_STALE_SECONDS:
                status = "OFFLINE"
            nodes.append({
                "id": row["id"],
                "name": row["name"],
                "role": row["role"],
                "status": status,
                "capabilities": caps if isinstance(caps, list) else [],
                "concurrency_limit": int(row.get("concurrency_limit") or 1),
                "active_tasks": int(row.get("active_tasks") or 0),
                "last_heartbeat_at": hb_at,
                "heartbeat_age_seconds": round(hb_age, 1) if hb_age is not None else None,
                "meta": meta if isinstance(meta, dict) else {},
            })

        stats = self.store.overview_stats()
        online_nodes = sum(1 for n in nodes if n["status"] == "ONLINE")
        total_concurrency = sum(int(n["concurrency_limit"]) for n in nodes if n["status"] in {"ONLINE", "DEGRADED"})
        return {
            "summary": {
                "total_nodes": len(nodes),
                "online_nodes": online_nodes,
                "total_concurrency": total_concurrency,
                "running_tasks": stats["running_tasks"],
                "queued_tasks": stats["queued_tasks"],
                "multi_node_enabled": False,
            },
            "nodes": nodes,
            "sources_config": {
                "jmcomic": {
                    "label": "JMComic",
                    "configured": True,
                    "custom_domains": len(self.settings.provider_domains),
                },
                "exhentai": {
                    "label": "ExHentai",
                    "configured": bool(self.settings.exhentai_cookie),
                },
                "ehentai": {
                    "label": "E-Hentai",
                    "configured": True,
                },
                "nhentai": {
                    "label": "nHentai",
                    "configured": True,
                    "api_key_configured": bool(self.settings.nhentai_api_key),
                },
            },
        }

    async def _probe_channel(self) -> dict[str, Any]:
        if not self.publisher or not str(self.settings.telegram_channel_id or "").strip():
            return {"configured": False, "ok": False, "error": "未配置 TELEGRAM_CHANNEL_ID"}
        t0 = time.monotonic()
        try:
            info = await self.publisher.verify_channel()
            latency_ms = int((time.monotonic() - t0) * 1000)
            return {
                "configured": True,
                "ok": True,
                "latency_ms": latency_ms,
                "title": info.get("title") or "",
                "id": info.get("id"),
                "username": info.get("username") or "",
                "can_delete_messages": bool(info.get("can_delete_messages", True)),
            }
        except Exception as exc:  # noqa: BLE001
            return {
                "configured": True,
                "ok": False,
                "latency_ms": int((time.monotonic() - t0) * 1000),
                "error": _safe_error(exc),
            }

    async def _probe_storage(self) -> dict[str, Any]:
        if not self.s3_client or not self.s3_client.is_configured():
            return {
                "configured": False,
                "ok": True,
                "mode": "catbox",
                "upload_url": self.settings.telegraph_upload_url,
            }
        t0 = time.monotonic()
        try:
            info = await asyncio.to_thread(self.s3_client.verify_bucket)
            return {
                "configured": True,
                "ok": True,
                "mode": "s3",
                "latency_ms": int((time.monotonic() - t0) * 1000),
                "bucket": info.get("bucket", ""),
                "region": info.get("region", ""),
                "public_url": info.get("public_url", ""),
            }
        except Exception as exc:  # noqa: BLE001
            return {
                "configured": True,
                "ok": False,
                "mode": "s3",
                "latency_ms": int((time.monotonic() - t0) * 1000),
                "error": _safe_error(exc),
            }

    async def _probe_telegraph(self) -> dict[str, Any]:
        api_url = (self.telegraph.api_url if self.telegraph else self.settings.telegraph_api_url).rstrip("/")
        token_ready = bool(
            (self.telegraph and self.telegraph.access_token)
            or (self.telegraph and self.telegraph.token_file and self.telegraph.token_file.is_file())
            or self.settings.telegraph_access_token
        )
        t0 = time.monotonic()
        try:
            timeout = aiohttp.ClientTimeout(total=8)
            async with (
                aiohttp.ClientSession(trust_env=True, timeout=timeout) as session,
                session.get(f"{api_url}/getPage/test") as resp,
            ):
                ok = resp.status < 500
                return {
                    "ok": ok,
                    "api_url": api_url,
                    "token_ready": token_ready,
                    "http_status": resp.status,
                    "latency_ms": int((time.monotonic() - t0) * 1000),
                }
        except Exception as exc:  # noqa: BLE001
            return {
                "ok": False,
                "api_url": api_url,
                "token_ready": token_ready,
                "latency_ms": int((time.monotonic() - t0) * 1000),
                "error": _safe_error(exc),
            }

    async def run_probes(self, *, force: bool = False) -> dict[str, Any]:
        now = time.monotonic()
        if not force and self._probe_cache is not None and (now - self._probe_cache_at) < PROBE_CACHE_TTL_SECONDS:
            return {**self._probe_cache, "cached": True}

        async with self._probe_lock:
            now = time.monotonic()
            if not force and self._probe_cache is not None and (now - self._probe_cache_at) < PROBE_CACHE_TTL_SECONDS:
                return {**self._probe_cache, "cached": True}

            channel_res, storage_res, telegraph_res = await asyncio.gather(
                self._probe_channel(),
                self._probe_storage(),
                self._probe_telegraph(),
            )
            result = {
                "checked_at": time.time(),
                "cached": False,
                "channel": channel_res,
                "storage": storage_res,
                "telegraph": telegraph_res,
            }
            self._probe_cache = result
            self._probe_cache_at = time.monotonic()
            return result
