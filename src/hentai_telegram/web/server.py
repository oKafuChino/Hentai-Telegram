"""Embedded aiohttp web application and lifecycle wrapper for the Mini App."""

from __future__ import annotations

import asyncio
import logging
from pathlib import Path

from aiohttp import web

from hentai_telegram.web.auth import (
    create_auth_middleware,
    create_security_headers_middleware,
    create_worker_auth_middleware,
)
from hentai_telegram.web.node_info import NodeInspector
from hentai_telegram.web.routes import MiniAppHandlers, WorkerApiHandlers

logger = logging.getLogger(__name__)
DEFAULT_STATIC_DIR = Path(__file__).resolve().parent / "static"
HANDLERS_KEY = web.AppKey("handlers", MiniAppHandlers)
WORKER_HANDLERS_KEY = web.AppKey("worker_handlers", WorkerApiHandlers)
INSPECTOR_KEY = web.AppKey("inspector", NodeInspector)


def create_miniapp_app(
    *,
    settings,
    store,
    service,
    diagnostics,
    worker,
    publisher=None,
    bot=None,
    s3_client=None,
    storage_root: Path | None = None,
    telegraph=None,
    updater=None,
    static_dir: Path | None = None,
    started_monotonic: float | None = None,
    expose_miniapp: bool = True,
) -> tuple[web.Application, MiniAppHandlers]:
    inspector = NodeInspector(
        settings=settings,
        store=store,
        worker=worker,
        publisher=publisher,
        s3_client=s3_client,
        telegraph=telegraph,
        started_monotonic=started_monotonic,
    )
    handlers = MiniAppHandlers(
        settings=settings,
        store=store,
        service=service,
        diagnostics=diagnostics,
        publisher=publisher,
        node_inspector=inspector,
        bot=bot,
        s3_client=s3_client,
        storage_root=storage_root,
        telegraph=telegraph,
        updater=updater,
    )
    worker_handlers = WorkerApiHandlers(
        settings=settings,
        store=store,
        s3_client=s3_client,
    )
    worker_api_enabled = bool(
        getattr(settings, "worker_api_enabled", getattr(settings, "multi_node_enabled", False))
    )

    middlewares = [create_security_headers_middleware()]
    if expose_miniapp:
        middlewares.append(
            create_auth_middleware(
                settings.telegram_bot_token,
                settings.allowed_user_ids,
                max_age=settings.miniapp_init_data_ttl,
            )
        )
    middlewares.append(create_worker_auth_middleware(store, enabled=worker_api_enabled))

    app = web.Application(
        middlewares=middlewares,
        client_max_size=2 * 1024 * 1024,
    )
    app[HANDLERS_KEY] = handlers
    app[WORKER_HANDLERS_KEY] = worker_handlers
    app[INSPECTOR_KEY] = inspector

    app.router.add_get("/worker/install.sh", worker_handlers.install_script)
    app.router.add_post("/api/worker/v1/heartbeat", worker_handlers.heartbeat)
    app.router.add_post("/api/worker/v1/tasks/claim", worker_handlers.claim_task)
    app.router.add_post("/api/worker/v1/tasks/{task_id}/progress", worker_handlers.task_progress)
    app.router.add_post(
        "/api/worker/v1/tasks/{task_id}/chapters/{chapter_id}/checkpoint",
        worker_handlers.chapter_checkpoint,
    )
    app.router.add_post("/api/worker/v1/tasks/{task_id}/complete", worker_handlers.complete_task)
    app.router.add_post("/api/worker/v1/tasks/{task_id}/fail", worker_handlers.fail_task)
    app.router.add_post("/api/worker/v1/storage/presign", worker_handlers.presign_upload)

    if expose_miniapp:
        app.router.add_get("/api/v1/me", handlers.get_me)
        app.router.add_get("/api/v1/overview", handlers.get_overview)
        app.router.add_post("/api/v1/batches/preview", handlers.preview_batch)
        app.router.add_post("/api/v1/batches", handlers.create_batch)
        app.router.add_get("/api/v1/batches", handlers.list_batches)
        app.router.add_get("/api/v1/batches/{batch_id}", handlers.get_batch)
        app.router.add_post("/api/v1/batches/{batch_id}/cancel", handlers.cancel_batch)
        app.router.add_get("/api/v1/tasks", handlers.list_tasks)
        app.router.add_post("/api/v1/tasks/{task_id}/cancel", handlers.cancel_task)
        app.router.add_post("/api/v1/tasks/{task_id}/retry", handlers.retry_task)
        app.router.add_get("/api/v1/nodes", handlers.get_nodes)
        app.router.add_post("/api/v1/nodes", handlers.create_node)
        app.router.add_patch("/api/v1/nodes/{node_id}", handlers.update_node)
        app.router.add_post("/api/v1/nodes/{node_id}/rotate-token", handlers.rotate_node_token)
        app.router.add_delete("/api/v1/nodes/{node_id}", handlers.delete_node)
        app.router.add_post("/api/v1/nodes/probes", handlers.run_node_probes)
        app.router.add_get("/api/v1/logs", handlers.get_logs)
        app.router.add_get("/api/v1/manga", handlers.list_manga)
        app.router.add_post("/api/v1/manga/export", handlers.export_manga_excel)
        app.router.add_get("/api/v1/manga/{source}/{source_id}", handlers.get_manga_detail)
        app.router.add_patch("/api/v1/manga/{source}/{source_id}", handlers.patch_manga)
        app.router.add_post("/api/v1/manga/{source}/{source_id}/republish", handlers.republish_manga)
        app.router.add_post("/api/v1/manga/{source}/{source_id}/redownload", handlers.redownload_manga)
        app.router.add_delete("/api/v1/manga/{source}/{source_id}", handlers.delete_manga)
        app.router.add_post("/api/v1/system/backup", handlers.backup_r2)
        app.router.add_post("/api/v1/system/update", handlers.trigger_update)
        app.router.add_post("/api/v1/system/delete-all", handlers.delete_all)
        app.router.add_get("/api/v1/jobs/{job_id}", handlers.get_job)

        resolved_static = (static_dir or DEFAULT_STATIC_DIR).resolve()

        async def serve_spa(request: web.Request) -> web.StreamResponse:
            if request.path.startswith("/api/"):
                return web.json_response({"ok": False, "code": "NOT_FOUND", "error": "接口不存在"}, status=404)

            rel_path = request.match_info.get("tail", "").lstrip("/")
            if rel_path:
                if "\x00" in rel_path:
                    raise web.HTTPNotFound()
                try:
                    candidate = (resolved_static / rel_path).resolve()
                except (ValueError, OSError) as exc:
                    raise web.HTTPNotFound() from exc
                if candidate.is_relative_to(resolved_static) and candidate.is_file():
                    rel_parts = candidate.relative_to(resolved_static).parts
                    headers = {}
                    if rel_parts[:1] == ("assets",):
                        headers["Cache-Control"] = "public, max-age=31536000, immutable"
                    else:
                        headers["Cache-Control"] = "no-cache"
                    return web.FileResponse(candidate, headers=headers)
                if "." in Path(rel_path).name or rel_path.startswith("assets/"):
                    raise web.HTTPNotFound()

            index_file = resolved_static / "index.html"
            if index_file.is_file():
                return web.FileResponse(index_file, headers={"Cache-Control": "no-cache"})
            return web.Response(
                text="Mini App 前端静态资源尚未构建（webapp/dist）。",
                status=503,
                content_type="text/plain; charset=utf-8",
            )

        app.router.add_get("/{tail:.*}", serve_spa)

    async def on_shutdown(_app: web.Application):
        await handlers.shutdown()

    app.on_shutdown.append(on_shutdown)
    return app, handlers


class MiniAppServer:
    """Runs the embedded aiohttp.web server as an asyncio task."""

    def __init__(self, app: web.Application, *, host: str, port: int):
        self.app = app
        self.host = host
        self.port = port

    async def run(self):
        runner = web.AppRunner(self.app, access_log=None)
        await runner.setup()
        site = web.TCPSite(runner, host=self.host, port=self.port)
        await site.start()
        logger.info("miniapp_server_started host=%s port=%s", self.host, self.port)
        inspector = self.app.get(INSPECTOR_KEY)
        try:
            while True:
                if inspector is not None:
                    try:
                        await inspector.collect_local_snapshot()
                        inspector.store.reclaim_expired_leases()
                    except Exception as exc:  # noqa: BLE001
                        logger.debug("miniapp_node_heartbeat_failed error=%s", exc)
                await asyncio.sleep(15)
        finally:
            await runner.cleanup()
