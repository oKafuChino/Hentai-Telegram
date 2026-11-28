import json
import tempfile
import unittest
from datetime import UTC, datetime
from html import unescape
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch

from aiogram import Bot
from aiogram.exceptions import TelegramRetryAfter
from aiogram.methods import SendMessage
from aiogram.types import (
    BotCommandScopeAllGroupChats,
    BotCommandScopeAllPrivateChats,
    BotCommandScopeDefault,
    Chat,
    Message,
    Update,
    User,
)

from hentai_telegram.bot.app import create_dispatcher
from hentai_telegram.bot.commands import configure_commands
from hentai_telegram.bot.presentation import format_library_list
from hentai_telegram.db.store import Store
from hentai_telegram.domain.models import Chapter, Manga, Page
from hentai_telegram.services.tasks import TaskService


def make_manga(
    source: str,
    source_id: str,
    title: str,
    *,
    chapters: tuple[Chapter, ...] | None = None,
    authors: tuple[str, ...] = ("作者A",),
    tags: tuple[str, ...] = ("标签1",),
) -> Manga:
    if chapters is None:
        chapters = (Chapter(f"{source_id}-c1", 1, "第一话", (Page(1, "p1"), Page(2, "p2"))),)
    return Manga(
        source=source,
        source_id=source_id,
        title=title,
        authors=authors,
        tags=tags,
        chapters=chapters,
    )


class TestLibraryDebugService(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.temp_dir = tempfile.TemporaryDirectory()
        self.root = Path(self.temp_dir.name)
        self.store = Store(self.root / "test.db")
        self.provider = MagicMock(source="jmcomic")
        self.service = TaskService(
            self.store,
            self.provider,
            allowed_user_ids=frozenset({1001}),
        )

    async def asyncTearDown(self):
        self.store.close()
        self.temp_dir.cleanup()

    def test_store_list_library_and_active_task_count(self):
        self.assertEqual(self.store.list_manga_with_details(), [])
        self.assertEqual(self.store.count_active_tasks(), 0)

        t1 = self.store.submit(make_manga("jmcomic", "111", "漫画一"), 1001, 1001)
        t2 = self.store.submit(
            make_manga(
                "exhentai",
                "222",
                "漫画二",
                chapters=(
                    Chapter("c1", 1, "Ch1"),
                    Chapter("c2", 2, "Ch2"),
                ),
            ),
            1001,
            1001,
        )
        self.assertEqual(self.store.count_active_tasks(), 2)
        self.store.finish(t1["id"], "COMPLETED")
        self.assertEqual(self.store.count_active_tasks(), 1)
        self.store.finish(t2["id"], "FAILED", "NETWORK", "超时")
        self.assertEqual(self.store.count_active_tasks(), 0)

        items = self.store.list_manga_with_details()
        self.assertEqual(len(items), 2)
        self.assertEqual(items[0]["source"], "exhentai")
        self.assertEqual([ch["ordinal"] for ch in items[0]["chapters"]], [1, 2])
        self.assertEqual(items[0]["tasks"][0]["status"], "FAILED")
        self.assertEqual(items[1]["source"], "jmcomic")
        self.assertEqual(items[1]["tasks"][0]["status"], "COMPLETED")

    def test_list_library_requires_admin(self):
        with self.assertRaisesRegex(ValueError, "仅管理员"):
            self.service.list_library(9999)

        self.store.submit(make_manga("jmcomic", "111", "测试"), 1001, 1001)
        items = self.service.list_library(1001)
        self.assertEqual(len(items), 1)
        self.assertEqual(items[0]["source_id"], "111")

    async def test_delete_all_requires_admin(self):
        with self.assertRaisesRegex(ValueError, "仅管理员"):
            await self.service.delete_all(9999)

    async def test_delete_all_empty_library_cleans_leftover_subdirs_only(self):
        storage_root = self.root
        staging_leftover = storage_root / "staging" / "orphan_dir"
        staging_leftover.mkdir(parents=True)
        (staging_leftover / "tmp.png").write_bytes(b"x")
        lib_leftover = storage_root / "library" / "orphan.cbz"
        lib_leftover.parent.mkdir(parents=True)
        lib_leftover.write_bytes(b"cbz")
        keep_file = storage_root / "unrelated.txt"
        keep_file.write_text("keep", encoding="utf-8")

        res = await self.service.delete_all(1001, storage_root=storage_root)
        self.assertEqual(res["deleted_manga_count"], 0)
        self.assertEqual(res["deleted_local_files"], 2)
        self.assertTrue((storage_root / "staging").is_dir())
        self.assertFalse(staging_leftover.exists())
        self.assertFalse(lib_leftover.exists())
        self.assertTrue(keep_file.exists())
        self.assertTrue((storage_root / "test.db").exists())

    async def test_delete_all_refuses_when_active_tasks_exist(self):
        t_done = self.store.submit(make_manga("jmcomic", "111", "已完成"), 1001, 1001)
        self.store.finish(t_done["id"], "COMPLETED")
        self.store.update(t_done["id"], channel_message_id=101)
        self.store.submit(make_manga("nhentai", "222", "进行中"), 1001, 1001)

        bot = AsyncMock()
        s3 = MagicMock(is_configured=MagicMock(return_value=True), delete_manga_objects=AsyncMock())
        telegraph = AsyncMock()

        with self.assertRaisesRegex(ValueError, "未结束的任务"):
            await self.service.delete_all(
                1001,
                bot=bot,
                channel_id="-100999",
                s3_client=s3,
                storage_root=self.root / "storage",
                telegraph_client=telegraph,
            )

        bot.delete_message.assert_not_awaited()
        s3.delete_manga_objects.assert_not_awaited()
        telegraph.delete_pages.assert_not_awaited()
        self.assertEqual(len(self.store.list_manga_with_details()), 2)

    async def test_delete_all_full_flow_across_sources_and_preserves_settings(self):
        self.store.set_setting("custom_key", "custom_value")

        # 1. Multi-chapter JMComic manga with index_url + 2 chapter pages + channel message
        jm_task = self.store.submit(
            make_manga(
                "jmcomic",
                "12345",
                "JM 测试",
                chapters=(Chapter("c1", 1, "第1话"), Chapter("c2", 2, "第2话")),
            ),
            1001,
            1001,
        )
        self.store.update(jm_task["id"], channel_message_id=501)
        self.store.finish(jm_task["id"], "COMPLETED")
        jm_row = self.store.get_manga("jmcomic", "12345")
        self.store.update_manga(jm_row["id"], index_url="https://telegra.ph/jm-index")
        jm_chapters = self.store.chapters(jm_row["id"])
        self.store.update_chapter(jm_chapters[0]["id"], telegraph_url="https://telegra.ph/jm-1")
        self.store.update_chapter(jm_chapters[1]["id"], telegraph_url="https://telegra.ph/jm-2")

        # 2. ExHentai gallery with 1 chapter page + channel message
        ex_task = self.store.submit(make_manga("exhentai", "67890", "EX 测试"), 1001, 1001)
        self.store.update(ex_task["id"], channel_message_id=502)
        self.store.finish(ex_task["id"], "COMPLETED")
        ex_row = self.store.get_manga("exhentai", "67890")
        ex_chapters = self.store.chapters(ex_row["id"])
        self.store.update_chapter(ex_chapters[0]["id"], telegraph_url="https://telegra.ph/ex-1")

        # 3. Failed nHentai gallery with staging cache only
        nh_task = self.store.submit(make_manga("nhentai", "54321", "NH 失败"), 1001, 1001)
        self.store.finish(nh_task["id"], "FAILED", "NETWORK", "连接超时")

        storage_root = self.root / "storage"
        (storage_root / "staging" / nh_task["id"]).mkdir(parents=True)
        (storage_root / "staging" / nh_task["id"] / "000001.png").write_bytes(b"img")
        (storage_root / "download" / "orphan").mkdir(parents=True)

        bot = AsyncMock()
        s3 = MagicMock()
        s3.is_configured.return_value = True
        s3.delete_manga_objects = AsyncMock(side_effect=[10, 5, 0])
        telegraph = AsyncMock()
        telegraph.delete_pages = AsyncMock(side_effect=[3, 1])

        res = await self.service.delete_all(
            1001,
            bot=bot,
            channel_id="-1009999999",
            s3_client=s3,
            storage_root=storage_root,
            telegraph_client=telegraph,
        )

        self.assertEqual(res["deleted_manga_count"], 3)
        self.assertEqual(res["deleted_telegraph_count"], 4)
        self.assertEqual(res["deleted_channel_msgs"], 2)
        self.assertEqual(res["deleted_r2_count"], 15)
        self.assertEqual(res["deleted_chapters"], 4)
        self.assertEqual(res["deleted_tasks"], 3)
        self.assertGreaterEqual(res["deleted_local_files"], 2)

        self.assertEqual(self.store.list_manga_with_details(), [])
        self.assertEqual(self.store.tasks(), [])
        self.assertEqual(self.store.get_setting("custom_key"), "custom_value")
        self.assertEqual(list((storage_root / "staging").iterdir()), [])
        self.assertEqual(list((storage_root / "download").iterdir()), [])

        self.assertEqual(
            {call.kwargs["message_id"] for call in bot.delete_message.await_args_list},
            {501, 502},
        )
        self.assertEqual(
            {call.args[0] for call in s3.delete_manga_objects.await_args_list},
            {"12345", "exhentai-67890", "nhentai-54321"},
        )

    async def test_delete_all_blocks_concurrent_operations_and_resets_guard(self):
        task = self.store.submit(make_manga("jmcomic", "12345", "测试"), 1001, 1001)
        self.store.finish(task["id"], "FAILED")
        self.store.update_manga(task["manga_id"], index_url="https://telegra.ph/p1")

        self.provider.get_manga = AsyncMock(return_value=make_manga("jmcomic", "99999", "新漫画"))

        async def slow_delete_pages(_):
            with self.assertRaisesRegex(ValueError, "清空漫画库"):
                await self.service.download("99999", 1001, 1001)
            with self.assertRaisesRegex(ValueError, "清空漫画库"):
                self.service.retry(task["id"], 1001)
            with self.assertRaisesRegex(ValueError, "清空漫画库"):
                await self.service.delete("12345", 1001)
            with self.assertRaisesRegex(ValueError, "删除操作正在进行"):
                await self.service.delete_all(1001)
            return 1

        telegraph = SimpleNamespace(delete_pages=AsyncMock(side_effect=slow_delete_pages))
        res = await self.service.delete_all(1001, telegraph_client=telegraph)
        self.assertEqual(res["deleted_manga_count"], 1)
        self.assertFalse(self.service._deleting_all)

        # Subsequent download works cleanly once delete_all finishes
        new_task = await self.service.download("99999", 1001, 1001)
        self.assertEqual(new_task["status"], "QUEUED")


class TestLibraryListPresentation(unittest.TestCase):
    def test_empty_library_message(self):
        self.assertEqual(format_library_list([]), ["📭 当前在库暂无任何漫画。"])

    def test_formats_and_escapes_library_entries(self):
        mangas = [
            {
                "id": 2,
                "source": "exhentai",
                "source_id": "999",
                "title": "<Script> & 画廊",
                "authors": json.dumps(["画师<A>"]),
                "tags": json.dumps([f"tag<{i}>" for i in range(12)], ensure_ascii=False),
                "index_url": None,
                "created_at": 1700000000.0,
                "chapters": [
                    {
                        "id": 10,
                        "ordinal": 1,
                        "title": "全本",
                        "pages": json.dumps([{"number": 1}, {"number": 2}]),
                        "telegraph_url": "https://telegra.ph/ex-999",
                        "status": "COMPLETED",
                    }
                ],
                "tasks": [
                    {
                        "id": "abcdef1234567890",
                        "status": "COMPLETED",
                        "channel_message_id": 88,
                        "progress": "已发布",
                        "error": None,
                    }
                ],
            },
            {
                "id": 1,
                "source": "jmcomic",
                "source_id": "123456",
                "title": "多章节漫画",
                "authors": "not-json",
                "tags": "[]",
                "index_url": "https://telegra.ph/jm-index",
                "created_at": None,
                "chapters": [
                    {"id": 1, "ordinal": 1, "telegraph_url": "https://telegra.ph/c1", "pages": None},
                    {"id": 2, "ordinal": 2, "telegraph_url": None, "pages": None},
                ],
                "tasks": [
                    {
                        "id": "1111222233334444",
                        "status": "FAILED",
                        "channel_message_id": None,
                        "progress": "",
                        "error": "网络错误 <502>",
                    }
                ],
            },
        ]

        chunks = format_library_list(mangas, channel_id=-1001234567890)
        self.assertEqual(len(chunks), 1)
        text = chunks[0]
        self.assertIn("共 2 本", text)
        self.assertIn("&lt;Script&gt; &amp; 画廊", text)
        self.assertIn("画师&lt;A&gt;", text)
        self.assertIn("等共 12 个", text)
        self.assertIn("<code>EX999</code>", text)
        self.assertIn("1/1 已上传（共 2 页）", text)
        self.assertIn('href="https://telegra.ph/ex-999"', text)
        self.assertIn('href="https://t.me/c/1234567890/88"', text)
        self.assertIn("<code>JM123456</code>", text)
        self.assertIn("1/2 已上传", text)
        self.assertIn('href="https://telegra.ph/jm-index"', text)
        self.assertIn("网络错误 &lt;502&gt;", text)
        self.assertNotIn("<Script>", text)

    def test_splits_large_library_into_safe_telegram_chunks(self):
        mangas = [
            {
                "id": i,
                "source": "jmcomic",
                "source_id": str(100000 + i),
                "title": f"长标题测试 😀<& {i} " + ("漫画" * 30),
                "authors": json.dumps(["作者" * 10]),
                "tags": json.dumps([f"标签{j}" for j in range(10)]),
                "index_url": f"https://telegra.ph/index-{i}",
                "created_at": 1700000000.0 + i,
                "chapters": [{"id": i, "ordinal": 1, "telegraph_url": f"https://telegra.ph/c-{i}", "pages": "[]"}],
                "tasks": [{"id": f"{i:032x}", "status": "COMPLETED", "channel_message_id": i, "progress": "", "error": None}],
            }
            for i in range(1, 31)
        ]

        chunks = format_library_list(mangas, channel_id="@my_channel")
        self.assertGreater(len(chunks), 1)
        for idx, chunk in enumerate(chunks, 1):
            self.assertIn(f"共 30 本，第 {idx}/{len(chunks)} 页", chunk)
            self.assertEqual(chunk.count("<b>"), chunk.count("</b>"))
            self.assertEqual(chunk.count("<code>"), chunk.count("</code>"))
            self.assertLess(len(unescape(chunk).encode("utf-16-le")) // 2, 4096)
        joined = "\n".join(chunks)
        for i in range(1, 31):
            self.assertIn(f"JM{100000 + i}", joined)


class TestLibraryBotCommands(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.temp_dir = tempfile.TemporaryDirectory()
        self.root = Path(self.temp_dir.name)
        self.store = Store(self.root / "test.db")
        self.provider = MagicMock(source="jmcomic")
        self.service = TaskService(self.store, self.provider, allowed_user_ids=frozenset({1001}))
        self.bot = Bot("123456:TEST_TOKEN")
        self.bot.get_me = AsyncMock(
            return_value=User(id=123456, is_bot=True, first_name="Test", username="test_bot")
        )
        self.s3 = MagicMock()
        self.telegraph = AsyncMock()
        self.dispatcher = create_dispatcher(
            self.service,
            MagicMock(),
            MagicMock(),
            frozenset({1001}),
            channel_id="-1001234567890",
            s3_client=self.s3,
            storage_root=self.root / "storage",
            telegraph=self.telegraph,
        )

    async def asyncTearDown(self):
        await self.bot.session.close()
        self.store.close()
        self.temp_dir.cleanup()

    async def send(self, text: str, user_id: int = 1001, chat_type: str = "private"):
        reply = MagicMock()
        reply.edit_text = AsyncMock()
        message = Message(
            message_id=1,
            date=datetime.now(UTC),
            chat=Chat(id=user_id if chat_type == "private" else -1001, type=chat_type),
            from_user=User(id=user_id, is_bot=False, first_name="Admin"),
            text=text,
        )
        with patch.object(Message, "answer", new_callable=AsyncMock, return_value=reply) as answer:
            await self.dispatcher.feed_update(self.bot, Update(update_id=1, message=message))
        return answer, reply

    async def test_list_command_outputs_library_and_handles_empty(self):
        answer, _ = await self.send("/list")
        answer.assert_awaited_once()
        self.assertIn("暂无任何漫画", answer.call_args.args[0])

        task = self.store.submit(make_manga("jmcomic", "123456", "在库测试漫画"), 1001, 1001)
        self.store.update(task["id"], channel_message_id=77)
        self.store.finish(task["id"], "COMPLETED")

        answer, _ = await self.send("/list@test_bot")
        answer.assert_awaited_once()
        text = answer.call_args.args[0]
        self.assertIn("在库测试漫画", text)
        self.assertIn("JM123456", text)
        self.assertTrue(answer.call_args.kwargs["link_preview_options"].is_disabled)

    async def test_list_command_retries_on_flood_wait_and_sends_all_chunks(self):
        for i in range(1, 31):
            t = self.store.submit(
                make_manga("jmcomic", str(100000 + i), f"测试漫画 {i} " + ("长标题" * 20)),
                1001,
                1001,
            )
            self.store.finish(t["id"], "COMPLETED")

        call_count = 0

        async def flaky_answer(*args, **kwargs):
            nonlocal call_count
            call_count += 1
            if call_count == 2:
                raise TelegramRetryAfter(
                    method=SendMessage(chat_id=1001, text="x"),
                    message="Flood control exceeded",
                    retry_after=0,
                )
            return MagicMock()

        message = Message(
            message_id=1,
            date=datetime.now(UTC),
            chat=Chat(id=1001, type="private"),
            from_user=User(id=1001, is_bot=False, first_name="Admin"),
            text="/list",
        )
        with (
            patch.object(Message, "answer", new_callable=AsyncMock, side_effect=flaky_answer) as answer,
            patch("hentai_telegram.bot.app.asyncio.sleep", new_callable=AsyncMock),
        ):
            await self.dispatcher.feed_update(self.bot, Update(update_id=1, message=message))

        self.assertGreater(answer.await_count, 2)

    async def test_delall_command_empty_active_and_full_flow(self):
        # Empty library
        answer, reply = await self.send("/delall")
        answer.assert_awaited_once()
        self.assertIn("暂无任何可移除的内容", reply.edit_text.call_args.args[0])

        # Active task blocks /delall
        task = self.store.submit(make_manga("jmcomic", "123456", "活动任务"), 1001, 1001)
        _, reply = await self.send("/delall")
        self.assertIn("全部删除失败", reply.edit_text.call_args.args[0])
        self.assertIn("未结束的任务", reply.edit_text.call_args.args[0])

        # Finish task and run /delall
        self.store.update(task["id"], channel_message_id=456)
        self.store.finish(task["id"], "COMPLETED")
        manga_row = self.store.get_manga("jmcomic", "123456")
        chapters = self.store.chapters(manga_row["id"])
        self.store.update_chapter(chapters[0]["id"], telegraph_url="https://telegra.ph/ch-1")
        self.s3.is_configured.return_value = True
        self.s3.delete_manga_objects = AsyncMock(return_value=4)
        self.telegraph.delete_pages = AsyncMock(return_value=1)
        self.bot.delete_message = AsyncMock()

        _, reply = await self.send("/delall@test_bot")
        summary = reply.edit_text.call_args.args[0]
        self.assertIn("全部内容已移除", summary)
        self.assertIn("1 本", summary)
        self.assertIn("1 篇", summary)
        self.assertIn("1 条", summary)
        self.assertIn("4 个文件", summary)
        self.assertEqual(self.store.list_manga_with_details(), [])

    async def test_access_controls_and_help_menu(self):
        # Unauthorized user
        for cmd in ("/list", "/delall"):
            answer, _ = await self.send(cmd, user_id=9999)
            self.assertIn("仅管理员", answer.call_args.args[0])

        # Group chat ignores debug commands
        for cmd in ("/list", "/delall"):
            answer, _ = await self.send(cmd, user_id=1001, chat_type="supergroup")
            answer.assert_not_awaited()

        # Other bot mention ignored
        for cmd in ("/list@other_bot", "/delall@other_bot"):
            answer, _ = await self.send(cmd, user_id=1001)
            answer.assert_not_awaited()

        # Help text & command menu include both commands
        answer, _ = await self.send("/help")
        help_text = answer.call_args.args[0]
        self.assertIn("/list", help_text)
        self.assertIn("/delall", help_text)

        bot = AsyncMock()
        await configure_commands(bot)
        names = [command.command for command in bot.set_my_commands.call_args.args[0]]
        self.assertIn("list", names)
        self.assertIn("delall", names)
        self.assertIsInstance(bot.set_my_commands.call_args.kwargs["scope"], BotCommandScopeAllPrivateChats)
        deleted_scopes = [type(call.kwargs["scope"]) for call in bot.delete_my_commands.await_args_list]
        self.assertEqual(deleted_scopes, [BotCommandScopeDefault, BotCommandScopeAllGroupChats])


if __name__ == "__main__":
    unittest.main()
