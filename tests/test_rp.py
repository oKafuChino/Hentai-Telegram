import json
import os
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch

from aiogram.types import Chat, Message, Update, User

from hentai_telegram.bot.app import create_dispatcher
from hentai_telegram.bot.commands import configure_commands
from hentai_telegram.config import Settings
from hentai_telegram.db.store import Store
from hentai_telegram.domain.models import Chapter, Manga, Page
from hentai_telegram.integrations.telegraph import TelegraphClient, _extract_node_images
from hentai_telegram.services.tasks import TaskService
from hentai_telegram.workers.queue import Worker


class TestRepublishAndDelay(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.temp_dir = tempfile.TemporaryDirectory()
        self.root = Path(self.temp_dir.name)
        self.store = Store(self.root / "test.db")
        self.provider = MagicMock(source="jmcomic")
        self.service = TaskService(self.store, self.provider, allowed_user_ids=frozenset({1001}))

    async def asyncTearDown(self):
        self.store.close()
        self.temp_dir.cleanup()

    def _seed_completed_manga(
        self,
        source: str = "jmcomic",
        source_id: str = "123456",
        title: str = "测试漫画",
        *,
        multi_chapter: bool = False,
        multi_volume: bool = False,
        channel_message_id: int = 88,
    ) -> dict:
        if multi_chapter:
            chapters = (
                Chapter("c1", 1, "第一话", (Page(1, "p1"),)),
                Chapter("c2", 2, "第二话", (Page(1, "p2"),)),
            )
        else:
            chapters = (Chapter("c1", 1, "第一话", (Page(1, "p1"), Page(2, "p2"))),)
        manga = Manga(source=source, source_id=source_id, title=title, authors=("作者A",), tags=("标签1",), chapters=chapters)
        task = self.store.submit(manga, 1001, 1001, message_id=10)
        self.store.update(task["id"], channel_message_id=channel_message_id)
        self.store.finish(task["id"], "COMPLETED")
        db_chapters = self.store.chapters(task["manga_id"])
        if multi_volume:
            self.store.update_chapter(
                db_chapters[0]["id"],
                telegraph_url="https://telegra.ph/old-vol-1",
                telegraph_urls=json.dumps(["https://telegra.ph/old-vol-1", "https://telegra.ph/old-vol-2"]),
                status="COMPLETED",
            )
        else:
            for idx, ch in enumerate(db_chapters, 1):
                self.store.update_chapter(
                    ch["id"],
                    telegraph_url=f"https://telegra.ph/old-ch-{idx}",
                    status="COMPLETED",
                )
        if multi_chapter:
            self.store.update_manga(task["manga_id"], index_url="https://telegra.ph/old-index")
        return self.store.get_manga_with_details(source, source_id)

    def test_settings_telegraph_publish_delay_default_and_override(self):
        with patch.dict(
            os.environ,
            {
                "TELEGRAM_BOT_TOKEN": "valid_token",
                "TELEGRAM_ALLOWED_USER_IDS": "123",
                "TELEGRAM_CHANNEL_ID": "-100123",
            },
            clear=True,
        ):
            s = Settings.from_env()
            self.assertEqual(s.telegraph_publish_delay, 15.0)

        with patch.dict(
            os.environ,
            {
                "TELEGRAM_BOT_TOKEN": "valid_token",
                "TELEGRAM_ALLOWED_USER_IDS": "123",
                "TELEGRAPH_PUBLISH_DELAY": "20",
            },
            clear=True,
        ):
            s = Settings.from_env()
            self.assertEqual(s.telegraph_publish_delay, 20.0)

        with patch.dict(
            os.environ,
            {
                "TELEGRAM_BOT_TOKEN": "valid_token",
                "TELEGRAM_ALLOWED_USER_IDS": "123",
                "TELEGRAPH_PUBLISH_DELAY": "-5",
            },
            clear=True,
        ):
            s = Settings.from_env()
            self.assertEqual(s.telegraph_publish_delay, 0.0)

    async def test_worker_waits_15s_before_publishing(self):
        import io

        from PIL import Image

        buf = io.BytesIO()
        Image.new("RGB", (10, 10), (255, 0, 0)).save(buf, format="PNG")
        png_bytes = buf.getvalue()

        async def fake_download(_page, dest: Path, _max_bytes: int):
            dest.write_bytes(png_bytes)

        provider = SimpleNamespace(
            source="jmcomic",
            get_pages=AsyncMock(return_value=(Page(1, "https://img/1.png"),)),
            download=AsyncMock(side_effect=fake_download),
        )

        manga = Manga("jmcomic", "99999", "延迟测试", chapters=(Chapter("c1", 1, "一"),))
        task = self.store.submit(manga, 1001, 1001)
        telegraph = MagicMock(
            s3_client=None,
            upload_image=AsyncMock(return_value="https://img.example.com/1.png"),
            create_chapter_page=AsyncMock(return_value="https://telegra.ph/new-uuid"),
        )
        events: list[str] = []

        async def fake_sleep(seconds):
            events.append(f"sleep:{seconds}")

        async def fake_publish(**_kwargs):
            events.append("publish")
            return 101

        publisher = MagicMock(publish=AsyncMock(side_effect=fake_publish))
        settings = Settings(
            "tok",
            frozenset({1001}),
            "-100123",
            storage_root=str(self.root / "storage"),
            image_optimize_enabled=False,
        )
        worker = Worker(self.store, provider, telegraph, publisher, settings)

        with patch("hentai_telegram.workers.queue.asyncio.sleep", side_effect=fake_sleep):
            self.assertTrue(await worker.run_once())

        self.assertEqual(self.store.get(task["id"])["status"], "COMPLETED")
        self.assertIn("sleep:15.0", events)
        self.assertLess(events.index("sleep:15.0"), events.index("publish"))

    def test_extract_node_images_recursive_and_dedup(self):
        nodes = [
            {"tag": "p", "children": ["nav"]},
            {"tag": "figure", "children": [{"tag": "img", "attrs": {"src": "https://img.test/1.jpg"}}]},
            {"tag": "img", "attrs": {"src": "https://img.test/2.webp"}},
            {"tag": "figure", "children": [{"tag": "img", "attrs": {"src": "https://img.test/1.jpg"}}]},
            {"tag": "img", "attrs": {"src": "/relative/ignored.jpg"}},
        ]
        self.assertEqual(_extract_node_images(nodes), ["https://img.test/1.jpg", "https://img.test/2.webp"])

    async def test_get_page_images_calls_getpage_api_and_handles_missing(self):
        client = TelegraphClient(access_token="tok")
        resp_ok = AsyncMock(status=200)
        resp_ok.json.return_value = {
            "ok": True,
            "result": {
                "path": "abc",
                "content": [{"tag": "figure", "children": [{"tag": "img", "attrs": {"src": "https://img/1.jpg"}}]}],
            },
        }
        session = MagicMock()
        session.post.return_value.__aenter__.return_value = resp_ok
        images = await client.get_page_images(session, "https://telegra.ph/abc-12-19")
        self.assertEqual(images, ["https://img/1.jpg"])
        args, kwargs = session.post.call_args
        self.assertTrue(args[0].endswith("/getPage"))
        self.assertEqual(kwargs["data"]["path"], "abc-12-19")
        self.assertEqual(kwargs["data"]["return_content"], "true")

        resp_missing = AsyncMock(status=200)
        resp_missing.json.return_value = {"ok": False, "error": "PAGE_NOT_FOUND"}
        session.post.return_value.__aenter__.return_value = resp_missing
        self.assertEqual(await client.get_page_images(session, "https://telegra.ph/gone"), [])

    async def test_republish_multi_chapter_waits_updates_db_and_cleans_old(self):
        self._seed_completed_manga(multi_chapter=True, channel_message_id=50)
        telegraph = MagicMock()
        telegraph.chapter_page_urls = {}
        telegraph.get_page_images = AsyncMock(side_effect=[
            ["https://img/c1_1.jpg", "https://img/c1_2.jpg"],
            ["https://img/c2_1.jpg"],
        ])
        telegraph.create_chapter_page = AsyncMock(side_effect=[
            "https://telegra.ph/new-uuid-c1",
            "https://telegra.ph/new-uuid-c2",
        ])
        telegraph.create_index_page = AsyncMock(return_value="https://telegra.ph/new-uuid-idx")
        telegraph.delete_pages = AsyncMock(return_value=3)

        events: list[str] = []

        async def fake_sleep(sec):
            events.append(f"sleep:{sec}")

        async def fake_publish(**_kwargs):
            events.append("publish")
            return 99

        bot = MagicMock(delete_message=AsyncMock())
        publisher = MagicMock(bot=bot, publish=AsyncMock(side_effect=fake_publish))
        progress_notes: list[str] = []

        async def on_progress(text: str):
            progress_notes.append(text)

        with patch("hentai_telegram.services.tasks.asyncio.sleep", side_effect=fake_sleep):
            res = await self.service.republish_telegraph(
                "123456",
                1001,
                publisher=publisher,
                channel_id="-100999",
                telegraph_client=telegraph,
                chat_id=1001,
                publish_delay=15.0,
                on_progress=on_progress,
            )

        self.assertEqual(res["new_telegraph_count"], 3)
        self.assertEqual(res["new_preview_url"], "https://telegra.ph/new-uuid-c1")
        self.assertEqual(res["new_index_url"], "https://telegra.ph/new-uuid-idx")
        self.assertEqual(res["new_channel_message_id"], 99)
        self.assertEqual(res["deleted_channel_msgs"], 1)
        self.assertEqual(res["deleted_telegraph_count"], 3)
        self.assertFalse(res["kept_old_telegraph"])
        self.assertEqual(events, ["sleep:15.0", "publish"])
        self.assertTrue(any("15s" in note for note in progress_notes))

        updated = self.store.get_manga_with_details("jmcomic", "123456")
        self.assertEqual(updated["index_url"], "https://telegra.ph/new-uuid-idx")
        chs = sorted(updated["chapters"], key=lambda c: c["ordinal"])
        self.assertEqual([c["telegraph_url"] for c in chs], [
            "https://telegra.ph/new-uuid-c1",
            "https://telegra.ph/new-uuid-c2",
        ])
        self.assertEqual(updated["tasks"][0]["channel_message_id"], 99)
        bot.delete_message.assert_awaited_once_with(chat_id=-100999, message_id=50)
        deleted_old_urls = telegraph.delete_pages.call_args.args[0]
        self.assertEqual(set(deleted_old_urls), {
            "https://telegra.ph/old-index",
            "https://telegra.ph/old-ch-1",
            "https://telegra.ph/old-ch-2",
        })

    async def test_republish_multi_volume_recovers_all_volumes_in_order(self):
        self._seed_completed_manga(multi_volume=True, channel_message_id=60)
        telegraph = MagicMock()
        telegraph.chapter_page_urls = {}
        telegraph.get_page_images = AsyncMock(side_effect=[
            ["https://img/1.jpg", "https://img/2.jpg"],
            ["https://img/2.jpg", "https://img/3.jpg"],
        ])

        async def fake_create_chapter(*_args, **_kwargs):
            telegraph.chapter_page_urls["https://telegra.ph/new-v1"] = [
                "https://telegra.ph/new-v1",
                "https://telegra.ph/new-v2",
            ]
            return "https://telegra.ph/new-v1"

        telegraph.create_chapter_page = AsyncMock(side_effect=fake_create_chapter)
        telegraph.delete_pages = AsyncMock(return_value=2)
        publisher = MagicMock(bot=MagicMock(delete_message=AsyncMock()), publish=AsyncMock(return_value=120))

        res = await self.service.republish_telegraph(
            "JM123456",
            1001,
            publisher=publisher,
            channel_id="-100999",
            telegraph_client=telegraph,
            publish_delay=0.0,
        )

        self.assertEqual(telegraph.create_chapter_page.call_args.kwargs["image_urls"], [
            "https://img/1.jpg",
            "https://img/2.jpg",
            "https://img/3.jpg",
        ])
        self.assertEqual(res["new_telegraph_count"], 2)
        ch = self.store.get_manga_with_details("jmcomic", "123456")["chapters"][0]
        self.assertEqual(json.loads(ch["telegraph_urls"]), [
            "https://telegra.ph/new-v1",
            "https://telegra.ph/new-v2",
        ])

    async def test_republish_keeps_old_telegraph_when_old_channel_msg_cannot_delete(self):
        self._seed_completed_manga(channel_message_id=70)
        telegraph = MagicMock()
        telegraph.chapter_page_urls = {}
        telegraph.get_page_images = AsyncMock(return_value=["https://img/1.jpg"])
        telegraph.create_chapter_page = AsyncMock(return_value="https://telegra.ph/new-1")
        telegraph.delete_pages = AsyncMock(return_value=0)
        bot = MagicMock(
            delete_message=AsyncMock(side_effect=Exception("message can't be deleted")),
            get_me=AsyncMock(return_value=SimpleNamespace(id=1)),
            get_chat_member=AsyncMock(return_value=SimpleNamespace(status="administrator", can_delete_messages=True)),
        )
        publisher = MagicMock(bot=bot, publish=AsyncMock(return_value=71))

        res = await self.service.republish_telegraph(
            "123456",
            1001,
            publisher=publisher,
            channel_id="-100999",
            telegraph_client=telegraph,
            publish_delay=0.0,
        )

        self.assertEqual(res["failed_channel_msgs"], 1)
        self.assertTrue(res["kept_old_telegraph"])
        telegraph.delete_pages.assert_not_awaited()

    async def test_republish_cleans_up_new_pages_if_publish_fails(self):
        self._seed_completed_manga(channel_message_id=80)
        telegraph = MagicMock()
        telegraph.chapter_page_urls = {}
        telegraph.get_page_images = AsyncMock(return_value=["https://img/1.jpg"])
        telegraph.create_chapter_page = AsyncMock(return_value="https://telegra.ph/orphan-new")
        telegraph.delete_pages = AsyncMock(return_value=1)
        publisher = MagicMock(bot=MagicMock(), publish=AsyncMock(side_effect=RuntimeError("boom")))

        with self.assertRaisesRegex(RuntimeError, "boom"):
            await self.service.republish_telegraph(
                "123456",
                1001,
                publisher=publisher,
                channel_id="-100999",
                telegraph_client=telegraph,
                publish_delay=0.0,
            )

        telegraph.delete_pages.assert_awaited_once()
        self.assertEqual(telegraph.delete_pages.call_args.args[0], ["https://telegra.ph/orphan-new"])
        ch = self.store.get_manga_with_details("jmcomic", "123456")["chapters"][0]
        self.assertEqual(ch["telegraph_url"], "https://telegra.ph/old-ch-1")

    async def test_republish_validation_errors(self):
        publisher = MagicMock(bot=MagicMock(), publish=AsyncMock(return_value=1))
        telegraph = MagicMock(chapter_page_urls={})

        with self.assertRaisesRegex(ValueError, "仅管理员"):
            await self.service.republish_telegraph("123456", 9999, publisher=publisher, channel_id="-100", telegraph_client=telegraph)

        with self.assertRaisesRegex(ValueError, "未找到"):
            await self.service.republish_telegraph("123456", 1001, publisher=publisher, channel_id="-100", telegraph_client=telegraph)

        manga = Manga("jmcomic", "555", "未完成", chapters=(Chapter("c1", 1, "一"),))
        self.store.submit(manga, 1001, 1001)
        with self.assertRaisesRegex(ValueError, "未结束"):
            await self.service.republish_telegraph("555", 1001, publisher=publisher, channel_id="-100", telegraph_client=telegraph)

    async def test_rp_bot_command_and_menu(self):
        bot_menu = AsyncMock()
        await configure_commands(bot_menu)
        names = [cmd.command for cmd in bot_menu.set_my_commands.call_args.args[0]]
        self.assertIn("rp", names)

        self._seed_completed_manga(channel_message_id=50)
        telegraph = MagicMock()
        telegraph.chapter_page_urls = {}
        telegraph.get_page_images = AsyncMock(return_value=["https://img/1.jpg"])
        telegraph.create_chapter_page = AsyncMock(return_value="https://telegra.ph/rebuilt-uuid")
        telegraph.delete_pages = AsyncMock(return_value=1)
        publisher = MagicMock(bot=MagicMock(delete_message=AsyncMock()), publish=AsyncMock(return_value=123))

        dispatcher = create_dispatcher(
            self.service,
            MagicMock(),
            publisher,
            frozenset({1001}),
            channel_id="-100999",
            telegraph=telegraph,
            publish_delay=0.0,
        )

        async def send(text: str):
            msg = Message(
                message_id=1,
                date=0,
                chat=Chat(id=1001, type="private"),
                from_user=User(id=1001, is_bot=False, first_name="Admin"),
                text=text,
            )
            status_msg = MagicMock(message_id=2, edit_text=AsyncMock())
            with (
                patch.object(Message, "answer", new=AsyncMock(return_value=status_msg)) as mock_answer,
            ):
                await dispatcher.feed_update(MagicMock(), Update(update_id=1, message=msg))
                return mock_answer, status_msg

        ans_usage, _ = await send("/rp")
        self.assertIn("/rp 123456", ans_usage.call_args.args[0])

        _, status_ok = await send("/rp 123456")
        final_text = status_ok.edit_text.call_args.args[0]
        self.assertIn("已重新生成并发布", final_text)
        self.assertIn("https://telegra.ph/rebuilt-uuid", final_text)
        self.assertIn("https://t.me/c/999/123", final_text)


if __name__ == "__main__":
    unittest.main()
