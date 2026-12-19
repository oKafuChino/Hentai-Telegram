import io
import json
import tempfile
import unittest
from datetime import UTC, datetime
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch

from aiogram import Bot
from aiogram.exceptions import TelegramRetryAfter
from aiogram.methods import SendDocument
from aiogram.types import (
    BotCommandScopeAllGroupChats,
    BotCommandScopeAllPrivateChats,
    BotCommandScopeDefault,
    BufferedInputFile,
    Chat,
    Message,
    Update,
    User,
)
from openpyxl import load_workbook

from hentai_telegram.bot.app import create_dispatcher
from hentai_telegram.bot.commands import configure_commands
from hentai_telegram.bot.presentation import build_library_excel, format_library_summary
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

        ex_task = self.store.submit(make_manga("exhentai", "67890", "EX 测试"), 1001, 1001)
        self.store.update(ex_task["id"], channel_message_id=502)
        self.store.finish(ex_task["id"], "COMPLETED")
        ex_row = self.store.get_manga("exhentai", "67890")
        ex_chapters = self.store.chapters(ex_row["id"])
        self.store.update_chapter(ex_chapters[0]["id"], telegraph_url="https://telegra.ph/ex-1")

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
        s3.upload_json = AsyncMock(return_value="https://r2.test/backup.json")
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

    async def test_delete_all_aggregates_channel_delete_failures(self):
        t1 = self.store.submit(make_manga("jmcomic", "10001", "M1"), 1001, 1001)
        self.store.update(t1["id"], channel_message_id=61)
        self.store.finish(t1["id"], "COMPLETED")
        t2 = self.store.submit(make_manga("jmcomic", "10002", "M2"), 1001, 1001)
        self.store.update(t2["id"], channel_message_id=64)
        self.store.finish(t2["id"], "COMPLETED")

        bot = AsyncMock()
        bot.delete_message.side_effect = Exception("Telegram server says - Bad Request: message can't be deleted")
        bot.get_me.return_value = MagicMock(id=42)
        bot.get_chat_member.return_value = MagicMock(status="administrator", can_delete_messages=True)

        res = await self.service.delete_all(1001, bot=bot, channel_id="@loliovo")
        self.assertEqual(res["deleted_manga_count"], 2)
        self.assertEqual(res["deleted_channel_msgs"], 0)
        self.assertEqual(res["failed_channel_msgs"], 2)
        self.assertIn("48", res["channel_delete_reason"])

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

        new_task = await self.service.download("99999", 1001, 1001)
        self.assertEqual(new_task["status"], "QUEUED")


class TestLibraryListExcel(unittest.TestCase):
    def test_format_library_summary_counts_statuses(self):
        summary = format_library_summary([
            {"chapters": [{}], "tasks": [{"status": "COMPLETED"}]},
            {"chapters": [{}, {}], "tasks": [{"status": "DOWNLOADING"}]},
            {"chapters": [{}], "tasks": [{"status": "FAILED"}]},
            {"chapters": [], "tasks": []},
        ])
        self.assertIn("4 本（共 4 个章节）", summary)
        self.assertIn("已完成 1 | 进行中 1 | 失败/取消 1 | 无任务 1", summary)

    def test_build_library_excel_sheets_hyperlinks_and_sanitization(self):
        mangas = [
            {
                "id": 2,
                "source": "exhentai",
                "source_id": "999",
                "title": "=CMD|' /C calc'!A0\x00\x07",
                "authors": json.dumps(["画师A"]),
                "tags": json.dumps([f"tag{i}" for i in range(12)]),
                "index_url": None,
                "created_at": 1700000000.0,
                "chapters": [
                    {
                        "id": 10,
                        "source_id": "https://exhentai.org/g/999/abc/",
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
                    {"id": 1, "source_id": "c1", "ordinal": 1, "title": "第1话", "telegraph_url": "https://telegra.ph/c1", "pages": None, "status": "COMPLETED"},
                    {"id": 2, "source_id": "c2", "ordinal": 2, "title": "第2话", "telegraph_url": None, "pages": None, "status": "PENDING"},
                ],
                "tasks": [
                    {
                        "id": "1111222233334444",
                        "status": "FAILED",
                        "channel_message_id": None,
                        "progress": "",
                        "error": "网络错误 502\x01",
                    }
                ],
            },
        ]

        raw = build_library_excel(mangas, channel_id=-1001234567890)
        wb = load_workbook(io.BytesIO(raw))
        self.assertEqual(wb.sheetnames, ["在库漫画", "章节明细"])

        ws = wb["在库漫画"]
        self.assertEqual(ws.freeze_panes, "A2")
        self.assertIsNotNone(ws.auto_filter.ref)
        self.assertEqual(ws.max_row, 3)

        headers = [ws.cell(1, col).value for col in range(1, ws.max_column + 1)]
        self.assertEqual(headers[:6], ["序号", "漫画ID", "来源", "标题", "作者", "标签"])

        # Row 2: EX999 with formula-prefix title & control char stripped
        self.assertEqual(ws.cell(2, 1).value, 1)
        self.assertEqual(ws.cell(2, 2).value, "EX999")
        self.assertEqual(ws.cell(2, 3).value, "ExHentai")
        title_cell = ws.cell(2, 4)
        self.assertEqual(title_cell.value, "=CMD|' /C calc'!A0")
        self.assertEqual(title_cell.data_type, "s")
        self.assertEqual(ws.cell(2, 7).value, 1)
        self.assertEqual(ws.cell(2, 8).value, 1)
        self.assertEqual(ws.cell(2, 9).value, 2)
        self.assertEqual(ws.cell(2, 11).value, "COMPLETED")
        self.assertEqual(ws.cell(2, 12).hyperlink.target, "https://telegra.ph/ex-999")
        self.assertEqual(ws.cell(2, 13).hyperlink.target, "https://t.me/c/1234567890/88")
        self.assertIn("tag11", ws.cell(2, 6).value)

        # Row 3: JM123456 multi-chapter
        self.assertEqual(ws.cell(3, 2).value, "JM123456")
        self.assertEqual(ws.cell(3, 7).value, 2)
        self.assertEqual(ws.cell(3, 8).value, 1)
        self.assertEqual(ws.cell(3, 12).hyperlink.target, "https://telegra.ph/jm-index")
        self.assertEqual(ws.cell(3, 16).value, "网络错误 502")

        # Sheet 2: Chapter details
        ch_ws = wb["章节明细"]
        self.assertEqual(ch_ws.freeze_panes, "A2")
        self.assertEqual(ch_ws.max_row, 4)
        self.assertEqual(ch_ws.cell(2, 2).value, "EX999")
        self.assertEqual(ch_ws.cell(2, 7).value, 2)
        self.assertEqual(ch_ws.cell(2, 9).hyperlink.target, "https://telegra.ph/ex-999")
        self.assertEqual(ch_ws.cell(3, 2).value, "JM123456")
        self.assertEqual(ch_ws.cell(4, 6).value, "第2话")
        self.assertIsNone(ch_ws.cell(4, 9).hyperlink)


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
        self.s3 = MagicMock(upload_json=AsyncMock(return_value="https://r2.test/backup.json"))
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
        with (
            patch.object(Message, "answer", new_callable=AsyncMock, return_value=reply) as answer,
            patch.object(Message, "answer_document", new_callable=AsyncMock) as answer_doc,
        ):
            await self.dispatcher.feed_update(self.bot, Update(update_id=1, message=message))
        return answer, answer_doc, reply

    async def test_list_command_empty_and_excel_export(self):
        answer, answer_doc, _ = await self.send("/list")
        answer.assert_awaited_once()
        answer_doc.assert_not_awaited()
        self.assertIn("暂无任何漫画", answer.call_args.args[0])

        task = self.store.submit(make_manga("jmcomic", "123456", "在库测试漫画"), 1001, 1001)
        self.store.update(task["id"], channel_message_id=77)
        self.store.finish(task["id"], "COMPLETED")

        answer, answer_doc, _ = await self.send("/list@test_bot")
        answer.assert_not_awaited()
        answer_doc.assert_awaited_once()

        doc = answer_doc.call_args.kwargs["document"]
        self.assertIsInstance(doc, BufferedInputFile)
        self.assertTrue(doc.filename.endswith(".xlsx"))
        caption = answer_doc.call_args.kwargs["caption"]
        self.assertIn("在库总数：1 本", caption)
        self.assertIn("已完成 1", caption)

        wb = load_workbook(io.BytesIO(doc.data))
        self.assertEqual(wb.sheetnames, ["在库漫画", "章节明细"])
        ws = wb["在库漫画"]
        self.assertEqual(ws.cell(2, 2).value, "JM123456")
        self.assertEqual(ws.cell(2, 4).value, "在库测试漫画")
        self.assertEqual(ws.cell(2, 13).hyperlink.target, "https://t.me/c/1234567890/77")

    async def test_list_command_retries_document_on_flood_wait(self):
        t = self.store.submit(make_manga("jmcomic", "123456", "漫画"), 1001, 1001)
        self.store.finish(t["id"], "COMPLETED")

        call_count = 0

        async def flaky_doc(*args, **kwargs):
            nonlocal call_count
            call_count += 1
            if call_count == 1:
                raise TelegramRetryAfter(
                    method=SendDocument(chat_id=1001, document="x"),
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
            patch.object(Message, "answer_document", new_callable=AsyncMock, side_effect=flaky_doc) as answer_doc,
            patch("hentai_telegram.bot.app.asyncio.sleep", new_callable=AsyncMock),
        ):
            await self.dispatcher.feed_update(self.bot, Update(update_id=1, message=message))

        self.assertEqual(answer_doc.await_count, 2)

    async def test_delall_command_empty_active_and_full_flow(self):
        answer, _, reply = await self.send("/delall")
        answer.assert_awaited_once()
        self.assertIn("暂无任何可移除的内容", reply.edit_text.call_args.args[0])

        task = self.store.submit(make_manga("jmcomic", "123456", "活动任务"), 1001, 1001)
        _, _, reply = await self.send("/delall")
        self.assertIn("全部删除失败", reply.edit_text.call_args.args[0])
        self.assertIn("未结束的任务", reply.edit_text.call_args.args[0])

        self.store.update(task["id"], channel_message_id=456)
        self.store.finish(task["id"], "COMPLETED")
        manga_row = self.store.get_manga("jmcomic", "123456")
        chapters = self.store.chapters(manga_row["id"])
        self.store.update_chapter(chapters[0]["id"], telegraph_url="https://telegra.ph/ch-1")
        self.s3.is_configured.return_value = True
        self.s3.delete_manga_objects = AsyncMock(return_value=4)
        self.telegraph.delete_pages = AsyncMock(return_value=1)
        self.bot.delete_message = AsyncMock()

        _, _, reply = await self.send("/delall@test_bot")
        summary = reply.edit_text.call_args.args[0]
        self.assertIn("全部内容已移除", summary)
        self.assertIn("1 本", summary)
        self.assertIn("1 篇", summary)
        self.assertIn("1 条", summary)
        self.assertIn("4 个文件", summary)
        self.assertEqual(self.store.list_manga_with_details(), [])

    async def test_access_controls_and_help_menu(self):
        for cmd in ("/list", "/delall"):
            answer, answer_doc, _ = await self.send(cmd, user_id=9999)
            self.assertIn("仅管理员", answer.call_args.args[0])
            answer_doc.assert_not_awaited()

        for cmd in ("/list", "/delall"):
            answer, answer_doc, _ = await self.send(cmd, user_id=1001, chat_type="supergroup")
            answer.assert_not_awaited()
            answer_doc.assert_not_awaited()

        for cmd in ("/list@other_bot", "/delall@other_bot"):
            answer, answer_doc, _ = await self.send(cmd, user_id=1001)
            answer.assert_not_awaited()
            answer_doc.assert_not_awaited()

        answer, _, _ = await self.send("/help")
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
