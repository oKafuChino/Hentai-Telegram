import io
import json
import os
import tempfile
import unittest
from dataclasses import replace
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch
from urllib.parse import quote

from PIL import Image

from hentai_telegram.bot.app import AdminAuthorization
from hentai_telegram.bot.presentation import describe_task
from hentai_telegram.config import Settings
from hentai_telegram.db.store import Store
from hentai_telegram.domain.models import Chapter, Manga, Page
from hentai_telegram.integrations.telegraph import (
    TelegraphClient,
    TelegraphError,
    _format_chapter_page_title,
    warm_telegraph_preview,
)
from hentai_telegram.providers.command import CommandProvider
from hentai_telegram.runtime import instance_lock
from hentai_telegram.services.channel_push import ChannelPublisher, channel_post_link
from hentai_telegram.services.tasks import TaskService
from hentai_telegram.storage.cbz import staged_pages
from hentai_telegram.storage.s3 import S3StorageClient
from hentai_telegram.workers.queue import Worker


def sample_png() -> bytes:
    stream = io.BytesIO()
    Image.new("RGB", (10, 10), "white").save(stream, "PNG")
    return stream.getvalue()


class FakeProvider:
    def __init__(self):
        self.source = "jmcomic"

    async def get_manga(self, source_id):
        return Manga(
            source="jmcomic",
            source_id=source_id,
            title="测试漫画标题",
            authors=("作者A", "作者B"),
            chapters=(
                Chapter("c1", 1, "第一话", ()),
                Chapter("c2", 2, "第二话", ()),
            ),
            tags=("标签1", "标签2"),
        )

    async def get_pages(self, chapter_id):
        return (Page(1, f"jm:{chapter_id}:1"), Page(2, f"jm:{chapter_id}:2"))

    async def download(self, page, destination, max_bytes):
        destination.write_bytes(sample_png())


class TestHentaiTelegram(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.temp_dir = tempfile.TemporaryDirectory()
        self.root = Path(self.temp_dir.name)
        self.db_path = self.root / "test.db"
        self.store = Store(self.db_path)
        self.provider = FakeProvider()

        self.settings = Settings(
            telegram_bot_token="fake_bot_token",
            allowed_user_ids=frozenset({1001, 1002}),
            telegram_channel_id="-1009999999",
            database_url=f"sqlite+aiosqlite:///{self.db_path}",
            storage_root=str(self.root / "storage"),
            telegraph_publish_delay=0.0,
        )

        self.telegraph = TelegraphClient(
            api_url="https://api.telegra.ph",
            upload_url="https://telegra.ph/upload",
            access_token="fake_token",
            token_file=self.root / "telegraph_token.txt",
        )

        self.bot = MagicMock()
        self.bot.session = AsyncMock()
        self.publisher = ChannelPublisher(self.bot, self.settings.telegram_channel_id)

    async def asyncTearDown(self):
        self.store.close()
        self.temp_dir.cleanup()

    def test_channel_post_link(self):
        self.assertEqual(channel_post_link("-1001234567890", 42), "https://t.me/c/1234567890/42")
        self.assertEqual(channel_post_link("@my_channel", 99), "https://t.me/my_channel/99")

    def test_task_service_authorization(self):
        from hentai_telegram.services.users import UserService

        svc = TaskService(self.store, self.provider, allowed_user_ids=frozenset({1001}))
        with self.assertRaises(ValueError):
            svc.authorize(9999)
        with self.assertRaises(ValueError):
            svc.authorize(True)  # bool is subclass of int (True == 1)
        # Should not raise for authorized admin
        svc.authorize(1001)

        users = UserService(frozenset({1}))
        self.assertTrue(users.is_admin(1))
        self.assertFalse(users.is_admin(True))
        self.assertFalse(users.is_admin(9999))
        with self.assertRaises(ValueError):
            users.require_admin(9999)

    async def test_group_chats_and_non_admins_are_completely_blocked(self):
        from aiogram.types import CallbackQuery, Chat, Message, User

        middleware = AdminAuthorization(frozenset({1001}))
        handler = AsyncMock()
        admin = User(id=1001, is_bot=False, first_name="Admin")
        non_admin = User(id=9999, is_bot=False, first_name="Guest")
        bot_user = User(id=8888, is_bot=True, first_name="Bot")

        # 1. All group/supergroup/channel messages (even explicit downloads from admins) are ignored
        for chat_type in ("group", "supergroup", "channel"):
            for user in (admin, non_admin):
                for text in (
                    "12345",
                    "https://example.org/album/12345",
                    "/start",
                    "/jm 12345",
                    "/download 12345",
                    "/ex https://exhentai.org/g/1/abc/",
                    "/eh https://e-hentai.org/g/1/abc/",
                    "/nh 12345",
                    "/nhentai 12345",
                    "/logs",
                    "/status",
                    "/del 12345",
                    "/list",
                    "/delall",
                ):
                    with self.subTest(chat_type=chat_type, user_id=user.id, text=text):
                        msg = MagicMock(
                            spec=Message,
                            from_user=user,
                            sender_chat=None,
                            chat=SimpleNamespace(type=chat_type),
                            text=text,
                            answer=AsyncMock(),
                        )
                        await middleware(handler, msg, {})
                        handler.assert_not_awaited()
                        msg.answer.assert_not_awaited()

        # 2. All group/supergroup callback queries are ignored (no alert, no handler)
        for chat_type in ("group", "supergroup"):
            for user in (admin, non_admin):
                with self.subTest(chat_type=chat_type, user_id=user.id):
                    cb = MagicMock(
                        spec=CallbackQuery,
                        from_user=user,
                        data="cancel:task1",
                        message=SimpleNamespace(chat=SimpleNamespace(type=chat_type)),
                        answer=AsyncMock(),
                    )
                    await middleware(handler, cb, {})
                    handler.assert_not_awaited()
                    cb.answer.assert_not_awaited()

        # 3. Non-admin in private chat is blocked with rejection notice; bots & sender_chat ignored
        priv_non_admin_msg = MagicMock(
            spec=Message,
            from_user=non_admin,
            sender_chat=None,
            chat=SimpleNamespace(type="private"),
            text="/jm 12345",
            answer=AsyncMock(),
        )
        await middleware(handler, priv_non_admin_msg, {})
        handler.assert_not_awaited()
        priv_non_admin_msg.answer.assert_awaited_once()
        self.assertIn("仅管理员可用", priv_non_admin_msg.answer.call_args.args[0])

        priv_non_admin_cb = MagicMock(
            spec=CallbackQuery,
            from_user=non_admin,
            data="cancel:task1",
            message=SimpleNamespace(chat=SimpleNamespace(type="private")),
            answer=AsyncMock(),
        )
        await middleware(handler, priv_non_admin_cb, {})
        handler.assert_not_awaited()
        priv_non_admin_cb.answer.assert_awaited_once_with("⚠️ 仅管理员可用", show_alert=True)

        # Empty allowlist fails closed even for former admin ID
        empty_middleware = AdminAuthorization(frozenset())
        priv_admin_msg = MagicMock(
            spec=Message,
            from_user=admin,
            sender_chat=None,
            chat=SimpleNamespace(type="private"),
            text="/logs",
            answer=AsyncMock(),
        )
        await empty_middleware(handler, priv_admin_msg, {})
        handler.assert_not_awaited()
        priv_admin_msg.answer.assert_awaited_once()

        # Bot users and sender_chat identities are ignored
        bot_msg = MagicMock(
            spec=Message,
            from_user=bot_user,
            sender_chat=None,
            chat=SimpleNamespace(type="private"),
            text="/logs",
            answer=AsyncMock(),
        )
        await middleware(handler, bot_msg, {})
        handler.assert_not_awaited()

        sender_chat_msg = MagicMock(
            spec=Message,
            from_user=admin,
            sender_chat=Chat(id=-1001, type="channel", title="Chan"),
            chat=SimpleNamespace(type="private"),
            text="/logs",
            answer=AsyncMock(),
        )
        await middleware(handler, sender_chat_msg, {})
        handler.assert_not_awaited()

        # 4. Admin in private chat succeeds
        await middleware(handler, priv_admin_msg, {})
        handler.assert_awaited_once()

    def test_provider_child_keeps_provider_settings_without_service_credentials(self):
        provider = CommandProvider('["provider"]')
        provider_inputs = {"JM_API_DOMAINS": "example.org", "HTTP_PROXY": "http://example.org"}
        service_inputs = dict.fromkeys((
            "TELEGRAM_BOT_TOKEN", "TG_BOT_TOKEN", "TELEGRAPH_ACCESS_TOKEN", "CATBOX_USERHASH",
            "S3_SECRET_ACCESS_KEY", "R2_ACCESS_KEY_ID", "b2_application_key", "AWS_SESSION_TOKEN",
        ), "dummy")
        with patch.dict(os.environ, provider_inputs | service_inputs, clear=True):
            self.assertEqual(provider.child_environment(), provider_inputs)

    async def test_task_service_submission_and_deduplication(self):
        svc = TaskService(self.store, self.provider, allowed_user_ids=frozenset({1001}))
        task = await svc.download("12345", 1001, 1001, message_id=10)
        self.assertEqual(task["status"], "QUEUED")
        self.assertEqual(task["user_id"], 1001)

        # Duplicate active submission should be rejected
        with self.assertRaises(ValueError):
            await svc.download("12345", 1001, 1001)

    async def test_worker_full_pipeline(self):
        svc = TaskService(self.store, self.provider, allowed_user_ids=frozenset({1001}))
        task = await svc.download("55555", 1001, 1001, message_id=20)

        self.telegraph.upload_image = AsyncMock(return_value="https://telegra.ph/file/mock_img.jpg")
        session = MagicMock()
        response = AsyncMock(status=200)
        response.json.side_effect = [
            {"ok": True, "result": {"path": "chapter-1", "url": "https://telegra.ph/chapter-1"}},
            {"ok": True, "result": {"path": "chapter-1", "url": "https://telegra.ph/chapter-1"}},
            {"ok": True, "result": {"path": "chapter-2", "url": "https://telegra.ph/chapter-2"}},
            {"ok": True, "result": {"path": "chapter-2", "url": "https://telegra.ph/chapter-2"}},
            {"ok": True, "result": {"path": "index-page", "url": "https://telegra.ph/index-page"}},
            {"ok": True, "result": {"path": "index-page", "url": "https://telegra.ph/index-page"}},
        ]
        session.post.return_value.__aenter__.return_value = response

        # Mock ChannelPublisher publish
        self.publisher.publish = AsyncMock(return_value=777)

        worker = Worker(self.store, self.provider, self.telegraph, self.publisher, self.settings)

        # Run worker once to process the queued task
        with patch("hentai_telegram.workers.queue.aiohttp.ClientSession") as client_session:
            client_session.return_value.__aenter__.return_value = session
            processed = await worker.run_once()
        self.assertTrue(processed)

        # Verify task is completed
        finished_task = self.store.get(task["id"])
        self.assertEqual(finished_task["status"], "COMPLETED")
        self.assertEqual(finished_task["channel_message_id"], 777)

        # Verify chapters have telegraph urls
        chapters = self.store.chapters(finished_task["manga_id"])
        self.assertEqual(len(chapters), 2)
        self.assertEqual(chapters[0]["telegraph_url"], "https://telegra.ph/chapter-1")
        self.assertEqual(chapters[1]["telegraph_url"], "https://telegra.ph/chapter-2")

        import uuid as _uuid

        calls = session.post.call_args_list
        self.assertEqual(len(calls), 6)
        expected_titles = ["测试漫画标题 - 第1话 第一话", "测试漫画标题 - 第2话 第二话", "测试漫画标题 - 目录"]
        for idx, expected_title in enumerate(expected_titles):
            create_call = calls[idx * 2]
            edit_call = calls[idx * 2 + 1]
            self.assertTrue(create_call.args[0].endswith("/createPage"))
            _uuid.UUID(create_call.kwargs["data"]["title"])
            self.assertTrue(edit_call.args[0].endswith("/editPage"))
            self.assertEqual(edit_call.kwargs["data"]["title"], expected_title)
        session.get.assert_not_called()

        # Verify publisher was called
        self.publisher.publish.assert_awaited_once()
        self.assertEqual(
            self.publisher.publish.call_args.kwargs["manga"].index_url,
            "https://telegra.ph/index-page",
        )

    async def test_worker_cancellation(self):
        svc = TaskService(self.store, self.provider, allowed_user_ids=frozenset({1001}))
        task = await svc.download("66666", 1001, 1001)

        # Request cancellation
        svc.cancel(task["id"], 1001)

        worker = Worker(self.store, self.provider, self.telegraph, self.publisher, self.settings)
        await worker.run_once()

        cancelled_task = self.store.get(task["id"])
        self.assertEqual(cancelled_task["status"], "CANCELLED")

    def test_instance_lock_success(self):
        lock_path = Path(self.temp_dir.name) / "test.lock"
        with instance_lock(lock_path):
            self.assertTrue(lock_path.exists())

    def test_instance_lock_permission_error(self):
        lock_path = Path(self.temp_dir.name) / "perm.lock"
        with (
            patch.object(Path, "open", side_effect=PermissionError("Mock denied")),
            self.assertRaises(PermissionError) as ctx,
            instance_lock(lock_path),
        ):
            self.assertIn("权限不足", str(ctx.exception))

    async def test_telegraph_token_is_saved_and_reused(self):
        path = self.root / "telegraph_token.txt"
        session = MagicMock()
        response = session.post.return_value.__aenter__.return_value
        response.json = AsyncMock(return_value={"ok": True, "result": {"access_token": "test-token"}})
        self.assertEqual(await TelegraphClient(token_file=path).ensure_token(session), "test-token")
        self.assertEqual(path.read_text(encoding="utf-8"), "test-token")
        if os.name == "posix":
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
            path.chmod(0o644)

        self.assertEqual(await TelegraphClient(token_file=path).ensure_token(session), "test-token")
        if os.name == "posix":
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        session.post.assert_called_once()

    async def test_telegraph_upload_catbox(self):
        img = Path(self.temp_dir.name) / "sample.png"
        img.write_bytes(sample_png())

        client = TelegraphClient(upload_url="https://catbox.moe/user/api.php")
        mock_resp = AsyncMock()
        mock_resp.status = 200
        mock_resp.text.return_value = "https://files.catbox.moe/dummy.png\n"

        session = MagicMock()
        session.post.return_value.__aenter__.return_value = mock_resp

        result = await client.upload_image(session, img)
        self.assertEqual(result, "https://files.catbox.moe/dummy.png")

    async def test_telegraph_upload_proxy_format(self):
        img = Path(self.temp_dir.name) / "sample.png"
        img.write_bytes(sample_png())

        client = TelegraphClient(upload_url="https://custom.proxy.dev/upload")
        mock_resp = AsyncMock()
        mock_resp.status = 200
        mock_resp.json.return_value = [{"src": "/file/test.png"}]

        session = MagicMock()
        session.post.return_value.__aenter__.return_value = mock_resp

        result = await client.upload_image(session, img)
        self.assertEqual(result, "https://custom.proxy.dev/file/test.png")

    async def test_telegraph_auto_redirect_dead_url(self):
        img = Path(self.temp_dir.name) / "sample.png"
        img.write_bytes(sample_png())

        # Old dead upload_url: https://telegra.ph/upload should route to catbox
        client = TelegraphClient(upload_url="https://telegra.ph/upload")
        mock_resp = AsyncMock()
        mock_resp.status = 200
        mock_resp.text.return_value = "https://files.catbox.moe/from_redirect.png\n"

        session = MagicMock()
        session.post.return_value.__aenter__.return_value = mock_resp

        result = await client.upload_image(session, img)
        self.assertEqual(result, "https://files.catbox.moe/from_redirect.png")
        # Ensure post called the catbox endpoint
        call_args = session.post.call_args
        self.assertEqual(call_args[0][0], "https://catbox.moe/user/api.php")

    def test_describe_task_escapes_html(self):
        task = {
            "id": "abc12345",
            "snapshot": json.dumps({"title": "<Script>Alert('XSS')</Script> & Test", "source_id": "123"}),
            "status": "DOWNLOADING",
            "progress": "Downloading <page 1>",
            "error": "Error: <forbidden>",
            "channel_message_id": None,
        }
        rendered = describe_task(task)
        self.assertNotIn("<Script>", rendered)
        self.assertIn("&lt;Script&gt;", rendered)
        self.assertIn("&amp; Test", rendered)
        self.assertIn("&lt;page 1&gt;", rendered)
        self.assertIn("&lt;forbidden&gt;", rendered)

    async def test_resubmit_force_flag(self):
        svc = TaskService(self.store, self.provider, allowed_user_ids=frozenset({1001}))
        task1 = await svc.download("12345", 1001, 1001)
        self.store.finish(task1["id"], "COMPLETED")

        # Without force, should raise ValueError suggesting force
        with self.assertRaises(ValueError) as ctx:
            await svc.download("12345", 1001, 1001, force=False)
        self.assertIn("force", str(ctx.exception))

        # With force=True, should succeed
        task2 = await svc.download("12345", 1001, 1001, force=True)
        self.assertNotEqual(task1["id"], task2["id"])
        self.assertEqual(task2["status"], "QUEUED")

    async def test_channel_publisher_instant_view(self):
        bot = AsyncMock()
        mock_msg = MagicMock()
        mock_msg.message_id = 888
        bot.send_message.return_value = mock_msg

        publisher = ChannelPublisher(bot, "-1001234567890")
        manga = Manga("jmcomic", "12345", "测试漫画")
        chapters = [{"ordinal": 1, "title": "第1话", "telegraph_url": "https://telegra.ph/manga-1"}]

        msg_id = await publisher.publish(manga, chapters)
        self.assertEqual(msg_id, 888)
        bot.send_message.assert_called_once()
        _, kwargs = bot.send_message.call_args
        self.assertEqual(kwargs["chat_id"], -1001234567890)
        preview_opt = kwargs["link_preview_options"]
        self.assertEqual(preview_opt.url, "https://telegra.ph/manga-1")
        self.assertTrue(preview_opt.prefer_large_media)
        self.assertTrue(preview_opt.show_above_text)
        caption_text = kwargs["text"]
        source_line = '📖 来源:<a href="https://18comic.vip/album/12345/">JMComic</a>'
        self.assertIn(source_line, caption_text)
        self.assertIn("📝 作者：", caption_text)
        self.assertIn("🆔 漫画 ID：<code>JM12345</code>", caption_text)
        self.assertNotIn("即时阅读", caption_text)
        self.assertNotIn("Telegraph 全文阅读", caption_text)
        self.assertNotIn("在线阅读（Telegraph）", caption_text)
        self.assertNotIn("点击在线阅读全文", caption_text)
        self.assertIsNone(kwargs.get("reply_markup"))
        self.assertTrue(caption_text.index("🆔 漫画 ID：") < caption_text.index(source_line))

    async def test_channel_publisher_links_gallery_sources(self):
        bot = AsyncMock()
        publisher = ChannelPublisher(bot, "@test_channel")
        for source, label, url in (
            ("ehentai", "E-Hentai", "https://e-hentai.org/g/12345/0123456789/"),
            ("exhentai", "ExHentai", "https://exhentai.org/g/12345/0123456789/"),
            ("nhentai", "nHentai", "https://nhentai.net/g/12345/"),
        ):
            with self.subTest(source=source):
                manga = Manga(source, "12345", "测试漫画", chapters=(Chapter(url, 1, "全本"),))
                await publisher.publish(manga, [])
                kwargs = bot.send_message.call_args.kwargs
                self.assertIn(f'📖 来源:<a href="{url}">{label}</a>', kwargs["text"])
                self.assertTrue(kwargs["link_preview_options"].is_disabled)

    async def test_channel_publisher_keeps_source_link_with_long_metadata(self):
        bot = AsyncMock()
        publisher = ChannelPublisher(bot, "@test_channel")
        manga = Manga("jmcomic", "JM12345", "测试漫画", tags=("&" * 200,))
        await publisher.publish(manga, [])
        caption = bot.send_message.call_args.kwargs["text"]
        self.assertIn('📖 来源:<a href="https://18comic.vip/album/12345/">JMComic</a>', caption)

    async def test_channel_publisher_prefixes_each_tag_with_hash(self):
        bot = AsyncMock()
        publisher = ChannelPublisher(bot, "@test_channel")

        manga = Manga(
            "jmcomic",
            "12345",
            "测试漫画",
            tags=("同人", "#全彩", "full color", " ", "#", "全彩", "A&B"),
        )
        await publisher.publish(manga, [])
        caption = bot.send_message.call_args.kwargs["text"]
        self.assertIn("🏷 标签：#同人 #全彩 #full_color #A&amp;B", caption)

        # Empty / punctuation-only tags fall back to default without #
        bot.reset_mock()
        empty_manga = Manga("jmcomic", "12345", "测试漫画", tags=("", "  ", "#"))
        await publisher.publish(empty_manga, [])
        empty_caption = bot.send_message.call_args.kwargs["text"]
        self.assertIn("🏷 标签：无", empty_caption)

        # More than 15 tags or very long tag lists stay bounded cleanly on whole-tag boundaries
        bot.reset_mock()
        many_tags = tuple(f"tag{i}" for i in range(20))
        many_manga = Manga("jmcomic", "12345", "测试漫画", tags=many_tags)
        await publisher.publish(many_manga, [])
        many_caption = bot.send_message.call_args.kwargs["text"]
        self.assertIn("#tag0", many_caption)
        self.assertIn("#tag14", many_caption)
        self.assertNotIn("#tag15", many_caption)

    def test_task_service_authorize_fails_closed(self):
        # Empty whitelist fails closed
        svc_empty = TaskService(self.store, self.provider, allowed_user_ids=frozenset())
        with self.assertRaises(ValueError) as ctx:
            svc_empty.authorize(1001)
        self.assertIn("仅管理员可用", str(ctx.exception))

        # None whitelist fails closed
        svc_none = TaskService(self.store, self.provider, allowed_user_ids=None)
        with self.assertRaises(ValueError) as ctx:
            svc_none.authorize(1001)
        self.assertIn("仅管理员可用", str(ctx.exception))

    async def test_task_service_delete_unauthorized(self):
        svc = TaskService(self.store, self.provider, allowed_user_ids=frozenset({1001}))
        with self.assertRaises(ValueError) as ctx:
            await svc.delete("12345", 9999)
        self.assertIn("仅管理员可用", str(ctx.exception))

    async def test_task_service_delete_invalid_reference(self):
        svc = TaskService(self.store, self.provider, allowed_user_ids=frozenset({1001}))
        with self.assertRaises(ValueError) as ctx:
            await svc.delete("invalid_ref_without_id", 1001)
        self.assertIn("只支持数字漫画 ID", str(ctx.exception))

    async def test_task_service_delete_full_flow(self):
        svc = TaskService(self.store, self.provider, allowed_user_ids=frozenset({1001}))
        manga = await self.provider.get_manga("12345")
        self.provider.get_manga = AsyncMock(return_value=replace(
            manga, tags=("https://telegra.ph/unrelated-page",),
        ))
        task = await svc.download("12345", 1001, 1001)

        # Set task channel_message_id in db
        self.store.update(task["id"], channel_message_id=666)
        self.store.finish(task["id"], "COMPLETED")

        # Update chapter telegraph_url and manga index_url
        manga_row = self.store.get_manga("jmcomic", "12345")
        self.store.update_manga(manga_row["id"], index_url="https://telegra.ph/index-12345")
        chapters = self.store.chapters(manga_row["id"])
        self.store.update_chapter(chapters[0]["id"], telegraph_url="https://telegra.ph/ch-1")
        self.store.update_chapter(chapters[1]["id"], telegraph_url="https://telegra.ph/ch-2")

        # Create dummy staging folder
        storage_root = self.root / "storage"
        task_staging = storage_root / "staging" / f"task_{task['id']}"
        task_staging.mkdir(parents=True, exist_ok=True)
        (task_staging / "dummy.png").write_bytes(b"data")
        current_staging = storage_root / "staging" / task["id"]
        current_staging.mkdir()
        unrelated_cache = storage_root / "Test _JM123456"
        unrelated_cache.mkdir()

        # Mock bot, s3_client, telegraph
        mock_bot = AsyncMock()
        mock_s3 = MagicMock()
        mock_s3.is_configured.return_value = True
        mock_s3.delete_manga_objects = AsyncMock(return_value=12)
        mock_s3.upload_json = AsyncMock(return_value="https://r2.test/backup.json")
        mock_telegraph = AsyncMock()
        mock_telegraph.delete_pages = AsyncMock(return_value=3)

        res = await svc.delete(
            reference="12345",
            user_id=1001,
            bot=mock_bot,
            channel_id="-1009999999",
            s3_client=mock_s3,
            storage_root=storage_root,
            telegraph_client=mock_telegraph,
        )

        self.assertEqual(res["source_id"], "12345")
        self.assertEqual(res["title"], "测试漫画标题")
        self.assertTrue(res["found_in_db"])
        self.assertEqual(res["deleted_channel_msgs"], 1)
        self.assertEqual(res["deleted_telegraph_count"], 3)
        self.assertEqual(res["deleted_r2_count"], 12)
        self.assertEqual(res["deleted_tasks"], 1)
        self.assertEqual(res["deleted_chapters"], 2)
        self.assertEqual(res["deleted_local_files"], 2)

        mock_bot.delete_message.assert_called_once_with(chat_id=-1009999999, message_id=666)
        mock_s3.delete_manga_objects.assert_called_once_with("12345")
        mock_telegraph.delete_pages.assert_awaited_once_with([
            "https://telegra.ph/index-12345", "https://telegra.ph/ch-1", "https://telegra.ph/ch-2",
        ])
        self.assertFalse(task_staging.exists())
        self.assertFalse(current_staging.exists())
        self.assertTrue(unrelated_cache.exists())
        self.assertIsNone(self.store.get_manga("jmcomic", "12345"))

    async def test_task_service_refuses_to_delete_active_manga(self):
        svc = TaskService(self.store, self.provider, allowed_user_ids=frozenset({1001}))
        task = await svc.download("12345", 1001, 1001)
        bot = AsyncMock()
        with self.assertRaisesRegex(ValueError, "未结束的任务"):
            await svc.delete("12345", 1001, bot=bot, channel_id="-1009999999")
        bot.delete_message.assert_not_awaited()
        self.assertEqual(self.store.get(task["id"])["status"], "QUEUED")

    async def test_task_service_blocks_submission_and_retry_during_manga_deletion(self):
        svc = TaskService(self.store, self.provider, allowed_user_ids=frozenset({1001}))
        task = await svc.download("12345", 1001, 1001)
        self.store.finish(task["id"], "FAILED")
        self.store.update_manga(task["manga_id"], index_url="https://telegra.ph/recorded-page")

        async def delete_pages(_):
            with self.assertRaisesRegex(ValueError, "正在删除"):
                await svc.download("12345", 1001, 1001, force=True)
            with self.assertRaisesRegex(ValueError, "正在删除"):
                svc.retry(task["id"], 1001)
            return 1

        telegraph = SimpleNamespace(delete_pages=AsyncMock(side_effect=delete_pages))
        await svc.delete("12345", 1001, telegraph_client=telegraph)
        telegraph.delete_pages.assert_awaited_once()
        self.assertEqual((await svc.download("12345", 1001, 1001))["status"], "QUEUED")

    async def test_task_service_delete_channel_delete_exception_handled(self):
        svc = TaskService(self.store, self.provider, allowed_user_ids=frozenset({1001}))
        task = await svc.download("77777", 1001, 1001)
        self.store.update(task["id"], channel_message_id=999)
        self.store.finish(task["id"], "COMPLETED")

        mock_bot = AsyncMock()
        mock_bot.delete_message.side_effect = Exception("Message already deleted")

        res = await svc.delete(
            reference="JM77777",
            user_id=1001,
            bot=mock_bot,
            channel_id=-1009999999,
        )
        self.assertEqual(res["deleted_channel_msgs"], 0)
        self.assertEqual(res["failed_channel_msgs"], 1)
        self.assertEqual(res["deleted_tasks"], 1)
        self.assertIsNone(self.store.get_manga("jmcomic", "77777"))

    async def test_task_service_delete_handles_cant_delete_not_found_and_duplicate_msg_ids(self):
        svc = TaskService(self.store, self.provider, allowed_user_ids=frozenset({1001}))

        # 1. Bad Request: message can't be deleted + missing can_delete_messages permission
        t1 = await svc.download("88881", 1001, 1001)
        self.store.update(t1["id"], channel_message_id=61)
        self.store.finish(t1["id"], "COMPLETED")
        t2 = await svc.download("88881", 1001, 1001, force=True)
        self.store.update(t2["id"], channel_message_id=61)
        self.store.finish(t2["id"], "COMPLETED")

        bot = AsyncMock()
        bot.delete_message.side_effect = Exception("Telegram server says - Bad Request: message can't be deleted")
        bot.get_me.return_value = MagicMock(id=42)
        bot.get_chat_member.return_value = MagicMock(
            status="administrator", can_post_messages=True, can_delete_messages=False
        )

        res = await svc.delete(reference="88881", user_id=1001, bot=bot, channel_id="@loliovo")
        bot.delete_message.assert_awaited_once_with(chat_id="@loliovo", message_id=61)
        self.assertEqual(res["deleted_channel_msgs"], 0)
        self.assertEqual(res["failed_channel_msgs"], 1)
        self.assertIn("can_delete_messages", res["channel_delete_reason"])

        # 2. Bad Request: message to delete not found -> treated cleanly as already gone
        t3 = await svc.download("88882", 1001, 1001)
        self.store.update(t3["id"], channel_message_id=73)
        self.store.finish(t3["id"], "COMPLETED")
        bot_gone = AsyncMock()
        bot_gone.delete_message.side_effect = Exception("Telegram server says - Bad Request: message to delete not found")
        res_gone = await svc.delete(reference="88882", user_id=1001, bot=bot_gone, channel_id="@loliovo")
        self.assertEqual(res_gone["deleted_channel_msgs"], 0)
        self.assertEqual(res_gone["failed_channel_msgs"], 0)
        self.assertIsNone(res_gone["channel_delete_reason"])

    async def test_channel_publisher_verify_channel_reports_delete_permission(self):
        bot = AsyncMock()
        bot.get_chat.return_value = MagicMock(id=-100123, type="channel", title="Ch", username="ch")
        bot.get_me.return_value = MagicMock(id=9)
        bot.get_chat_member.return_value = MagicMock(
            status="administrator", can_post_messages=True, can_delete_messages=False
        )
        info = await ChannelPublisher(bot, "-100123").verify_channel()
        self.assertFalse(info["can_delete_messages"])
        bot.get_chat_member.return_value = MagicMock(
            status="administrator", can_post_messages=True, can_delete_messages=True
        )
        info2 = await ChannelPublisher(bot, "-100123").verify_channel()
        self.assertTrue(info2["can_delete_messages"])

    async def test_task_service_delete_direct_telegraph_url(self):
        svc = TaskService(self.store, self.provider, allowed_user_ids=frozenset({1001}))
        mock_telegraph = AsyncMock()
        mock_telegraph.delete_page = AsyncMock(return_value=True)

        res = await svc.delete(
            reference="https://telegra.ph/my-manga-page",
            user_id=1001,
            telegraph_client=mock_telegraph,
        )
        self.assertEqual(res["source_id"], "Telegraph")
        self.assertEqual(res["deleted_telegraph_count"], 1)
        mock_telegraph.delete_page.assert_called_once_with("https://telegra.ph/my-manga-page")

    async def test_task_service_delete_requires_exact_telegraph_host(self):
        svc = TaskService(self.store, self.provider, allowed_user_ids=frozenset({1001}))
        telegraph = AsyncMock()
        with self.assertRaises(ValueError):
            await svc.delete("https://example.org/telegra.ph/unrelated", 1001, telegraph_client=telegraph)
        telegraph.delete_page.assert_not_awaited()

    async def test_telegraph_client_delete_page(self):
        client = TelegraphClient(access_token="test_token")
        mock_resp = AsyncMock()
        mock_resp.status = 200
        mock_resp.json.return_value = {"ok": True, "result": {"path": "test-page"}}

        mock_session = MagicMock()
        mock_session.post.return_value.__aenter__.return_value = mock_resp

        success = await client.delete_page("https://telegra.ph/test-page", session=mock_session)
        self.assertTrue(success)

        # Ensure post called editPage
        call_args = mock_session.post.call_args
        self.assertIn("/editPage", call_args[0][0])
        payload = call_args[1]["data"]
        self.assertEqual(payload["path"], "test-page")
        self.assertEqual(payload["title"], "已删除")

    async def test_telegraph_client_creates_page_with_uuid_then_final_title(self):
        import uuid as _uuid

        client = TelegraphClient(access_token="test_token")
        mock_resp = AsyncMock()
        mock_resp.status = 200
        mock_resp.json.return_value = {
            "ok": True,
            "result": {
                "path": "uuid-slug-11-15",
                "url": "https://telegra.ph/uuid-slug-11-15",
            },
        }

        mock_session = MagicMock()
        mock_session.post.return_value.__aenter__.return_value = mock_resp

        content = [{"tag": "p", "children": ["测试正文"]}]
        url = await client.create_page(
            session=mock_session,
            title="实际漫画 & 原标题",
            content=content,
        )

        self.assertEqual(url, "https://telegra.ph/uuid-slug-11-15")
        self.assertEqual(mock_session.post.call_count, 2)
        mock_session.get.assert_not_called()
        create_args, create_kwargs = mock_session.post.call_args_list[0]
        edit_args, edit_kwargs = mock_session.post.call_args_list[1]
        self.assertTrue(create_args[0].endswith("/createPage"))
        temp_uuid = create_kwargs["data"]["title"]
        self.assertEqual(str(_uuid.UUID(temp_uuid)), temp_uuid)
        self.assertEqual(json.loads(create_kwargs["data"]["content"]), content)
        self.assertTrue(edit_args[0].endswith("/editPage"))
        self.assertEqual(edit_kwargs["data"]["path"], "uuid-slug-11-15")
        self.assertEqual(edit_kwargs["data"]["title"], "实际漫画 & 原标题")
        self.assertEqual(json.loads(edit_kwargs["data"]["content"]), content)

    async def test_create_page_surfaces_telegraph_api_error(self):
        client = TelegraphClient(access_token="test_token")
        create_resp = AsyncMock(status=200)
        create_resp.json.return_value = {"ok": False, "error": "CONTENT_TOO_BIG"}
        session = MagicMock()
        session.post.return_value.__aenter__.return_value = create_resp

        with self.assertRaisesRegex(TelegraphError, "CONTENT_TOO_BIG"):
            await client.create_page(session, "新标题", [])

        session.get.assert_not_called()

    def test_staged_pages_supports_jpeg(self):
        staging = Path(self.temp_dir.name) / "test_staged"
        staging.mkdir(parents=True, exist_ok=True)
        jpeg_file = staging / "000001.jpeg"
        jpeg_file.write_bytes(b"dummy")
        pages = staged_pages(staging, 1)
        self.assertEqual(len(pages), 1)
        self.assertEqual(pages[0], jpeg_file)

    def test_s3_storage_delete_sanitizes_id(self):
        s3 = S3StorageClient(
            endpoint_url="https://r2.example.com",
            bucket_name="test-bucket",
            access_key_id="test-key",
            secret_access_key="test-secret",
        )
        # Empty or traversal ids should be rejected immediately with 0 deletions
        self.assertEqual(s3.delete_manga_objects_sync(""), 0)
        self.assertEqual(s3.delete_manga_objects_sync("../"), 0)
        self.assertEqual(s3.delete_manga_objects_sync("manga/*"), 0)

    async def test_create_chapter_page_pure_images(self):
        client = TelegraphClient(access_token="test_token")
        with patch.object(client, "create_page", return_value="https://telegra.ph/sample") as mock_cp:
            mock_session = AsyncMock()
            url = await client.create_chapter_page(
                mock_session,
                manga_title="测试标题",
                chapter_title="第1话",
                ordinal=1,
                image_urls=["https://img.example.com/1.webp", "https://img.example.com/2.webp"],
                channel_url="https://t.me/test_ch",
            )
            self.assertEqual(url, "https://telegra.ph/sample")
            mock_cp.assert_called_once()
            call_args = mock_cp.call_args
            passed_nodes = call_args[0][2]
            # Pure gallery figures only, without footer text or channel promos
            self.assertEqual(len(passed_nodes), 2)
            for node in passed_nodes:
                self.assertEqual(node["tag"], "figure")
                self.assertEqual(node["children"][0]["tag"], "img")
            self.assertNotIn("共", json.dumps(passed_nodes, ensure_ascii=False))
            self.assertNotIn("test_ch", json.dumps(passed_nodes))

        # Duplicated long manga/chapter titles are deduplicated and bounded cleanly
        with patch.object(client, "create_page", return_value="https://telegra.ph/short") as mock_cp2:
            long_title = "伊奈洛 [欶瀾漢化組] (C105) [Horizontal World] 伊ナ落 (ブルーアーカイブ) [中國翻譯] [DL版]"
            await client.create_chapter_page(
                AsyncMock(),
                manga_title=long_title,
                chapter_title=long_title,
                ordinal=1,
                image_urls=["https://img.example.com/1.jpg"],
            )
            created_title = mock_cp2.call_args[0][1]
            self.assertLessEqual(len(created_title), 64)
            self.assertTrue(created_title.endswith("- 第1话"))
            self.assertEqual(created_title.count("伊奈洛"), 1)

    async def test_create_chapter_page_paginates_large_chapters(self):
        client = TelegraphClient(access_token="test_token", max_images_per_page=2)
        mock_session = AsyncMock()
        with (
            patch.object(
                client,
                "create_page",
                side_effect=["https://telegra.ph/part-1", "https://telegra.ph/part-2"],
            ) as mock_cp,
            patch.object(client, "edit_page", return_value=True) as mock_ep,
            patch("hentai_telegram.integrations.telegraph.asyncio.sleep", new_callable=AsyncMock),
        ):
            url = await client.create_chapter_page(
                mock_session,
                manga_title="长篇漫画",
                chapter_title="第1话",
                ordinal=1,
                image_urls=[
                    "https://img.example.com/1.jpg",
                    "https://img.example.com/2.jpg",
                    "https://img.example.com/3.jpg",
                ],
            )
        self.assertEqual(url, "https://telegra.ph/part-1")
        self.assertEqual(mock_cp.call_count, 2)
        self.assertEqual(mock_ep.call_count, 2)
        # Part 1 keeps the first image figure at index 0 (nav bar at bottom only)
        part1_nodes = mock_ep.call_args_list[0].kwargs["content"]
        self.assertEqual(part1_nodes[0]["tag"], "figure")
        self.assertEqual(part1_nodes[-1]["tag"], "p")
        self.assertEqual(part1_nodes[-1]["children"][0]["attrs"]["href"], "https://telegra.ph/part-2")
        # Part 2 has nav bars at both top and bottom pointing back to Part 1
        part2_nodes = mock_ep.call_args_list[1].kwargs["content"]
        self.assertEqual(part2_nodes[0]["tag"], "p")
        self.assertEqual(part2_nodes[0]["children"][0]["attrs"]["href"], "https://telegra.ph/part-1")

    async def test_warm_telegraph_preview_checks_page_and_cover(self):
        page_resp = AsyncMock(status=200)
        page_resp.text.return_value = (
            '<html><head><meta property="og:image" content="https://img.example.com/cover.jpg"></head></html>'
        )
        cover_resp = AsyncMock(status=200, headers={"Content-Type": "image/jpeg"})
        cover_resp.read.return_value = b"\xff\xd8\xff\xd9"

        session = MagicMock()
        session.get.return_value.__aenter__.side_effect = [page_resp, cover_resp]
        self.assertTrue(await warm_telegraph_preview(session, "https://telegra.ph/sample-page", retry_delay=0))
        self.assertEqual(session.get.call_count, 2)
        self.assertEqual(
            session.get.call_args_list[0].kwargs["headers"]["User-Agent"],
            "TelegramBot (like TwitterBot)",
        )
        self.assertEqual(session.get.call_args_list[1].args[0], "https://img.example.com/cover.jpg")

    async def test_warm_telegraph_preview_warms_all_page_images(self):
        page_resp = AsyncMock(status=200)
        page_resp.text.return_value = (
            '<html><head><meta property="og:image" content="https://img.example.com/0001.jpg"></head>'
            '<body><figure><img src="https://img.example.com/0001.jpg"></figure>'
            '<figure><img src="https://img.example.com/0002.webp"></figure>'
            '<figure><img src="https://img.example.com/0003.webp"></figure></body></html>'
        )
        ok_jpg = AsyncMock(status=200, headers={"Content-Type": "image/jpeg"})
        ok_jpg.read.return_value = b"\xff\xd8"
        ok_webp_1 = AsyncMock(status=200, headers={"Content-Type": "image/webp"})
        ok_webp_1.read.return_value = b"RIFF"
        ok_webp_2 = AsyncMock(status=200, headers={"Content-Type": "image/webp"})
        ok_webp_2.read.return_value = b"RIFF"

        session = MagicMock()
        session.get.return_value.__aenter__.side_effect = [page_resp, ok_jpg, ok_webp_1, ok_webp_2]
        self.assertTrue(await warm_telegraph_preview(session, "https://telegra.ph/sample-page", retry_delay=0))
        fetched = [c.args[0] for c in session.get.call_args_list]
        self.assertEqual(
            fetched,
            [
                "https://telegra.ph/sample-page",
                "https://img.example.com/0001.jpg",
                "https://img.example.com/0002.webp",
                "https://img.example.com/0003.webp",
            ],
        )

        # Returns False if an inner image fails HTTP health check
        bad_webp = AsyncMock(status=403, headers={"Content-Type": "text/html"})
        bad_webp.read.return_value = b"blocked"
        session_bad = MagicMock()
        session_bad.get.return_value.__aenter__.side_effect = [page_resp, ok_jpg, bad_webp, ok_webp_2]
        self.assertFalse(await warm_telegraph_preview(session_bad, "https://telegra.ph/sample-page", retry_delay=0))

    async def test_channel_publisher_prewarms_http_and_private_chat(self):
        bot = AsyncMock()
        prewarm_msg = MagicMock(message_id=101)
        channel_msg = MagicMock(message_id=888)
        bot.send_message.side_effect = [prewarm_msg, channel_msg]

        publisher = ChannelPublisher(bot, "-1001234567890", prewarm_delay=0)
        manga = Manga("jmcomic", "12345", "测试漫画")
        chapters = [{"ordinal": 1, "title": "第1话", "telegraph_url": "https://telegra.ph/manga-1"}]

        with patch(
            "hentai_telegram.services.channel_push.warm_telegraph_preview",
            new_callable=AsyncMock,
            return_value=True,
        ) as mock_warm:
            msg_id = await publisher.publish(
                manga,
                chapters,
                prewarm_chat_id=1001,
                http_session=MagicMock(),
            )

        self.assertEqual(msg_id, 888)
        mock_warm.assert_awaited_once()
        self.assertEqual(bot.send_message.call_count, 2)
        prewarm_kwargs = bot.send_message.call_args_list[0].kwargs
        self.assertEqual(prewarm_kwargs["chat_id"], 1001)
        self.assertTrue(prewarm_kwargs["disable_notification"])
        self.assertIn("https://telegra.ph/manga-1", prewarm_kwargs["text"])
        self.assertEqual(prewarm_kwargs["link_preview_options"].url, "https://telegra.ph/manga-1")
        bot.delete_message.assert_awaited_once_with(chat_id=1001, message_id=101)
        channel_kwargs = bot.send_message.call_args_list[1].kwargs
        self.assertEqual(channel_kwargs["chat_id"], -1001234567890)

        # If prewarm fails, channel publish must still succeed
        bot.reset_mock()
        bot.send_message.side_effect = [RuntimeError("prewarm failed"), channel_msg]
        msg_id2 = await publisher.publish(manga, chapters, prewarm_chat_id=1001)
        self.assertEqual(msg_id2, 888)
        self.assertEqual(bot.send_message.call_count, 2)

        # If prewarm_chat_id equals channel_id, Telegram prewarm is skipped
        bot.reset_mock()
        bot.send_message.side_effect = None
        bot.send_message.return_value = channel_msg
        msg_id3 = await publisher.publish(manga, chapters, prewarm_chat_id="-1001234567890")
        self.assertEqual(msg_id3, 888)
        bot.send_message.assert_awaited_once()

    async def test_worker_compresses_first_image_jpeg_and_rest_webp(self):
        svc = TaskService(self.store, self.provider, allowed_user_ids=frozenset({1001}))
        await svc.download("77889", 1001, 1001, message_id=30)

        uploaded_suffixes = []

        async def fake_upload(_session, path, key=None):
            uploaded_suffixes.append(path.suffix.lower())
            return f"https://img.example.com/{path.name}"

        self.telegraph.upload_image = AsyncMock(side_effect=fake_upload)
        self.telegraph.create_chapter_page = AsyncMock(return_value="https://telegra.ph/ch")
        self.telegraph.create_index_page = AsyncMock(return_value="https://telegra.ph/idx")
        self.publisher.publish = AsyncMock(return_value=555)

        mixed_settings = replace(
            self.settings,
            image_format="WEBP",
            telegraph_cover_jpeg=True,
            instant_view_prewarm_delay=0.0,
        )
        worker = Worker(self.store, self.provider, self.telegraph, self.publisher, mixed_settings)
        self.assertTrue(await worker.run_once())
        # FakeProvider has 2 chapters x 2 pages = 4 images: only the 1st image is JPEG, all others are WEBP
        self.assertEqual(uploaded_suffixes, [".jpg", ".webp", ".webp", ".webp"])

    def test_s3_build_key_version_scoping_and_delete_prefix(self):
        with patch("boto3.client") as mock_boto:
            mock_boto_client = MagicMock()
            mock_paginator = MagicMock()
            mock_paginator.paginate.side_effect = [
                [{"Contents": [
                    {"Key": "manga/1046534/0001/0002.webp"},
                    {"Key": "manga/1046534/0001/ef975d29_0002.webp"},
                ]}],
                [],
            ]
            mock_boto_client.get_paginator.return_value = mock_paginator
            mock_boto_client.delete_objects.return_value = {"Deleted": [
                {"Key": "manga/1046534/0001/0002.webp"},
                {"Key": "manga/1046534/0001/ef975d29_0002.webp"},
            ]}
            mock_boto.return_value = mock_boto_client

            s3 = S3StorageClient("https://img.example.com", "bucket", "ak", "sk")
            self.assertEqual(s3.build_key("1046534", 1, 2, ".webp"), "manga/1046534/0001/0002.webp")
            self.assertEqual(
                s3.build_key("1046534", 1, 2, ".webp", version="ef975d29"),
                "manga/1046534/0001/ef975d29_0002.webp",
            )
            with self.assertRaises(ValueError):
                s3.build_key("1046534", 1, 2, ".webp", version="../bad")

            deleted = s3.delete_manga_objects_sync("1046534")
            self.assertEqual(deleted, 2)
            prefixes = [call.kwargs["Prefix"] for call in mock_paginator.paginate.call_args_list]
            self.assertEqual(prefixes, ["manga/1046534/", "manga_1046534/"])

    async def test_worker_redownload_uses_fresh_task_version_for_s3_keys(self):
        svc = TaskService(self.store, self.provider, allowed_user_ids=frozenset({1001}))
        uploaded_keys: list[str | None] = []

        async def fake_upload(_session, _path, key=None):
            uploaded_keys.append(key)
            return f"https://img.example.com/{key}"

        with patch("boto3.client"):
            s3 = S3StorageClient("https://img.example.com", "bucket", "ak", "sk")
        self.telegraph.s3_client = s3
        self.telegraph.upload_image = AsyncMock(side_effect=fake_upload)
        self.telegraph.create_chapter_page = AsyncMock(return_value="https://telegra.ph/ch")
        self.telegraph.create_index_page = AsyncMock(return_value="https://telegra.ph/idx")
        self.publisher.publish = AsyncMock(return_value=555)

        mixed_settings = replace(
            self.settings,
            image_format="WEBP",
            telegraph_cover_jpeg=True,
            instant_view_prewarm_delay=0.0,
        )
        worker = Worker(self.store, self.provider, self.telegraph, self.publisher, mixed_settings)

        task1 = await svc.download("1046534", 1001, 1001, message_id=40)
        self.assertTrue(await worker.run_once())
        first_keys = list(uploaded_keys)
        self.assertEqual(len(first_keys), 4)
        self.assertTrue(first_keys[0].startswith(f"manga/1046534/0001/{task1['id'][:8]}_0001."))
        self.assertTrue(all(k and k.startswith("manga/1046534/") for k in first_keys))

        uploaded_keys.clear()
        task2 = await svc.download("1046534", 1001, 1001, message_id=41, force=True)
        self.assertTrue(await worker.run_once())
        second_keys = list(uploaded_keys)
        self.assertEqual(len(second_keys), 4)
        self.assertTrue(second_keys[0].startswith(f"manga/1046534/0001/{task2['id'][:8]}_0001."))
        self.assertTrue(set(first_keys).isdisjoint(set(second_keys)))

    def test_format_chapter_page_title_caps_encoded_cjk_slug_bytes(self):
        self.assertEqual(
            _format_chapter_page_title("测试漫画标题", "第一话", 1),
            "测试漫画标题 - 第1话 第一话",
        )
        for long_title in (
            "伊奈洛 [欶瀾漢化組] (C105) [Horizontal World (またのんき)] イナ落 (ブルーアーカイブ) [中國翻譯] [DL版]",
            "羈絆之痕 (C108) [Inharmonicity (ホトケノザ)] 絆跡 (ブルーアーカイブ) [中國翻譯] [DL版]",
        ):
            slug = _format_chapter_page_title(long_title, "第1话", 1)
            url = f"https://telegra.ph/{quote(slug, safe='-')}-12-06-99"
            self.assertLessEqual(len(url), 220)
            self.assertTrue(slug.endswith(" - 第1话"))


if __name__ == "__main__":
    unittest.main()
