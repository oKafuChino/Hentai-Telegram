import asyncio
import io
import json
import logging
import os
import sys
import tempfile
import unittest
from datetime import UTC, datetime
from html import unescape
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch
from urllib.parse import quote

import aiohttp
from aiogram import Bot
from aiogram.exceptions import TelegramBadRequest, TelegramRetryAfter
from aiogram.methods import SendMessage
from aiogram.types import Chat, Message, Update, User
from PIL import Image

from hentai_telegram.bot.app import create_dispatcher, progress_updater
from hentai_telegram.bot.completion import cover_bytes
from hentai_telegram.bot.presentation import describe_manga, describe_task
from hentai_telegram.config import Settings
from hentai_telegram.db.store import Store
from hentai_telegram.domain.errors import JobError
from hentai_telegram.domain.models import Chapter, Manga, Page
from hentai_telegram.integrations.telegraph import TelegraphClient, warm_telegraph_preview
from hentai_telegram.providers.command import CommandProvider
from hentai_telegram.providers.exhentai import ExHentaiProvider
from hentai_telegram.providers.image_decoder import decode as decode_jm_page
from hentai_telegram.providers.jm_adapter import handle as jm_handle
from hentai_telegram.providers.nhentai import NHentaiProvider
from hentai_telegram.providers.reference import parse_reference
from hentai_telegram.services.channel_push import ChannelPublisher, channel_post_link
from hentai_telegram.services.diagnostics import RecentLogs
from hentai_telegram.services.tasks import TaskService
from hentai_telegram.storage.cbz import validate_image
from hentai_telegram.storage.optimizer import slice_tall_image
from hentai_telegram.storage.s3 import S3StorageClient
from hentai_telegram.workers.queue import Worker


class TestAuditFixes(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.temp_dir = tempfile.TemporaryDirectory()
        self.root = Path(self.temp_dir.name)
        self.store = Store(self.root / "test.db")
        self.provider = MagicMock(source="jmcomic")
        self.provider.get_manga = AsyncMock(
            return_value=Manga(
                source="jmcomic",
                source_id="12345",
                title="测试漫画",
                authors=("作者A",),
                chapters=(Chapter("c1", 1, "第一话"),),
            )
        )
        self.service = TaskService(
            self.store,
            self.provider,
            allowed_user_ids=frozenset({1001}),
        )

    async def asyncTearDown(self):
        self.store.close()
        self.temp_dir.cleanup()

    def test_store_rejects_invalid_update_columns(self):
        task = self.store.submit(
            Manga("jmcomic", "12345", "测试", chapters=(Chapter("c1", 1, "一"),)),
            1001,
            1001,
        )
        with self.assertRaises(ValueError):
            self.store.update(task["id"], snapshot="evil")
        with self.assertRaises(ValueError):
            self.store.update_chapter(1, manga_id=999)
        with self.assertRaises(ValueError):
            self.store.update_manga(task["manga_id"], source="evil")

    def test_store_prefix_resolution_and_paused_disk_cancel_recover(self):
        m1 = Manga("jmcomic", "1001", "漫画1", chapters=(Chapter("c1", 1, "一"),))
        t1 = self.store.submit(m1, 1001, 1001)
        prefix = t1["id"][:8]
        self.assertEqual(self.store.resolve_task(prefix)["id"], t1["id"])

        # Simulate PAUSED_DISK -> cancel should immediately mark CANCELLED
        self.store.update(t1["id"], status="PAUSED_DISK", error_code="DISK_LOW", error="low")
        self.store.request_cancel(prefix, 1001)
        self.assertEqual(self.store.get(t1["id"])["status"], "CANCELLED")

        # Simulate CANCEL_REQUESTED across restart -> recover finalizes as CANCELLED
        m2 = Manga("jmcomic", "1002", "漫画2", chapters=(Chapter("c2", 1, "一"),))
        t2 = self.store.submit(m2, 1001, 1001)
        self.store.update(t2["id"], status="DOWNLOADING")
        self.store.request_cancel(t2["id"], 1001)
        self.assertEqual(self.store.get(t2["id"])["status"], "CANCEL_REQUESTED")
        self.store.recover()
        self.assertEqual(self.store.get(t2["id"])["status"], "CANCELLED")

        # Simulate PAUSED_DISK recovery when space frees up
        m3 = Manga("jmcomic", "1003", "漫画3", chapters=(Chapter("c3", 1, "一"),))
        t3 = self.store.submit(m3, 1001, 1001)
        self.store.update(t3["id"], status="PAUSED_DISK", error_code="DISK_LOW", error="low")
        resumed = self.store.resume_paused_disk()
        self.assertEqual(resumed, 1)
        self.assertEqual(self.store.get(t3["id"])["status"], "QUEUED")

    def test_store_force_resubmit_clears_index_pages_and_obsolete_chapters(self):
        m_old = Manga(
            "jmcomic",
            "500",
            "旧标题",
            chapters=(Chapter("c1", 1, "一"), Chapter("c2", 2, "二")),
        )
        t1 = self.store.submit(m_old, 1001, 1001)
        manga_id = t1["manga_id"]
        self.store.update_manga(manga_id, index_url="https://telegra.ph/old-index")
        for ch in self.store.chapters(manga_id):
            self.store.update_chapter(
                ch["id"],
                telegraph_url=f"https://telegra.ph/{ch['source_id']}",
                pages=json.dumps([{"number": 1, "url": "jm:1:0"}]),
                status="COMPLETED",
            )
        self.store.finish(t1["id"], "COMPLETED")

        # Resubmit with force=True and a different chapter list
        m_new = Manga("jmcomic", "500", "新标题", chapters=(Chapter("c3", 1, "新章"),))
        self.store.submit(m_new, 1001, 1001, force=True)
        manga_row = self.store.get_manga("jmcomic", "500")
        self.assertIsNone(manga_row["index_url"])
        chapters = self.store.chapters(manga_id)
        self.assertEqual([c["source_id"] for c in chapters], ["c3"])
        self.assertIsNone(chapters[0]["telegraph_url"])
        self.assertIsNone(chapters[0]["pages"])

    async def test_retry_respects_active_and_completed_tasks(self):
        t_failed = self.store.submit(
            Manga("jmcomic", "12345", "漫画", chapters=(Chapter("c1", 1, "一"),)),
            1001,
            1001,
        )
        self.store.finish(t_failed["id"], "FAILED", "NETWORK", "timeout")

        # Resubmitting creates an active task; retrying old failed task must raise ValueError, not IntegrityError
        t_active = await self.service.download("12345", 1001, 1001)
        with self.assertRaisesRegex(ValueError, "正在处理"):
            self.service.retry(t_failed["id"], 1001)

        # Completing active task also prevents unforced retry of old failed task
        self.store.finish(t_active["id"], "COMPLETED")
        with self.assertRaisesRegex(ValueError, "已完成并发布"):
            self.service.retry(t_failed["id"], 1001)

    async def test_check_and_delete_gallery_references_and_presentation(self):
        nh = MagicMock(
            source="nhentai",
            get_manga=AsyncMock(
                return_value=Manga("nhentai", "42", "NH Title", chapters=(Chapter("https://nhentai.net/g/42/", 1, "全本"),))
            ),
        )
        eh = MagicMock(
            source="ehentai",
            get_manga=AsyncMock(
                return_value=Manga("ehentai", "77", "EH Title", chapters=(Chapter("https://e-hentai.org/g/77/0123456789/", 1, "全本"),))
            ),
        )
        svc = TaskService(
            self.store,
            self.provider,
            allowed_user_ids=frozenset({1001}),
            nhentai_provider=nh,
            ehentai_provider=eh,
        )

        nh_manga = await svc.check("https://nhentai.net/g/42/", 1001)
        self.assertIn("<code>NH42</code>", describe_manga(nh_manga))
        eh_manga = await svc.check("https://e-hentai.org/g/77/0123456789/", 1001)
        self.assertIn("<code>EH77</code>", describe_manga(eh_manga))

        t_nh = self.store.submit(nh_manga, 1001, 1001)
        self.store.finish(t_nh["id"], "COMPLETED")
        res = await svc.delete("NH42", 1001)
        self.assertTrue(res["found_in_db"])
        self.assertIsNone(self.store.get_manga("nhentai", "42"))

    async def test_bot_cancel_retry_prefix_logs_escaping_and_eh_autodetect(self):
        eh = MagicMock(
            source="ehentai",
            get_manga=AsyncMock(
                return_value=Manga("ehentai", "88", "EH <Title>", chapters=(Chapter("https://e-hentai.org/g/88/0123456789/", 1, "全本"),))
            ),
        )
        svc = TaskService(self.store, self.provider, allowed_user_ids=frozenset({1001}), ehentai_provider=eh)
        logs = RecentLogs()
        with patch.dict(
            os.environ,
            {
                "B2_APPLICATION_KEY": "secret-b2-key-123",
                "CATBOX_USERHASH": "secret-catbox-456",
                "NHENTAI_API_KEY": "secret-nh-key-789",
            },
        ):
            logs = RecentLogs()
            record = logging.LogRecord(
                "test",
                logging.INFO,
                __file__,
                1,
                "Authorization: Key secret-nh-key-789 b2=secret-b2-key-123 hash=secret-catbox-456 <tag>",
                (),
                None,
            )
            logs.emit(record)
        snap = logs.snapshot()
        self.assertNotIn("secret-b2-key-123", snap)
        self.assertNotIn("secret-catbox-456", snap)
        self.assertNotIn("secret-nh-key-789", snap)

        diag = MagicMock()
        diag.recent_logs.return_value = "<script>&" * 800
        bot = Bot("123456:TEST_TOKEN")
        self.addAsyncCleanup(bot.session.close)
        dispatcher = create_dispatcher(svc, diag, MagicMock(), frozenset({1001}))
        reply = SimpleNamespace(message_id=10, edit_text=AsyncMock())

        async def send(text):
            reply.edit_text.reset_mock()
            msg = Message(
                message_id=1,
                date=datetime.now(UTC),
                chat=Chat(id=1001, type="private"),
                from_user=User(id=1001, is_bot=False, first_name="Admin"),
                text=text,
            )
            with patch.object(Message, "answer", new_callable=AsyncMock, return_value=reply) as ans:
                await dispatcher.feed_update(bot, Update(update_id=1, message=msg))
            return ans, reply

        # Pasting E-Hentai link directly in private chat uses E-Hentai provider
        await send("https://e-hentai.org/g/88/0123456789/")
        eh.get_manga.assert_awaited_once()
        task, = self.store.tasks()
        self.assertEqual(task["source"], "ehentai")

        # /cancel with 8-char prefix succeeds
        ans, _ = await send(f"/cancel {task['id'][:8]}")
        self.assertIn("已提交取消请求", ans.call_args.args[0])
        self.assertEqual(self.store.get(task["id"])["status"], "CANCELLED")

        # /cancel with HTML characters in error uses parse_mode="HTML" and escapes tags
        with patch.object(svc, "cancel", side_effect=ValueError("bad <task>")):
            ans, _ = await send("/cancel <bad>")
        self.assertEqual(ans.call_args.kwargs.get("parse_mode"), "HTML")
        self.assertIn("&lt;task&gt;", ans.call_args.args[0])

        # /logs bounds length safely even with many escaped characters
        ans, _ = await send("/logs")
        logs_text = ans.call_args.args[0]
        self.assertEqual(ans.call_args.kwargs.get("parse_mode"), "HTML")
        self.assertLessEqual(len(logs_text), 4000)
        self.assertLessEqual(len(unescape(logs_text).encode("utf-16-le")) // 2, 4096)

    async def test_channel_publisher_long_metadata_and_flood_wait(self):
        bot = AsyncMock()
        mock_msg = MagicMock(message_id=42)
        bot.send_message.side_effect = [
            TelegramRetryAfter(method=SendMessage(chat_id=1, text="x"), message="flood", retry_after=1),
            mock_msg,
        ]
        pub = ChannelPublisher(bot, "-1001234567890")
        manga = Manga("jmcomic", "12345", "&" * 300, authors=("作者<&" * 50,), tags=("&" * 200,))
        with patch("asyncio.sleep", new_callable=AsyncMock) as sleep_mock:
            msg_id = await pub.publish(manga, [])
        self.assertEqual(msg_id, 42)
        sleep_mock.assert_awaited_once()
        caption = bot.send_message.call_args.kwargs["text"]
        self.assertIn("🆔 漫画 ID：<code>JM12345</code>", caption)
        self.assertIn("📖 来源:", caption)
        self.assertNotIn("更多章节请在线阅读", caption)
        self.assertEqual(channel_post_link(-1001234567890, 42), "https://t.me/c/1234567890/42")
        self.assertIn("https://t.me/c/1234567890/42", describe_task(
            {"id": "1234", "snapshot": json.dumps({"title": "t", "source_id": "1"}), "status": "COMPLETED", "channel_message_id": 42},
            channel_id=-1001234567890,
        ))

    async def test_telegraph_create_page_flood_wait_and_sync_fast_fail(self):
        client = TelegraphClient(access_token="tok")
        session = MagicMock()
        flood_resp = AsyncMock(status=200)
        flood_resp.json.return_value = {"ok": False, "error": "FLOOD_WAIT_1"}
        ok_resp = AsyncMock(status=200)
        ok_resp.json.return_value = {"ok": True, "result": {"path": "ok", "url": "https://telegra.ph/ok"}}
        edit_ok_resp = AsyncMock(status=200)
        edit_ok_resp.json.return_value = {"ok": True, "result": {"path": "ok", "url": "https://telegra.ph/ok"}}
        session.post.return_value.__aenter__.side_effect = [flood_resp, ok_resp, edit_ok_resp]
        with patch("hentai_telegram.integrations.telegraph.asyncio.sleep", new_callable=AsyncMock) as sleep_mock:
            url = await client.create_page(session, "Title", [{"tag": "p", "children": ["hi"]}])
        self.assertEqual(url, "https://telegra.ph/ok")
        sleep_mock.assert_awaited_once_with(1)
        self.assertFalse(await client.delete_page("https://evil.com/telegra.ph/victim", session=session))

        from src.config import Settings as LegacySettings
        from src.telegraph_pub import TelegraphPublisher

        pub = TelegraphPublisher(LegacySettings(telegraph_access_token="tok"))
        mock_http_resp = MagicMock()
        mock_http_resp.json.return_value = {"ok": False, "error": "ACCESS_TOKEN_INVALID"}
        mock_client = MagicMock()
        mock_client.__enter__.return_value.post.return_value = mock_http_resp
        with (
            patch("src.telegraph_pub.httpx.Client", return_value=mock_client),
            patch("src.telegraph_pub.time.sleep") as sync_sleep,
            self.assertRaisesRegex(RuntimeError, "ACCESS_TOKEN_INVALID"),
        ):
            pub._call_api_sync("createPage", {"title": "x"})
        sync_sleep.assert_not_called()

    async def test_command_provider_isolation_broken_pipe_and_nan_retry(self):
        cp = CommandProvider(json.dumps([sys.executable, "-c", "import sys; sys.exit(1)"]))
        with patch.dict(os.environ, {"NHENTAI_API_KEY": "secret", "JM_API_DOMAINS": "jm.test"}, clear=True):
            self.assertEqual(cp.child_environment(), {"JM_API_DOMAINS": "jm.test"})

        with self.assertRaises(JobError) as ctx:
            await cp.request({"operation": "metadata", "id": "1"})
        self.assertEqual(ctx.exception.code, "PROVIDER_FAILED")

        nan_cp = CommandProvider(json.dumps([
            sys.executable, "-c",
            "import json; print(json.dumps({'error': {'code': 'RATE_LIMIT', 'retry_after': float('nan')}}))",
        ]))
        with self.assertRaises(JobError) as nan_ctx:
            await nan_cp.request({"operation": "metadata", "id": "1"})
        self.assertEqual(nan_ctx.exception.delay, 0.0)

    def test_image_decoder_rgba_and_validate_image_limit_and_compressor(self):
        rgba_png = self.root / "rgba.png"
        Image.new("RGBA", (20, 20), (10, 20, 30, 0)).save(rgba_png, "PNG")
        out_jpg = self.root / "out.jpg"
        decode_jm_page({
            "source": str(rgba_png),
            "destination": str(out_jpg),
            "max_bytes": 100000,
            "max_pixels": 100000,
            "budget": 100000,
            "segments": 0,
        })
        self.assertTrue(out_jpg.is_file())
        with Image.open(out_jpg) as img:
            self.assertEqual(img.format, "JPEG")

        with self.assertRaises(JobError) as limit_err:
            validate_image(rgba_png, max_bytes=100000, max_pixels=100)
        self.assertEqual(limit_err.exception.code, "IMAGE_LIMIT")
        self.assertFalse(limit_err.exception.retryable)

        from src.compressor import compress_single_image
        from src.config import CompressConfig

        cfg = CompressConfig(max_width_bw=0, max_width_color=0, max_slice_height=0, image_format="JPEG")
        slices = compress_single_image((1, str(rgba_png), cfg))
        self.assertEqual(len(slices), 1)
        self.assertEqual(slices[0][0], "001.jpg")

    def test_exhentai_cookie_parsing_reference_s3_and_configure(self):
        ex = ExHentaiProvider(
            "ipb_member_id=123; ipb_pass_hash=abc; igneous=xyz; path=/; bad:key=1; extra=ok",
            timeout=5,
            max_pages=10,
        )
        self.assertTrue(ex.configured)
        self.assertEqual(ex.cookie_header, "ipb_member_id=123; ipb_pass_hash=abc; igneous=xyz")

        for bad_ref in ("https://example.test:99999/album/1", "https://[::1/album/1", "https://example.test/al\nbum/1"):
            with self.subTest(bad_ref=bad_ref), self.assertRaises(ValueError):
                parse_reference(bad_ref, ("example.test",))

        s3 = S3StorageClient("https://r2.example.com", "b", "k", "s")
        with self.assertRaises(ValueError):
            s3.build_key("../evil", 1, 1, ".jpg")

        sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
        from configure import encode, parse

        parsed = parse(
            "TELEGRAPH_ACCESS_TOKEN=       # 留空则首次运行自动生成\n"
            'EXHENTAI_COOKIE="ipb_member_id=1; igneous=2"\n'
            f"QUOTED={encode('a\\b\'c')}\n"
        )
        self.assertEqual(parsed["TELEGRAPH_ACCESS_TOKEN"], "")
        self.assertEqual(parsed["EXHENTAI_COOKIE"], "ipb_member_id=1; igneous=2")
        self.assertEqual(parsed["QUOTED"], "a\\b'c")

    async def test_worker_retry_preserves_staging_and_resumes_paused_disk(self):
        task = self.store.submit(
            Manga("jmcomic", "900", "测试", chapters=(Chapter("c1", 1, "一"),)),
            1001,
            1001,
        )
        png = io.BytesIO()
        Image.new("RGB", (8, 8), "white").save(png, "PNG")
        png_bytes = png.getvalue()
        calls = 0

        async def flaky_download(page, dest, max_bytes):
            nonlocal calls
            calls += 1
            if page.number == 2 and calls == 2:
                raise JobError("NETWORK", "transient", retryable=True)
            dest.write_bytes(png_bytes)

        provider = SimpleNamespace(
            source="jmcomic",
            get_pages=AsyncMock(return_value=(Page(1, "jm:c1:1"), Page(2, "jm:c1:2"))),
            download=flaky_download,
        )
        telegraph = MagicMock(
            upload_image=AsyncMock(return_value="https://telegra.ph/file/1.webp"),
            create_chapter_page=AsyncMock(return_value="https://telegra.ph/ch1"),
        )
        publisher = MagicMock(publish=AsyncMock(return_value=11))
        settings = Settings(
            "tok",
            frozenset({1001}),
            "@ch",
            storage_root=str(self.root / "storage"),
            disk_space_check_enabled=True,
            min_free_space_gb=1,
            resume_free_space_gb=2,
            telegraph_publish_delay=0.0,
        )
        worker = Worker(self.store, provider, telegraph, publisher, settings)

        # First attempt fails on page 2 -> RETRY_WAIT and preserves page 1 in staging
        with patch("hentai_telegram.workers.queue.shutil.disk_usage", return_value=SimpleNamespace(free=10 * 1024**3)):
            await worker.run_once()
        st = self.store.get(task["id"])
        self.assertEqual(st["status"], "RETRY_WAIT")
        ch_id = self.store.chapters(task["manga_id"])[0]["id"]
        self.assertTrue((worker.staging / task["id"] / str(ch_id) / "000001.png").is_file())

        # Force next_at ready -> simulate disk low -> PAUSED_DISK -> then recover space -> COMPLETED
        self.store.update(task["id"], next_at=0)
        with patch("hentai_telegram.workers.queue.shutil.disk_usage", return_value=SimpleNamespace(free=100)):
            await worker.run_once()
        self.assertEqual(self.store.get(task["id"])["status"], "PAUSED_DISK")

        with patch("hentai_telegram.workers.queue.shutil.disk_usage", return_value=SimpleNamespace(free=10 * 1024**3)):
            await worker.run_once()
        self.assertEqual(self.store.get(task["id"])["status"], "COMPLETED")
        self.assertEqual(calls, 4)

    def test_completion_cover_bytes_uses_manga_id_safely(self):
        task = self.store.submit(
            Manga("jmcomic", "901", "封面", chapters=(Chapter("c1", 1, "一"),)),
            1001,
            1001,
        )
        self.assertIsNone(cover_bytes(self.store, task, self.root))

    def test_jm_adapter_download_batch_cleans_part_on_error(self):
        client = MagicMock()
        client.get_photo_detail.return_value = ["img0"]
        client.download_by_image_detail.side_effect = lambda img, path: Path(path).write_bytes(b"not-an-image")
        with tempfile.TemporaryDirectory() as d:
            req = {
                "operation": "download_batch",
                "pages": [{"url": "jm:1:0", "number": 1}],
                "directory": d,
                "max_bytes": 10000,
                "max_pixels": 10000,
                "budget": 10000,
            }
            with self.assertRaises(JobError):
                jm_handle(req, client)
            self.assertEqual(list(Path(d).iterdir()), [])

    async def test_nhentai_caps_retry_after(self):
        from contextlib import asynccontextmanager

        nh = NHentaiProvider(timeout=2, max_pages=10)
        self.assertEqual(nh.timeout.sock_connect, 2)

        @asynccontextmanager
        async def fake_session():
            @asynccontextmanager
            async def fake_get(url, *, headers, allow_redirects):
                yield SimpleNamespace(status=429, headers={"Retry-After": "99999999"})

            yield SimpleNamespace(get=fake_get)

        with patch.object(nh, "_session", fake_session), self.assertRaises(JobError) as err:
            await nh.get_manga("12345")
        self.assertEqual(err.exception.delay, 86400)

    async def test_telegraph_multi_volume_tracks_all_urls_slug_budget_and_deletes_on_del(self):
        client = TelegraphClient(access_token="tok", max_images_per_page=2)
        created_titles: list[str] = []
        edited_titles: list[str] = []
        counter = 0

        async def fake_post_api(session, endpoint, payload, action_label, **kwargs):
            nonlocal counter
            if endpoint == "createPage":
                counter += 1
                created_titles.append(payload["title"])
                return {"ok": True, "result": {"path": f"vol-{counter}", "url": f"https://telegra.ph/vol-{counter}"}}
            if endpoint == "editPage":
                edited_titles.append(payload["title"])
            return {"ok": True, "result": {}}

        long_title = "超长汉字漫画标题测试文本" * 8
        with (
            patch.object(client, "_post_api", side_effect=fake_post_api),
            patch("hentai_telegram.integrations.telegraph.asyncio.sleep", new_callable=AsyncMock),
        ):
            first_url = await client.create_chapter_page(
                MagicMock(),
                long_title,
                "第一话",
                1,
                [f"https://img.test/{i}.jpg" for i in range(4)],
            )
            index_url = await client.create_index_page(
                MagicMock(),
                long_title,
                ("作者",),
                ("标签",),
                "555",
                [{"telegraph_url": first_url, "ordinal": 1, "title": "第一话"}],
            )

        self.assertEqual(first_url, "https://telegra.ph/vol-1")
        self.assertEqual(client.chapter_page_urls[first_url], ["https://telegra.ph/vol-1", "https://telegra.ph/vol-2"])
        self.assertEqual(len(created_titles), 3)
        import uuid as _uuid

        for title in created_titles:
            _uuid.UUID(title)
        for title in edited_titles:
            self.assertLessEqual(len(title), 64)
            self.assertLessEqual(len(quote(title, safe="-_~")), 180)
        self.assertTrue(edited_titles[0].endswith("(上)"))
        self.assertTrue(edited_titles[1].endswith("(下)"))
        self.assertTrue(edited_titles[-1].endswith(" - 目录"))

        # Simulate DB storage with multi-volume telegraph_urls and verify /del deletes all volumes
        manga = Manga("jmcomic", "555", long_title, chapters=(Chapter("c1", 1, "一"),))
        t = self.store.submit(manga, 1001, 1001)
        self.store.update_manga(t["manga_id"], index_url=index_url)
        ch = self.store.chapters(t["manga_id"])[0]
        self.store.update_chapter(
            ch["id"],
            telegraph_url=first_url,
            telegraph_urls=json.dumps(client.chapter_page_urls[first_url]),
            status="COMPLETED",
        )
        self.store.finish(t["id"], "COMPLETED")

        tg_del = MagicMock(delete_pages=AsyncMock(return_value=3))
        res = await self.service.delete("555", 1001, telegraph_client=tg_del)
        self.assertEqual(res["deleted_telegraph_count"], 3)
        deleted_urls = tg_del.delete_pages.await_args.args[0]
        self.assertEqual(set(deleted_urls), {index_url, "https://telegra.ph/vol-1", "https://telegra.ph/vol-2"})

    async def test_store_cancel_tasks_and_service_cancel_batch(self):
        t_q = self.store.submit(Manga("jmcomic", "701", "排队", chapters=(Chapter("c1", 1, "一"),)), 1001, 1001)
        t_r = self.store.submit(Manga("jmcomic", "702", "运行", chapters=(Chapter("c1", 1, "一"),)), 1001, 1001)
        t_c = self.store.submit(Manga("jmcomic", "703", "完成", chapters=(Chapter("c1", 1, "一"),)), 1001, 1001)
        self.store.update(t_r["id"], status="DOWNLOADING")
        self.store.finish(t_c["id"], "COMPLETED")
        batch = self.store.create_batch(
            1001,
            1001,
            99,
            [{"ref": "701", "task_id": t_q["id"]}, {"ref": "702", "task_id": t_r["id"]}, {"ref": "703", "task_id": t_c["id"]}],
        )

        cancelled = self.service.cancel_batch(batch["id"], 1001)
        self.assertEqual(cancelled, 2)
        self.assertEqual(self.store.get(t_q["id"])["status"], "CANCELLED")
        self.assertEqual(self.store.get(t_r["id"])["status"], "CANCEL_REQUESTED")
        self.assertEqual(self.store.get(t_c["id"])["status"], "COMPLETED")

    async def test_text_handler_routes_single_line_nh_reference(self):
        nh = MagicMock(
            source="nhentai",
            get_manga=AsyncMock(
                return_value=Manga("nhentai", "987654", "NH Work", chapters=(Chapter("https://nhentai.net/g/987654/", 1, "全本"),))
            ),
        )
        svc = TaskService(self.store, self.provider, allowed_user_ids=frozenset({1001}), nhentai_provider=nh)
        bot = Bot("123456:TEST_TOKEN")
        self.addAsyncCleanup(bot.session.close)
        dispatcher = create_dispatcher(svc, MagicMock(), MagicMock(), frozenset({1001}))
        reply = SimpleNamespace(message_id=20, edit_text=AsyncMock())
        msg = Message(
            message_id=2,
            date=datetime.now(UTC),
            chat=Chat(id=1001, type="private"),
            from_user=User(id=1001, is_bot=False, first_name="Admin"),
            text="NH987654",
        )
        with patch.object(Message, "answer", new_callable=AsyncMock, return_value=reply):
            await dispatcher.feed_update(bot, Update(update_id=2, message=msg))
        nh.get_manga.assert_awaited_once_with("https://nhentai.net/g/987654/")
        tasks = self.store.tasks()
        self.assertEqual(len(tasks), 1)
        self.assertEqual(tasks[0]["source"], "nhentai")
        self.assertEqual(tasks[0]["jm_id"], "987654")

    async def test_progress_updater_marks_uneditable_finished_batch_completed(self):
        t = self.store.submit(Manga("jmcomic", "704", "完成批次", chapters=(Chapter("c1", 1, "一"),)), 1001, 1001)
        self.store.finish(t["id"], "COMPLETED")
        batch = self.store.create_batch(1001, 1001, 88, [{"ref": "704", "task_id": t["id"]}], completed=False)
        bot = MagicMock()
        bot.edit_message_text = AsyncMock(
            side_effect=TelegramBadRequest(method=SendMessage(chat_id=1001, text="x"), message="Bad Request: message_too_long")
        )
        with (
            patch("hentai_telegram.bot.app.asyncio.sleep", new_callable=AsyncMock, side_effect=asyncio.CancelledError),
            self.assertRaises(asyncio.CancelledError),
        ):
            await progress_updater(bot, self.store, "@ch")
        self.assertEqual(self.store.get_batch(batch["id"])["completed"], 1)

    def test_slice_tall_image_cleans_partial_slices_on_failure(self):
        img_path = self.root / "tall.png"
        Image.new("L", (100, 3200), color=128).save(img_path, "PNG")
        call_count = 0

        def flaky_save(im, temp_path, fmt, target_q, max_bytes=4_500_000):
            nonlocal call_count
            call_count += 1
            if call_count == 2:
                raise OSError("disk full")
            Path(temp_path).write_bytes(b"slice-ok")

        with patch("hentai_telegram.storage.optimizer._save_bounded_image", side_effect=flaky_save):
            result = slice_tall_image(img_path, max_slice_height=1000)

        self.assertEqual(result, [img_path])
        self.assertTrue(img_path.exists())
        self.assertEqual([p.name for p in self.root.iterdir() if p.name.startswith("tall")], ["tall.png"])

    async def test_warm_telegraph_preview_handles_stream_reader_safely(self):
        loop = asyncio.get_running_loop()

        def make_reader(payload: bytes) -> aiohttp.StreamReader:
            reader = aiohttp.StreamReader(MagicMock(), limit=65536, loop=loop)
            reader.feed_data(payload)
            reader.feed_eof()
            return reader

        html = (
            b'<html><head><meta property="og:image" content="https://img.test/cover.jpg"></head>'
            b'<body><img src="https://img.test/cover.jpg"></body></html>'
        )
        oversized_img = b"x" * (9 * 1024 * 1024)

        class FakeResp:
            def __init__(self, status: int, content: aiohttp.StreamReader, headers: dict[str, str]):
                self.status = status
                self.content = content
                self.headers = headers
                self.charset = "utf-8"

            async def __aenter__(self):
                return self

            async def __aexit__(self, *args):
                return False

        session = MagicMock()
        session.get.side_effect = [
            FakeResp(200, make_reader(html), {"Content-Type": "text/html"}),
            FakeResp(200, make_reader(oversized_img), {"Content-Type": "image/jpeg"}),
        ]
        ok = await warm_telegraph_preview(session, "https://telegra.ph/test-page", retry_delay=0)
        self.assertTrue(ok)

    def test_export_import_library_preserves_image_urls(self):
        manga = Manga("jmcomic", "801", "备份测试", chapters=(Chapter("c1", 1, "一"),))
        task = self.store.submit(manga, 1001, 1001)
        ch = self.store.chapters(task["manga_id"])[0]
        urls = ["https://img.example/1.webp", "https://img.example/2.webp"]
        self.store.update_chapter(ch["id"], image_urls=json.dumps(urls), status="COMPLETED")
        self.store.finish(task["id"], "COMPLETED")

        snapshot = self.store.export_library()
        self.assertEqual(snapshot["mangas"][0]["chapters"][0]["image_urls"], urls)

        self.store.import_library(snapshot, overwrite=True)
        restored = self.store.get_manga_with_details("jmcomic", "801")
        self.assertEqual(json.loads(restored["chapters"][0]["image_urls"]), urls)

    def test_claim_task_sql_filter_avoids_head_of_line_starvation(self):
        node, _ = self.store.create_worker_node("ex-only", capabilities=("exhentai",))
        for i in range(105):
            self.store.submit(Manga("jmcomic", str(10000 + i), f"JM {i}", chapters=(Chapter("c1", 1, "一"),)), 1001, 1001)
        ex_task = self.store.submit(
            Manga("exhentai", "999", "EX Target", chapters=(Chapter("https://exhentai.org/g/999/abc/", 1, "全本"),)),
            1001,
            1001,
        )
        claimed = self.store.claim_task(node["id"], worker_capabilities=("exhentai",), lease_seconds=60.0)
        self.assertIsNotNone(claimed)
        self.assertEqual(claimed["id"], ex_task["id"])

    def test_verify_lease_rejects_expired_and_fail_bounds_disk_low_and_delay(self):
        from hentai_telegram.domain.errors import LeaseConflictError

        node, _ = self.store.create_worker_node("w1", capabilities=("jmcomic",))
        t1 = self.store.submit(Manga("jmcomic", "802", "租约", chapters=(Chapter("c1", 1, "一"),)), 1001, 1001)
        claimed = self.store.claim_task(node["id"], lease_seconds=60.0)
        self.store.connection.execute("UPDATE tasks SET lease_expires_at=? WHERE id=?", (1.0, t1["id"]))
        with self.assertRaises(LeaseConflictError):
            self.store.verify_task_lease(t1["id"], node["id"], claimed["lease_token"])
        self.store.finish(t1["id"], "CANCELLED")

        # Non-finite delay must not strand task in RETRY_WAIT with NaN/inf next_at
        t2 = self.store.submit(Manga("jmcomic", "803", "延迟", chapters=(Chapter("c1", 1, "一"),)), 1001, 1001)
        c2 = self.store.claim_task(node["id"], lease_seconds=60.0)
        failed = self.store.fail_task_lease(
            t2["id"], node["id"], c2["lease_token"],
            error_code="NETWORK", error="err", retryable=True, delay=float("inf"), retry_max_attempts=3,
        )
        self.assertEqual(failed["status"], "RETRY_WAIT")
        self.assertLess(failed["next_at"], 1e12)

        # Repeated DISK_LOW pauses task instead of looping forever
        t3 = self.store.submit(Manga("jmcomic", "804", "磁盘", chapters=(Chapter("c1", 1, "一"),)), 1001, 1001)
        for _ in range(5):
            self.store.connection.execute("UPDATE tasks SET status='QUEUED', next_at=0, assigned_node_id=NULL WHERE id=?", (t3["id"],))
            c3 = self.store.claim_task(node["id"], lease_seconds=60.0)
            res = self.store.fail_task_lease(
                t3["id"], node["id"], c3["lease_token"],
                error_code="DISK_LOW", error="low", retryable=True, pause_on_disk_low=False, retry_max_attempts=3,
            )
        self.assertEqual(res["status"], "PAUSED_DISK")
        self.assertEqual(res["attempts"], 5)

    async def test_sync_library_to_r2_serializes_concurrent_calls(self):
        from hentai_telegram.services.tasks import sync_library_to_r2

        in_flight = 0
        max_in_flight = 0

        async def slow_upload(key, payload):
            nonlocal in_flight, max_in_flight
            in_flight += 1
            max_in_flight = max(max_in_flight, in_flight)
            await asyncio.sleep(0.03)
            in_flight -= 1
            return "https://r2.test/ok"

        s3 = MagicMock(
            is_configured=MagicMock(return_value=True),
            library_backup_key=MagicMock(return_value="manga/_backup/library.json"),
            upload_json=AsyncMock(side_effect=slow_upload),
        )
        results = await asyncio.gather(
            sync_library_to_r2(self.store, s3),
            sync_library_to_r2(self.store, s3),
            sync_library_to_r2(self.store, s3),
        )
        self.assertEqual(results, [True, True, True])
        self.assertEqual(max_in_flight, 1)

    def test_s3_key_validation_and_download_json_closes_body_and_limits_size(self):
        from hentai_telegram.storage.s3 import S3StorageError

        s3 = S3StorageClient(
            endpoint_url="https://example.r2.cloudflarestorage.com",
            bucket_name="bkt",
            access_key_id="ak",
            secret_access_key="sk",
        )
        with self.assertRaises(ValueError):
            s3.build_key("123", -1, 1, ".webp")
        with self.assertRaises(ValueError):
            s3.build_key("123", True, 1, ".webp")
        with self.assertRaises(ValueError):
            s3.build_key("123", 1, 1, ".webp;evil")

        fake_body = MagicMock()
        fake_body.read.return_value = b"a" * (64 * 1024 * 1024 + 1)
        s3._s3_client = MagicMock(get_object=MagicMock(return_value={"Body": fake_body}))
        with self.assertRaises(S3StorageError):
            s3.download_json_sync("manga/_backup/library.json")
        fake_body.close.assert_called_once()

    async def test_web_security_headers_on_http_exception_and_worker_validation(self):
        from aiohttp import web
        from aiohttp.test_utils import TestClient, TestServer

        from hentai_telegram.services.diagnostics import redact_secrets
        from hentai_telegram.services.updater import _run_cmd
        from hentai_telegram.web.auth import create_security_headers_middleware
        from hentai_telegram.web.routes import _strict_bool, _validate_image_urls, _validate_pages

        # Redaction helper handles bot tokens, Bearer tokens, and env secrets
        with patch.dict(os.environ, {"S3_SECRET_ACCESS_KEY": "super-secret-r2-key"}):
            red = redact_secrets("tok=123456:ABCDEFGHIJKLMNOPQRSTUVWX Authorization: Bearer abcdef super-secret-r2-key")
        self.assertNotIn("ABCDEFGHIJKLMNOPQRSTUVWX", red)
        self.assertNotIn("super-secret-r2-key", red)
        self.assertNotIn("abcdef", red)

        # URL & pages validation
        with self.assertRaises(ValueError):
            _validate_image_urls(["https://"])
        with self.assertRaises(ValueError):
            _validate_image_urls(["https://user:pass@example.com/1.jpg"])
        with self.assertRaises(TypeError):
            _validate_pages([{"number": 1, "url": "jm:1:0"}][0])
        with self.assertRaises(ValueError):
            _validate_pages([{"number": True, "url": "jm:1:0"}])
        with self.assertRaises(ValueError):
            _validate_pages([{"number": 1, "url": ""}])
        with self.assertRaises(ValueError):
            _strict_bool("false", "enabled")
        self.assertFalse(_strict_bool(False, "enabled"))

        # Security headers attached even on raised HTTPException
        app = web.Application(middlewares=[create_security_headers_middleware()])

        async def boom(_request):
            raise web.HTTPNotFound()

        app.router.add_get("/missing", boom)
        async with TestClient(TestServer(app)) as tc:
            resp = await tc.get("/missing")
            self.assertEqual(resp.status, 404)
            self.assertEqual(resp.headers.get("X-Content-Type-Options"), "nosniff")
            self.assertEqual(resp.headers.get("Referrer-Policy"), "no-referrer")
            self.assertIn("Content-Security-Policy", resp.headers)

        # Subprocess killed on cancellation in updater._run_cmd
        proc = MagicMock(returncode=None, kill=MagicMock())
        proc.communicate = AsyncMock(side_effect=[asyncio.CancelledError(), (b"", b"")])
        with (
            patch("hentai_telegram.services.updater.asyncio.create_subprocess_exec", new_callable=AsyncMock, return_value=proc),
            self.assertRaises(asyncio.CancelledError),
        ):
            await _run_cmd(["git", "status"], self.root, timeout=10.0)
        proc.kill.assert_called_once()

    def test_config_rejects_nan_float_and_non_positive_worker_limits(self):
        from hentai_telegram.config import WorkerNodeSettings

        with patch.dict(
            os.environ,
            {
                "TELEGRAM_BOT_TOKEN": "tok",
                "TELEGRAM_ALLOWED_USER_IDS": "1001",
                "TELEGRAPH_PUBLISH_DELAY": "nan",
                "INSTANT_VIEW_PREWARM_DELAY": "inf",
                "GRAYSCALE_THRESHOLD": "nan",
            },
            clear=True,
        ):
            cfg = Settings.from_env()
        self.assertEqual(cfg.telegraph_publish_delay, 15.0)
        self.assertEqual(cfg.instant_view_prewarm_delay, 3.0)
        self.assertEqual(cfg.grayscale_threshold, 3.5)

        with (
            patch.dict(
                os.environ,
                {
                    "MASTER_URL": "https://master.example.com",
                    "WORKER_TOKEN": "secret-tok",
                    "MAX_PAGE_BYTES": "0",
                },
                clear=True,
            ),
            self.assertRaises(ValueError),
        ):
            WorkerNodeSettings.from_env()

    def test_node_priority_no_deadlock_ignores_disabled_and_allows_burst(self):
        import time

        from hentai_telegram.domain.errors import LeaseConflictError

        now = time.time()
        # Disabled zero-concurrency local node with higher priority must NOT block remote worker
        self.store.upsert_node(
            "local",
            name="Master",
            role="master",
            status="DISABLED",
            capabilities=("jmcomic", "exhentai", "ehentai", "nhentai"),
            concurrency_limit=0,
            active_tasks=0,
            last_heartbeat_at=now,
        )
        self.store.update_node_config("local", priority=50)
        low_node, _ = self.store.create_worker_node("low", capabilities=("jmcomic", "exhentai", "ehentai", "nhentai"))
        self.store.update_node_config(low_node["id"], priority=-10)
        self.store.record_node_heartbeat(low_node["id"], status="ONLINE")

        t1 = self.store.submit(Manga("jmcomic", "9001", "T1", chapters=(Chapter("c1", 1, "一"),)), 1001, 1001)
        claimed = self.store.claim_task(low_node["id"], dispatch_policy="affinity", affinity_grace_seconds=60.0)
        self.assertIsNotNone(claimed)
        self.assertEqual(claimed["id"], t1["id"])

        # Non-ASCII lease_token raises LeaseConflictError instead of TypeError
        with self.assertRaises(LeaseConflictError):
            self.store.verify_task_lease(t1["id"], low_node["id"], "非ASCII令牌")
        self.store.finish(t1["id"], "CANCELLED")

        # Specialized (prio=0) vs Full (prio=10): no mutual deadlock under affinity or strict
        spec, _ = self.store.create_worker_node("spec-ex", capabilities=("exhentai",))
        self.store.update_node_config(spec["id"], priority=0)
        self.store.record_node_heartbeat(spec["id"], status="ONLINE")
        full, _ = self.store.create_worker_node("full-hi", capabilities=("jmcomic", "exhentai", "ehentai", "nhentai"))
        self.store.update_node_config(full["id"], priority=10)
        self.store.record_node_heartbeat(full["id"], status="ONLINE")

        ex_t = self.store.submit(
            Manga("exhentai", "9002", "EX", chapters=(Chapter("https://exhentai.org/g/9002/abc/", 1, "全本"),)),
            1001,
            1001,
        )
        # Under strict, specialized node claims immediately even though full node has higher priority
        c_spec = self.store.claim_task(spec["id"], dispatch_policy="strict", affinity_grace_seconds=60.0)
        self.assertIsNotNone(c_spec)
        self.assertEqual(c_spec["id"], ex_t["id"])
        self.store.finish(ex_t["id"], "CANCELLED")

        # Under affinity, full (prio=10) claims immediately instead of yielding to spec (prio=0)
        ex_t2 = self.store.submit(
            Manga("exhentai", "9003", "EX2", chapters=(Chapter("https://exhentai.org/g/9003/abc/", 1, "全本"),)),
            1001,
            1001,
        )
        c_full = self.store.claim_task(full["id"], dispatch_policy="affinity", affinity_grace_seconds=60.0)
        self.assertIsNotNone(c_full)
        self.assertEqual(c_full["id"], ex_t2["id"])
        self.store.finish(ex_t2["id"], "CANCELLED")

    async def test_updater_host_trigger_clears_pending_notify_on_cancel_and_rejects_bad_status(self):
        from hentai_telegram.services.updater import SelfUpdater

        updater = SelfUpdater(self.store, data_dir=self.root, host_pickup_timeout=2.0, host_update_timeout=5.0)
        (self.root / ".host_updater_ready").write_text("", encoding="utf-8")

        async def cancel_sleep(_secs):
            raise asyncio.CancelledError

        with (
            patch("hentai_telegram.services.updater.asyncio.sleep", side_effect=cancel_sleep),
            self.assertRaises(asyncio.CancelledError),
        ):
            await updater._run_host_trigger_update(chat_id=1001, message_id=1, force=False, notify=AsyncMock())
        self.assertEqual(self.store.get_setting("pending_update_notify"), "")
        self.assertFalse((self.root / "update.request").exists())

        # Non-dict update.status written by host runner raises RuntimeError cleanly and clears pending notify
        async def write_bad_status(_secs):
            (self.root / "update.status").write_text("[]", encoding="utf-8")

        with (
            patch("hentai_telegram.services.updater.asyncio.sleep", side_effect=write_bad_status),
            self.assertRaisesRegex(RuntimeError, "格式无效"),
        ):
            await updater._run_host_trigger_update(chat_id=1001, message_id=1, force=False, notify=AsyncMock())
        self.assertEqual(self.store.get_setting("pending_update_notify"), "")


if __name__ == "__main__":
    unittest.main()
