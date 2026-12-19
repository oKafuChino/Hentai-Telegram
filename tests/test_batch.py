import asyncio
import json
import sqlite3
import tempfile
import unittest
from datetime import UTC, datetime
from html import unescape
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch

from aiogram import Bot
from aiogram.exceptions import TelegramBadRequest
from aiogram.methods import EditMessageText
from aiogram.types import CallbackQuery, Chat, Message, Update, User

from hentai_telegram.bot.app import (
    MAX_BATCH_ITEMS,
    create_dispatcher,
    parse_batch_lines,
    progress_updater,
)
from hentai_telegram.bot.commands import configure_commands
from hentai_telegram.bot.presentation import describe_batch
from hentai_telegram.db.store import Store
from hentai_telegram.domain.errors import JobError
from hentai_telegram.domain.models import Chapter, Manga
from hentai_telegram.providers.reference import (
    looks_like_submission_reference,
    resolve_submission_reference,
)
from hentai_telegram.services.tasks import TaskService

EX_URL_1 = "https://exhentai.org/g/101/0123456789/"
EX_URL_2 = "https://exhentai.org/g/102/abcdef0123/"
EH_URL_1 = "https://e-hentai.org/g/201/0123456789/"
EH_URL_2 = "https://e-hentai.org/g/202/abcdef0123/"
NH_URL_1 = "https://nhentai.net/g/301/"


def _manga(source: str, source_id: str, title: str | None = None) -> Manga:
    return Manga(
        source=source,
        source_id=source_id,
        title=title or f"{source}-{source_id}",
        authors=("作者A",),
        chapters=(Chapter(f"{source_id}-c1", 1, "第1话"),),
    )


class TestBatchParsingAndResolution(unittest.TestCase):
    def test_parse_batch_lines_handles_whitespace_and_force_flags(self):
        self.assertEqual(parse_batch_lines(""), ([], False))
        self.assertEqual(parse_batch_lines("  \n \r\n "), ([], False))
        self.assertEqual(
            parse_batch_lines("123456\r\n  JM234567 force \n\nNH345678\n"),
            ([("123456", False), ("JM234567", True), ("NH345678", False)], False),
        )
        self.assertEqual(
            parse_batch_lines("force\n123456\n234567"),
            ([("123456", True), ("234567", True)], True),
        )
        self.assertEqual(
            parse_batch_lines("123456\n234567\n强制"),
            ([("123456", True), ("234567", True)], True),
        )
        self.assertEqual(parse_batch_lines("--force"), ([], True))
        self.assertEqual(parse_batch_lines("111 222"), ([("111 222", False)], False))

    def test_resolve_submission_reference_auto_and_strict(self):
        domains = ("jm.example",)
        self.assertEqual(resolve_submission_reference("123456", domains=domains), ("jmcomic", "123456", "123456"))
        self.assertEqual(resolve_submission_reference("JM123456", domains=domains), ("jmcomic", "123456", "123456"))
        self.assertEqual(
            resolve_submission_reference("https://jm.example/album/789", domains=domains),
            ("jmcomic", "789", "789"),
        )
        self.assertEqual(
            resolve_submission_reference("NH301", domains=domains),
            ("nhentai", "301", NH_URL_1),
        )
        self.assertEqual(
            resolve_submission_reference(f"{NH_URL_1}?p=1", domains=domains),
            ("nhentai", "301", NH_URL_1),
        )
        self.assertEqual(
            resolve_submission_reference(f"{EX_URL_1}?p=2", domains=domains),
            ("exhentai", "101", EX_URL_1),
        )
        self.assertEqual(
            resolve_submission_reference(EH_URL_1, domains=domains),
            ("ehentai", "201", EH_URL_1),
        )
        self.assertEqual(
            resolve_submission_reference("NH301", gallery_source="nhentai"),
            ("nhentai", "301", NH_URL_1),
        )
        self.assertEqual(
            resolve_submission_reference("301", gallery_source="nhentai"),
            ("nhentai", "301", NH_URL_1),
        )

        for bad in ("EX101", "EH201", "111 222", "http://nhentai.net/g/301/", "https://exhentai.org/s/1/1-1"):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                resolve_submission_reference(bad, domains=domains)

        with self.assertRaises(ValueError):
            resolve_submission_reference(NH_URL_1, gallery_source="jmcomic", domains=domains)

    def test_looks_like_submission_reference(self):
        for yes in ("123456", "JM123456", "NH42", EX_URL_1, "https://example.org/album/1"):
            self.assertTrue(looks_like_submission_reference(yes), yes)
        for no in ("", "今天天气不错", "hello world", "force"):
            self.assertFalse(looks_like_submission_reference(no), no)


class TestBatchStoreAndPresentation(unittest.TestCase):
    def test_v20_database_migrates_to_v21_with_batches_table(self):
        with tempfile.TemporaryDirectory() as tmp:
            db_path = Path(tmp) / "legacy.db"
            conn = sqlite3.connect(db_path)
            conn.executescript("""
                CREATE TABLE manga (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    source TEXT NOT NULL, source_id TEXT NOT NULL, title TEXT NOT NULL,
                    authors TEXT NOT NULL DEFAULT '[]', tags TEXT NOT NULL DEFAULT '[]',
                    cover_url TEXT, index_url TEXT, created_at REAL NOT NULL,
                    UNIQUE(source, source_id)
                );
                CREATE TABLE chapters (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    manga_id INTEGER NOT NULL REFERENCES manga(id),
                    source_id TEXT NOT NULL, ordinal INTEGER NOT NULL, title TEXT NOT NULL,
                    pages TEXT, telegraph_url TEXT, status TEXT NOT NULL DEFAULT 'PENDING',
                    UNIQUE(manga_id, source_id)
                );
                CREATE TABLE tasks (
                    id TEXT PRIMARY KEY, manga_id INTEGER NOT NULL REFERENCES manga(id),
                    snapshot TEXT NOT NULL, user_id INTEGER NOT NULL, chat_id INTEGER NOT NULL,
                    message_id INTEGER, channel_message_id INTEGER,
                    status TEXT NOT NULL DEFAULT 'QUEUED', phase TEXT NOT NULL DEFAULT 'queued',
                    attempts INTEGER NOT NULL DEFAULT 0, next_at REAL NOT NULL DEFAULT 0,
                    cancel_requested INTEGER NOT NULL DEFAULT 0, error_code TEXT, error TEXT,
                    progress TEXT NOT NULL DEFAULT '', created_at REAL NOT NULL, updated_at REAL NOT NULL
                );
                CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                INSERT INTO manga(source, source_id, title, created_at) VALUES('jmcomic', '1', 'Existing', 1.0);
                PRAGMA user_version=20;
            """)
            conn.close()

            store = Store(db_path)
            try:
                self.assertGreaterEqual(store.connection.execute("PRAGMA user_version").fetchone()[0], 21)
                self.assertEqual(store.get_manga("jmcomic", "1")["title"], "Existing")
                batch = store.create_batch(1001, 1001, 55, [{"raw": "1", "state": "queued", "task_id": "t1"}])
                self.assertEqual(len(store.active_batches()), 1)
                store.mark_batch_completed(batch["id"])
                self.assertEqual(store.active_batches(), [])
            finally:
                store.close()

    def test_next_task_strict_fifo_tiebreaker(self):
        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp) / "fifo.db")
            try:
                with patch("hentai_telegram.db.store.time.time", return_value=1000.0):
                    t1 = store.submit(_manga("jmcomic", "101"), 1001, 1001)
                    t2 = store.submit(_manga("jmcomic", "102"), 1001, 1001)
                    t3 = store.submit(_manga("jmcomic", "103"), 1001, 1001)
                first = store.next_task()
                self.assertEqual(first["id"], t1["id"])
                store.finish(t1["id"], "COMPLETED")
                self.assertEqual(store.next_task()["id"], t2["id"])
                store.finish(t2["id"], "COMPLETED")
                self.assertEqual(store.next_task()["id"], t3["id"])
            finally:
                store.close()

    def test_describe_batch_escapes_and_bounds_large_payload(self):
        items = []
        tasks_by_id = {}
        for i in range(1, 101):
            tid = f"{i:032x}"
            items.append({
                "raw": str(i),
                "source": "jmcomic",
                "source_id": str(i),
                "title": f"漫画😀<&{i}" * 10,
                "state": "queued",
                "task_id": tid,
                "reason": "",
            })
            status = "DOWNLOADING" if i == 99 else ("FAILED" if i == 100 else "COMPLETED")
            tasks_by_id[tid] = {
                "id": tid,
                "source": "jmcomic",
                "jm_id": str(i),
                "title": f"漫画😀<&{i}" * 10,
                "status": status,
                "progress": "章节 1/1: 正在下载" if status == "DOWNLOADING" else "",
                "error": "失败原因<&>" if status == "FAILED" else None,
                "channel_message_id": 500 + i if status == "COMPLETED" else None,
            }

        text, has_active = describe_batch(items, tasks_by_id, channel_id="-1001234567890")
        self.assertTrue(has_active)
        self.assertIn("JM99", text)
        self.assertIn("JM100", text)
        self.assertIn("&lt;&amp;", text)
        self.assertNotIn("漫画😀<&", text)
        self.assertIn("未展开", text)
        self.assertEqual(text.count("<b>"), text.count("</b>"))
        self.assertEqual(text.count("<code>"), text.count("</code>"))
        self.assertLessEqual(len(text), 4000)
        import re
        plain = unescape(re.sub(r"<[^>]+>", "", text))
        self.assertLessEqual(len(plain.encode("utf-16-le")) // 2, 3800)


class TestBatchBotWorkflow(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.store = Store(self.root / "test.db")

        async def get_jm(source_id):
            if source_id == "999999":
                raise JobError("NOT_FOUND", "漫画不存在")
            return _manga("jmcomic", source_id, f"JM标题-{source_id}")

        async def get_ex(url):
            sid = url.rstrip("/").split("/")[-2]
            return _manga("exhentai", sid, f"EX标题-{sid}")

        async def get_eh(url):
            sid = url.rstrip("/").split("/")[-2]
            return _manga("ehentai", sid, f"EH标题-{sid}")

        async def get_nh(url):
            sid = url.rstrip("/").split("/")[-1]
            return _manga("nhentai", sid, f"NH标题-{sid}")

        self.jm = MagicMock(source="jmcomic", get_manga=AsyncMock(side_effect=get_jm))
        self.ex = MagicMock(source="exhentai", get_manga=AsyncMock(side_effect=get_ex))
        self.eh = MagicMock(source="ehentai", get_manga=AsyncMock(side_effect=get_eh))
        self.nh = MagicMock(source="nhentai", get_manga=AsyncMock(side_effect=get_nh))
        self.admins = frozenset({1001})
        self.service = TaskService(
            self.store,
            self.jm,
            domains=("jm.example",),
            allowed_user_ids=self.admins,
            exhentai_provider=self.ex,
            ehentai_provider=self.eh,
            nhentai_provider=self.nh,
        )
        self.bot = Bot("123456:TEST_TOKEN")
        self.bot.get_me = AsyncMock(
            return_value=User(id=123456, is_bot=True, first_name="Test", username="test_bot")
        )
        self.dispatcher = create_dispatcher(
            self.service,
            MagicMock(),
            MagicMock(),
            self.admins,
            channel_id="-1001234567890",
        )
        self.next_msg_id = 100

    async def asyncTearDown(self):
        await self.bot.session.close()
        self.store.close()
        self.temp.cleanup()

    async def send(self, text: str, *, user_id: int = 1001, chat_type: str = "private"):
        self.next_msg_id += 1
        reply = SimpleNamespace(message_id=self.next_msg_id, edit_text=AsyncMock())
        chat_id = user_id if chat_type == "private" else -1001
        message = Message(
            message_id=self.next_msg_id - 1,
            date=datetime.now(UTC),
            chat=Chat(id=chat_id, type=chat_type),
            from_user=User(id=user_id, is_bot=False, first_name="Admin"),
            text=text,
        )
        with patch.object(Message, "answer", new_callable=AsyncMock, return_value=reply) as answer:
            await self.dispatcher.feed_update(self.bot, Update(update_id=self.next_msg_id, message=message))
        if reply.edit_text.call_args:
            return reply.edit_text.call_args.args[0], answer, reply
        if answer.call_args:
            return answer.call_args.args[0], answer, reply
        return None, answer, reply

    async def send_callback(self, data: str, *, user_id: int = 1001, chat_type: str = "private"):
        chat_id = user_id if chat_type == "private" else -1001
        cb = CallbackQuery(
            id="cb1",
            from_user=User(id=user_id, is_bot=False, first_name="Admin"),
            chat_instance="inst",
            data=data,
            message=Message(
                message_id=1,
                date=datetime.now(UTC),
                chat=Chat(id=chat_id, type=chat_type),
                from_user=User(id=123456, is_bot=True, first_name="Test", username="test_bot"),
                text="batch",
            ),
        )
        with patch.object(CallbackQuery, "answer", new_callable=AsyncMock) as answer:
            await self.dispatcher.feed_update(self.bot, Update(update_id=999, callback_query=cb))
        return answer

    async def test_commands_menu_and_help_include_batch(self):
        bot = AsyncMock()
        await configure_commands(bot)
        names = [cmd.command for cmd in bot.set_my_commands.call_args.args[0]]
        self.assertIn("batch", names)

        help_text, _, _ = await self.send("/help")
        self.assertIn("/batch", help_text)

    async def test_batch_one_step_mixed_sources_dedup_skip_and_errors(self):
        # Pre-seed JM111 as COMPLETED
        done_task = self.store.submit(_manga("jmcomic", "111", "已完成漫画"), 1001, 1001)
        self.store.finish(done_task["id"], "COMPLETED")

        payload = (
            "/batch\n"
            "111\n"          # skipped: already completed
            "222\n"          # queued: JM222
            "JM222\n"        # skipped: duplicate in batch
            "NH301\n"        # queued: NH301
            f"{EX_URL_1}\n"  # queued: EX101
            f"{EH_URL_1}\n"  # queued: EH201
            "999999\n"       # failed: JobError NOT_FOUND
            "EX101"          # failed: EX requires full URL
        )
        text, _, reply = await self.send(payload)
        self.assertIn("共 8 条 | 入队 4 | 跳过 2 | 提交失败 2", text)
        self.assertIn("JM222", text)
        self.assertIn("NH301", text)
        self.assertIn("EX101", text)
        self.assertIn("EH201", text)
        self.assertIn("批内重复", text)
        self.assertIn("漫画不存在", text)

        # In-batch duplicate JM222 did not hit jm.get_manga twice
        self.assertEqual([call.args[0] for call in self.jm.get_manga.await_args_list], ["222", "999999"])
        self.ex.get_manga.assert_awaited_once_with(EX_URL_1)
        self.eh.get_manga.assert_awaited_once_with(EH_URL_1)
        self.nh.get_manga.assert_awaited_once_with(NH_URL_1)

        # Active tasks match queued count and preserve order
        active = list(reversed(self.store.tasks(limit=20, active_only=True)))
        self.assertEqual([(t["source"], t["jm_id"]) for t in active], [
            ("jmcomic", "222"),
            ("nhentai", "301"),
            ("exhentai", "101"),
            ("ehentai", "201"),
        ])
        self.assertTrue(all(t["message_id"] is None for t in active))

        # Inline cancel-batch button attached
        markup = reply.edit_text.call_args.kwargs["reply_markup"]
        self.assertIsNotNone(markup)
        cb_data = markup.inline_keyboard[0][0].callback_data
        self.assertTrue(cb_data.startswith("batch_cancel:"))

    async def test_batch_two_step_interactive_and_cancel_and_reset(self):
        # 1. /batch alone enters batch mode
        prompt, _, _ = await self.send("/batch")
        self.assertIn("每行一个", prompt)

        # 2. /cancel without ID exits batch mode cleanly
        exited, _, _ = await self.send("/cancel")
        self.assertIn("已退出批量下载输入模式", exited)

        # Casual text after exit is ignored
        ignored, answer, _ = await self.send("随便说句话")
        self.assertIsNone(ignored)
        answer.assert_not_awaited()

        # 3. /batch force arms force mode; next message submits with force=True
        done_task = self.store.submit(_manga("jmcomic", "111", "已完成漫画"), 1001, 1001)
        self.store.finish(done_task["id"], "COMPLETED")
        force_prompt, _, _ = await self.send("/batch force")
        self.assertIn("force", force_prompt)
        summary, _, _ = await self.send("111\nNH301")
        self.assertIn("入队 2", summary)
        self.assertIn("JM111", summary)
        self.assertIn("NH301", summary)

        # 4. Another command (/tasks) resets pending batch mode
        await self.send("/batch")
        tasks_reply, _, _ = await self.send("/tasks")
        self.assertIn("当前活动任务", tasks_reply)
        ignored2, answer2, _ = await self.send("不是车牌号")
        self.assertIsNone(ignored2)
        answer2.assert_not_awaited()

        # 5. Expired pending batch does not trap casual text
        with patch("hentai_telegram.bot.app.BATCH_PROMPT_TTL_SECONDS", -1):
            await self.send("/batch")
        expired_reply, expired_answer, _ = await self.send("过期后的普通消息")
        self.assertIsNone(expired_reply)
        expired_answer.assert_not_awaited()

    async def test_batch_works_with_mocked_task_service(self):
        mock_svc = MagicMock()
        mock_svc.download = AsyncMock(return_value={
            "id": "abcdef1234567890",
            "status": "QUEUED",
            "progress": "",
            "snapshot": json.dumps({"source": "jmcomic", "source_id": "123", "title": "Mock JM"}),
        })
        mock_svc.download_gallery = AsyncMock(return_value={
            "id": "1111222233334444",
            "status": "QUEUED",
            "progress": "",
            "snapshot": json.dumps({"source": "nhentai", "source_id": "456", "title": "Mock NH"}),
        })
        dispatcher = create_dispatcher(mock_svc, MagicMock(), MagicMock(), self.admins)
        reply = SimpleNamespace(message_id=77, edit_text=AsyncMock())
        msg = Message(
            message_id=76,
            date=datetime.now(UTC),
            chat=Chat(id=1001, type="private"),
            from_user=User(id=1001, is_bot=False, first_name="Admin"),
            text="/batch\n123\nNH456",
        )
        with patch.object(Message, "answer", new_callable=AsyncMock, return_value=reply):
            await dispatcher.feed_update(self.bot, Update(update_id=76, message=msg))
        text = reply.edit_text.call_args.args[0]
        self.assertIn("Mock JM", text)
        self.assertIn("Mock NH", text)
        self.assertIsNone(reply.edit_text.call_args.kwargs["reply_markup"])

    async def test_multiline_source_commands_and_direct_paste(self):
        # /jm with multiple lines stays strict to jmcomic
        jm_text, _, _ = await self.send(f"/jm\n101\n{NH_URL_1}")
        self.assertIn("入队 1", jm_text)
        self.assertIn("提交失败 1", jm_text)
        self.nh.get_manga.assert_not_awaited()

        # /nh with multiple lines (digits, NH prefix, URL)
        nh_text, _, _ = await self.send("/nh\n301\nNH302\nhttps://nhentai.net/g/303/")
        self.assertIn("入队 3", nh_text)
        self.assertIn("NH301", nh_text)
        self.assertIn("NH302", nh_text)
        self.assertIn("NH303", nh_text)

        # /ex and /eh with multiple lines
        ex_text, _, _ = await self.send(f"/ex\n{EX_URL_1}\n{EX_URL_2}")
        self.assertIn("入队 2", ex_text)
        eh_text, _, _ = await self.send(f"/eh\n{EH_URL_1}\n{EH_URL_2}")
        self.assertIn("入队 2", eh_text)

        # Direct multi-line paste in private chat auto-detects across sources
        direct_text, _, _ = await self.send("201\nhttps://nhentai.net/g/304/")
        self.assertIn("入队 2", direct_text)

        # Direct multi-line casual text is ignored
        casual, answer, _ = await self.send("第一行闲聊\n第二行闲聊")
        self.assertIsNone(casual)
        answer.assert_not_awaited()

    async def test_access_controls_mentions_and_max_limit(self):
        # Non-admin & group blocked
        denied, _, _ = await self.send("/batch\n101\n102", user_id=9999)
        self.assertIn("仅管理员", denied)
        ignored, answer, _ = await self.send("/batch\n101\n102", chat_type="supergroup")
        self.assertIsNone(ignored)
        answer.assert_not_awaited()
        self.assertEqual(self.store.tasks(), [])

        # Wrong bot mention ignored, own mention accepted
        ignored_mention, answer_m, _ = await self.send("/batch@other_bot\n101")
        self.assertIsNone(ignored_mention)
        answer_m.assert_not_awaited()

        ok_mention, _, _ = await self.send("/batch@test_bot\n101")
        self.assertIn("入队 1", ok_mention)

        # Over MAX_BATCH_ITEMS rejected cleanly
        too_many = "\n".join(str(i) for i in range(1, MAX_BATCH_ITEMS + 2))
        over_text, _, _ = await self.send(f"/batch\n{too_many}")
        self.assertIn("超出上限", over_text)

        # Non-admin / group callback blocked
        cb_group = await self.send_callback("batch_cancel:abc", chat_type="supergroup")
        cb_group.assert_not_awaited()
        cb_guest = await self.send_callback("batch_cancel:abc", user_id=9999)
        cb_guest.assert_awaited_once_with("⚠️ 仅管理员可用", show_alert=True)

    async def test_progress_updater_tracks_batch_and_batch_cancel_and_delall(self):
        text, _, reply = await self.send(f"/batch\n101\n{NH_URL_1}")
        self.assertIn("排队中", text)
        markup = reply.edit_text.call_args.kwargs["reply_markup"]
        batch_id = markup.inline_keyboard[0][0].callback_data.split(":", 1)[1]

        batch = self.store.get_batch(batch_id)
        items = json.loads(batch["items"])
        t1_id, t2_id = items[0]["task_id"], items[1]["task_id"]

        # Simulate progress update while t1 is downloading and t2 is queued
        self.store.update(t1_id, status="DOWNLOADING", progress="章节 1/1: 正在下载图片 (1/2)")

        mock_bot = MagicMock()
        mock_bot.edit_message_text = AsyncMock()

        async def run_one_tick():
            task = asyncio.create_task(progress_updater(mock_bot, self.store, "-1001234567890"))
            await asyncio.sleep(0.05)
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)

        await run_one_tick()
        mock_bot.edit_message_text.assert_awaited_once()
        edit_kwargs = mock_bot.edit_message_text.call_args.kwargs
        self.assertIn("正在下载图片 (1/2)", edit_kwargs["text"])
        self.assertIsNotNone(edit_kwargs["reply_markup"])

        # Complete t1, cancel remaining via callback, and finalize t2
        self.store.update(t1_id, channel_message_id=888)
        self.store.finish(t1_id, "COMPLETED")
        cb = await self.send_callback(f"batch_cancel:{batch_id}")
        self.assertIn("1 个未完成任务", cb.call_args.args[0])
        self.assertEqual(self.store.get(t2_id)["status"], "CANCELLED")

        # Next tick updates message to finished, clears markup, and marks batch completed
        mock_bot.edit_message_text.reset_mock()
        await run_one_tick()
        mock_bot.edit_message_text.assert_awaited_once()
        final_kwargs = mock_bot.edit_message_text.call_args.kwargs
        self.assertIn("https://t.me/c/1234567890/888", final_kwargs["text"])
        self.assertIn("已取消", final_kwargs["text"])
        self.assertIsNone(final_kwargs["reply_markup"])
        self.assertEqual(self.store.get_batch(batch_id)["completed"], 1)

        # delall clears batches as well
        await self.service.delete_all(1001)
        self.assertIsNone(self.store.get_batch(batch_id))

    async def test_progress_updater_handles_message_not_modified_and_missing(self):
        await self.send("/batch\n101")
        batch, = self.store.active_batches()
        t1_id = json.loads(batch["items"])[0]["task_id"]
        self.store.finish(t1_id, "COMPLETED")

        mock_bot = MagicMock()
        mock_bot.edit_message_text = AsyncMock(
            side_effect=TelegramBadRequest(
                method=EditMessageText(chat_id=1001, message_id=batch["message_id"], text="x"),
                message="Bad Request: message to edit not found",
            )
        )
        task = asyncio.create_task(progress_updater(mock_bot, self.store, "-1001234567890"))
        await asyncio.sleep(0.05)
        task.cancel()
        await asyncio.gather(task, return_exceptions=True)
        self.assertEqual(self.store.active_batches(), [])


if __name__ == "__main__":
    unittest.main()
