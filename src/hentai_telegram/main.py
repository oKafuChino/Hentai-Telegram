import argparse
import asyncio
import json
import logging
import os
import sys
import time
from pathlib import Path

from hentai_telegram.config import Settings, WorkerNodeSettings
from hentai_telegram.db.store import Store
from hentai_telegram.domain.errors import JobError
from hentai_telegram.integrations.telegraph import TelegraphClient
from hentai_telegram.providers.builtin import JmProvider
from hentai_telegram.providers.command import CommandProvider
from hentai_telegram.providers.ehentai import EHentaiProvider
from hentai_telegram.providers.exhentai import ExHentaiProvider
from hentai_telegram.providers.nhentai import NHentaiProvider
from hentai_telegram.runtime import JsonFormatter, backup_database, database_path, instance_lock
from hentai_telegram.services.channel_push import ChannelPublisher
from hentai_telegram.services.diagnostics import Diagnostics, RecentLogs
from hentai_telegram.services.tasks import TaskService, restore_library_if_empty, sync_library_to_r2
from hentai_telegram.services.updater import SelfUpdater
from hentai_telegram.services.users import UserService
from hentai_telegram.workers.queue import MasterPublisher, Worker

logger = logging.getLogger(__name__)


async def run(settings: Settings, db_path, recent_logs) -> bool:
    from aiogram import Bot

    from hentai_telegram.bot.app import create_dispatcher, progress_updater

    provider_type = CommandProvider if os.getenv("PROVIDER_COMMAND") else JmProvider
    provider = provider_type(settings.provider_command, settings.operation_timeout)
    exhentai_provider = ExHentaiProvider(
        settings.exhentai_cookie, settings.operation_timeout, settings.max_chapter_pages,
    )
    ehentai_provider = EHentaiProvider(settings.operation_timeout, settings.max_chapter_pages)
    nhentai_provider = NHentaiProvider(
        settings.operation_timeout, settings.max_chapter_pages, api_key=settings.nhentai_api_key,
    )

    store = Store(db_path)

    s3_client = None
    if settings.s3_endpoint_url and settings.s3_bucket_name:
        from hentai_telegram.storage.s3 import S3StorageClient
        s3_client = S3StorageClient(
            endpoint_url=settings.s3_endpoint_url,
            bucket_name=settings.s3_bucket_name,
            access_key_id=settings.s3_access_key_id,
            secret_access_key=settings.s3_secret_access_key,
            public_url=settings.s3_public_url,
            region_name=settings.s3_region_name,
            key_prefix=settings.s3_key_prefix,
        )
        await restore_library_if_empty(store, s3_client)

    telegraph = TelegraphClient(
        api_url=settings.telegraph_api_url,
        upload_url=settings.telegraph_upload_url,
        access_token=settings.telegraph_access_token,
        author_name=settings.telegraph_author_name,
        author_url=settings.telegraph_author_url,
        token_file=db_path.parent / "telegraph_token.txt",
        catbox_userhash=settings.catbox_userhash,
        s3_client=s3_client,
        max_images_per_page=settings.telegraph_max_images_per_page,
    )

    bot = Bot(settings.telegram_bot_token)
    publisher = ChannelPublisher(
        bot,
        settings.telegram_channel_id,
        cache_chat_id=settings.telegram_cache_chat_id,
        prewarm_delay=settings.instant_view_prewarm_delay,
    )
    worker = Worker(
        store, provider, telegraph, publisher, settings,
        exhentai_provider=exhentai_provider, ehentai_provider=ehentai_provider,
        nhentai_provider=nhentai_provider, s3_client=s3_client,
    )
    users = UserService(settings.allowed_user_ids)
    task_service = TaskService(
        store,
        provider,
        settings.provider_domains,
        settings.allowed_user_ids,
        telegraph=telegraph,
        s3_client=s3_client,
        exhentai_provider=exhentai_provider,
        ehentai_provider=ehentai_provider,
        nhentai_provider=nhentai_provider,
    )
    diagnostics = Diagnostics(users, worker, recent_logs, publisher)
    restart_event = asyncio.Event()
    updater = SelfUpdater(
        store,
        update_command=settings.update_command,
        request_restart=restart_event.set,
        s3_client=s3_client,
    )

    dispatcher = create_dispatcher(
        service=task_service,
        diagnostics=diagnostics,
        publisher=publisher,
        allowed_user_ids=settings.allowed_user_ids,
        channel_id=settings.telegram_channel_id,
        s3_client=s3_client,
        storage_root=Path(settings.storage_root),
        telegraph=telegraph,
        publish_delay=settings.telegraph_publish_delay,
        updater=updater,
        miniapp_url=settings.miniapp_public_url if settings.miniapp_enabled else "",
    )

    pending_update_raw = store.get_setting("pending_update_notify")
    if pending_update_raw:
        store.set_setting("pending_update_notify", "")
        try:
            pending_info = json.loads(pending_update_raw)
            notify_chat = pending_info.get("chat_id")
            new_rev = str(pending_info.get("new_commit") or "")
            if notify_chat:
                await bot.send_message(
                    chat_id=notify_chat,
                    text=f"✅ <b>机器人更新并重启完成</b>\n• 当前版本：<code>{new_rev}</code>",
                    parse_mode="HTML",
                )
        except Exception as exc:  # noqa: BLE001
            logger.warning("send_update_notify_failed error=%s", exc)

    heartbeat = db_path.parent / "heartbeat"

    async def health():
        while True:
            if time.monotonic() - worker.heartbeat < 30:
                heartbeat.write_text(str(time.time()))
            await asyncio.sleep(5)

    jobs = [
        asyncio.create_task(worker.run()),
        asyncio.create_task(progress_updater(bot, store, settings.telegram_channel_id)),
        asyncio.create_task(health()),
        asyncio.create_task(dispatcher.start_polling(bot)),
        asyncio.create_task(restart_event.wait()),
    ]
    if settings.multi_node_enabled:
        master_publisher = MasterPublisher(
            store,
            telegraph,
            publisher,
            settings,
            s3_client=s3_client,
        )
        jobs.append(asyncio.create_task(master_publisher.run()))

        async def lease_reaper():
            while True:
                try:
                    store.reclaim_expired_leases()
                except Exception as exc:  # noqa: BLE001
                    logger.debug("lease_reaper_error error=%s", exc)
                await asyncio.sleep(15)

        jobs.append(asyncio.create_task(lease_reaper()))

    if settings.miniapp_enabled or settings.worker_api_enabled:
        from hentai_telegram.web.server import MiniAppServer, create_miniapp_app

        miniapp_app, _ = create_miniapp_app(
            settings=settings,
            store=store,
            service=task_service,
            diagnostics=diagnostics,
            worker=worker,
            publisher=publisher,
            bot=bot,
            s3_client=s3_client,
            storage_root=Path(settings.storage_root),
            telegraph=telegraph,
            updater=updater,
            started_monotonic=diagnostics.started,
            expose_miniapp=settings.miniapp_enabled,
        )
        miniapp_server = MiniAppServer(
            miniapp_app,
            host=settings.miniapp_host,
            port=settings.miniapp_port,
        )
        jobs.append(asyncio.create_task(miniapp_server.run()))

    try:
        logger.info("hentai_telegram_started channel=%s", settings.telegram_channel_id)
        done, _ = await asyncio.wait(jobs, return_when=asyncio.FIRST_COMPLETED)
        for job in done:
            job.result()
        return restart_event.is_set()
    finally:
        for job in jobs:
            job.cancel()
        await asyncio.gather(*jobs, return_exceptions=True)
        await bot.session.close()
        store.close()
        heartbeat.unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description="Hentai-Telegram: Manga to Telegraph Channel Uploader")
    parser.add_argument(
        "command",
        choices=[
            "run", "worker-node", "check-config", "check-channel", "check-storage",
            "check-source", "health", "backup", "backup-r2", "restore-r2",
        ],
        nargs="?",
        default="run",
    )
    parser.add_argument("--destination")
    parser.add_argument("--manga-id")
    parser.add_argument("--overwrite", action="store_true")
    args = parser.parse_args()

    if args.command == "worker-node":
        handler = logging.StreamHandler()
        handler.setFormatter(JsonFormatter())
        recent_logs = RecentLogs()
        logging.basicConfig(handlers=[handler, recent_logs], level=logging.INFO)
        try:
            worker_settings = WorkerNodeSettings.from_env()
            from hentai_telegram.workers.remote import RemoteWorkerRunner

            s3_client = None
            if worker_settings.s3_endpoint_url and worker_settings.s3_bucket_name:
                from hentai_telegram.storage.s3 import S3StorageClient

                s3_client = S3StorageClient(
                    endpoint_url=worker_settings.s3_endpoint_url,
                    bucket_name=worker_settings.s3_bucket_name,
                    access_key_id=worker_settings.s3_access_key_id,
                    secret_access_key=worker_settings.s3_secret_access_key,
                    public_url=worker_settings.s3_public_url,
                    region_name=worker_settings.s3_region_name,
                    key_prefix=worker_settings.s3_key_prefix,
                )
            runner = RemoteWorkerRunner(worker_settings, s3_client=s3_client)
            asyncio.run(runner.run())
        except (ValueError, RuntimeError, PermissionError) as exc:
            parser.exit(2, f"Worker startup failed: {exc}\n")
        return

    db_path = database_path(os.getenv("DATABASE_URL", "sqlite+aiosqlite:///./data/app/hentai_telegram.db"))

    if args.command == "health":
        try:
            alive = time.time() - float((db_path.parent / "heartbeat").read_text()) < 60
        except (OSError, ValueError):
            alive = False
        raise SystemExit(0 if alive else 1)

    if args.command == "backup":
        if not args.destination:
            parser.error("--destination is required")
        backup_database(db_path, args.destination)
        print(f"Database backed up to {args.destination}")
        return

    handler = logging.StreamHandler()
    handler.setFormatter(JsonFormatter())
    recent_logs = RecentLogs()
    logging.basicConfig(handlers=[handler, recent_logs], level=logging.INFO)

    try:
        settings = Settings.from_env()

        if args.command == "check-config":
            print("Configuration valid:")
            print(f"• Allowed Admin IDs: {list(settings.allowed_user_ids)}")
            print(f"• Target Channel: {settings.telegram_channel_id or '(Not specified)'}")
            print(f"• Telegraph API: {settings.telegraph_api_url}")
            if settings.s3_endpoint_url and settings.s3_bucket_name:
                print(f"• Image Storage: R2/B2 S3 (Bucket: {settings.s3_bucket_name}, Endpoint: {settings.s3_endpoint_url})")
                print(f"• Public Image URL: {settings.s3_public_url or f'{settings.s3_endpoint_url}/{settings.s3_bucket_name}'}")
                print(f"• S3 Key Prefix: {settings.s3_key_prefix}")
            else:
                print(f"• Image Storage: HTTP/Catbox ({settings.telegraph_upload_url})")
            if settings.image_optimize_enabled:
                eff_fmt = (
                    f"Cover JPEG + Others {settings.image_format}"
                    if settings.telegraph_cover_jpeg and settings.image_format != "JPEG"
                    else settings.image_format
                )
                print(
                    f"• Image Optimization: Enabled ({eff_fmt}, BW Q{settings.quality_bw}/W{settings.max_width_bw}px, "
                    f"Color Q{settings.quality_color}/W{settings.max_width_color}px)"
                )
            else:
                print("• Image Optimization: Disabled")
            print(f"• Telegraph Max Images/Page: {settings.telegraph_max_images_per_page}")
            print(f"• Telegraph Publish Delay: {settings.telegraph_publish_delay}s")
            print(f"• Instant View Prewarm Delay: {settings.instant_view_prewarm_delay}s")
            print(f"• Storage Root: {settings.storage_root}")
            if settings.miniapp_enabled:
                print(
                    f"• Mini App Panel: Enabled ({settings.miniapp_host}:{settings.miniapp_port}, "
                    f"Public URL: {settings.miniapp_public_url})"
                )
            else:
                print("• Mini App Panel: Disabled")
            if settings.multi_node_enabled:
                print(
                    f"• Multi-Node Download: Enabled (Local Worker: {settings.local_worker_enabled}, "
                    f"Worker API: {settings.worker_api_enabled}, Policy: {settings.node_dispatch_policy}, "
                    f"Lease: {settings.node_lease_seconds}s)"
                )
            else:
                print("• Multi-Node Download: Disabled")
            return

        if args.command == "check-storage":
            if not settings.s3_endpoint_url or not settings.s3_bucket_name:
                print("未配置 S3 / R2 / B2 对象存储（当前使用默认图床 Catbox）")
                return
            from hentai_telegram.storage.s3 import S3StorageClient, S3StorageError
            s3 = S3StorageClient(
                endpoint_url=settings.s3_endpoint_url,
                bucket_name=settings.s3_bucket_name,
                access_key_id=settings.s3_access_key_id,
                secret_access_key=settings.s3_secret_access_key,
                public_url=settings.s3_public_url,
                region_name=settings.s3_region_name,
                key_prefix=settings.s3_key_prefix,
            )
            try:
                info = s3.verify_bucket()
                print("R2/B2 对象存储连接与鉴权测试成功！")
                print(f"• Endpoint: {info['endpoint']}")
                print(f"• Bucket: {info['bucket']}")
                print(f"• Region: {info['region']}")
                print(f"• Public URL: {info['public_url']}")
            except S3StorageError as exc:
                parser.exit(2, f"R2/B2 存储桶测试失败: {exc}\n")
            return

        if args.command == "check-channel":
            from aiogram import Bot

            async def test_ch():
                bot = Bot(settings.telegram_bot_token)
                try:
                    pub = ChannelPublisher(bot, settings.telegram_channel_id)
                    info = await pub.verify_channel()
                    print(f"Channel verified successfully: {info}")
                finally:
                    await bot.session.close()

            asyncio.run(test_ch())
            return

        if args.command == "backup-r2":
            from hentai_telegram.storage.s3 import S3StorageClient

            if not settings.s3_endpoint_url or not settings.s3_bucket_name:
                parser.exit(2, "未配置 S3 / R2 对象存储\n")
            s3 = S3StorageClient(
                endpoint_url=settings.s3_endpoint_url,
                bucket_name=settings.s3_bucket_name,
                access_key_id=settings.s3_access_key_id,
                secret_access_key=settings.s3_secret_access_key,
                public_url=settings.s3_public_url,
                region_name=settings.s3_region_name,
                key_prefix=settings.s3_key_prefix,
            )
            store = Store(db_path)
            try:
                ok = asyncio.run(sync_library_to_r2(store, s3))
                if not ok:
                    parser.exit(2, "R2 漫画库备份失败\n")
                print(f"Library backed up to R2 key: {s3.library_backup_key()} ({store.count_manga()} manga)")
            finally:
                store.close()
            return

        if args.command == "restore-r2":
            from hentai_telegram.storage.s3 import S3StorageClient

            if not settings.s3_endpoint_url or not settings.s3_bucket_name:
                parser.exit(2, "未配置 S3 / R2 对象存储\n")
            s3 = S3StorageClient(
                endpoint_url=settings.s3_endpoint_url,
                bucket_name=settings.s3_bucket_name,
                access_key_id=settings.s3_access_key_id,
                secret_access_key=settings.s3_secret_access_key,
                public_url=settings.s3_public_url,
                region_name=settings.s3_region_name,
                key_prefix=settings.s3_key_prefix,
            )
            store = Store(db_path)
            try:
                payload = asyncio.run(s3.download_json(s3.library_backup_key()))
                if payload is None:
                    parser.exit(2, f"R2 中未找到备份文件: {s3.library_backup_key()}\n")
                stats = store.import_library(payload, overwrite=args.overwrite)
                print(f"Library restored from R2: {stats}")
            finally:
                store.close()
            return

        if args.command == "check-source":
            from hentai_telegram.providers.reference import parse_reference

            if not args.manga_id:
                parser.error("check-source requires --manga-id")
            source_id = parse_reference(args.manga_id)
            provider = (
                CommandProvider(settings.provider_command, settings.operation_timeout)
                if os.getenv("PROVIDER_COMMAND")
                else JmProvider(settings.provider_command, settings.operation_timeout)
            )
            manga = asyncio.run(provider.get_manga(source_id))
            print(f"数据源元数据查询成功: 《{manga.title}》 共 {len(manga.chapters)} 个章节。")
            return

        should_restart = False
        with instance_lock(db_path.parent / "instance.lock"):
            should_restart = asyncio.run(run(settings, db_path, recent_logs))
        if should_restart:
            logger.info("restarting_process_after_update")
            os.execv(sys.executable, [sys.executable, "-m", "hentai_telegram.main", *sys.argv[1:]])

    except JobError as exc:
        parser.exit(2, f"检查失败 [{exc.code}]：{exc}\n")
    except (ValueError, RuntimeError, PermissionError) as exc:
        parser.exit(2, f"Startup failed: {exc}\n")


if __name__ == "__main__":
    main()
