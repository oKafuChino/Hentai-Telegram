import tempfile
import unittest
from datetime import UTC, datetime
from html import unescape
from pathlib import Path
from unittest.mock import AsyncMock, MagicMock, patch

from aiogram import Bot
from aiogram.types import Chat, Message, Update, User

from hentai_telegram.bot.app import create_dispatcher
from hentai_telegram.bot.commands import configure_commands
from hentai_telegram.bot.presentation import describe_manga
from hentai_telegram.db.store import Store
from hentai_telegram.domain.errors import JobError
from hentai_telegram.domain.models import Chapter, Manga
from hentai_telegram.services.tasks import TaskService


def sample_manga(source_id="123456"):
    return Manga(
        source="jmcomic",
        source_id=source_id,
        title="测试 <标题>",
        authors=("作者 A", "作者 B"),
        tags=("标签 & 内容",),
        chapters=(Chapter("100", 1, "第一话"), Chapter("101", 2, "第二话")),
    )


class TestCheckService(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.temp_dir = tempfile.TemporaryDirectory()
        self.store = Store(Path(self.temp_dir.name) / "test.db")
        self.provider = MagicMock(source="jmcomic")
        self.provider.get_manga = AsyncMock(return_value=sample_manga())
        self.service = TaskService(
            self.store, self.provider,
            domains=("example.com",), allowed_user_ids=frozenset({1001}),
        )

    async def asyncTearDown(self):
        self.store.close()
        self.temp_dir.cleanup()

    async def test_checks_supported_references_without_creating_records(self):
        for reference in ("123456", "JM123456", "https://example.com/album/123456"):
            with self.subTest(reference=reference):
                manga = await self.service.check(reference, 1001)
                self.assertEqual(manga, sample_manga())
                self.provider.get_manga.assert_awaited_with("123456")
        self.assertEqual(self.store.tasks(), [])
        self.assertIsNone(self.store.get_manga_with_details("jmcomic", "123456"))
        self.provider.get_pages.assert_not_called()
        self.provider.download.assert_not_called()

    async def test_check_ignores_download_deduplication_and_preserves_records(self):
        task = await self.service.download("123456", 1001, 1001)
        for status in ("QUEUED", "COMPLETED"):
            with self.subTest(status=status):
                if status == "COMPLETED":
                    self.store.finish(task["id"], status)
                before = self.store.get_manga_with_details("jmcomic", "123456")
                await self.service.check("123456", 1001)
                self.assertEqual(
                    self.store.get_manga_with_details("jmcomic", "123456"), before,
                )
                self.assertEqual(len(self.store.tasks()), 1)

    async def test_rejects_unauthorized_or_invalid_requests_before_provider(self):
        for reference, user_id in (
            ("123456", 9999), ("invalid", 1001),
            ("https://other.example/album/123456", 1001),
        ):
            with (
                self.subTest(reference=reference, user_id=user_id),
                self.assertRaises(ValueError),
            ):
                await self.service.check(reference, user_id)
        self.provider.get_manga.assert_not_awaited()

    async def test_provider_failure_does_not_create_task(self):
        self.provider.get_manga.side_effect = JobError("NOT_FOUND", "漫画不存在")
        with self.assertRaisesRegex(JobError, "漫画不存在"):
            await self.service.check("123456", 1001)
        self.assertEqual(self.store.tasks(), [])


class TestCheckPresentation(unittest.TestCase):
    def test_metadata_is_escaped(self):
        text = describe_manga(sample_manga())
        for expected in (
            "测试 &lt;标题&gt;", "JM123456", "作者 A、作者 B",
            "标签 &amp; 内容", "章节数：2", "第一话", "第二话",
        ):
            self.assertIn(expected, text)
        self.assertNotIn("<标题>", text)

    def test_missing_optional_metadata(self):
        text = describe_manga(Manga("jmcomic", "123456", "标题"))
        self.assertIn("作者：未知", text)
        self.assertIn("标签：暂无", text)
        self.assertIn("章节数：0", text)

    def test_long_metadata_is_bounded_without_breaking_html(self):
        text = describe_manga(Manga(
            "jmcomic", "123456", "😀<&" * 200,
            authors=("😀<&" * 200,), tags=("😀<&" * 200,),
            chapters=tuple(Chapter(str(i), i, "😀<&" * 200) for i in range(1, 101)),
        ))
        self.assertIn("章节数：100", text)
        self.assertIn("另有 90 个章节", text)
        self.assertIn("• 10.", text)
        self.assertNotIn("• 11.", text)
        # Telegram counts the message after parsing entities, in UTF-16 units.
        self.assertLess(len(unescape(text).encode("utf-16-le")) // 2, 4096)
        self.assertEqual(text.count("<b>"), text.count("</b>"))


class TestCheckCommand(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.service = MagicMock()
        self.service.check = AsyncMock(return_value=sample_manga())
        self.service.download = AsyncMock()
        self.bot = Bot("123456:TEST_TOKEN")
        self.bot.get_me = AsyncMock(return_value=User(
            id=123456, is_bot=True, first_name="Test", username="test_bot",
        ))
        self.dispatcher = create_dispatcher(
            self.service, MagicMock(), MagicMock(), frozenset({1001}),
        )
        self.reply = MagicMock()
        self.reply.edit_text = AsyncMock()

    async def asyncTearDown(self):
        await self.bot.session.close()

    async def send(self, text, user_id=1001):
        message = Message(
            message_id=1, date=datetime.now(UTC),
            chat=Chat(id=user_id, type="private"),
            from_user=User(id=user_id, is_bot=False, first_name="Admin"), text=text,
        )
        with patch.object(Message, "answer", new_callable=AsyncMock) as answer:
            answer.return_value = self.reply
            await self.dispatcher.feed_update(self.bot, Update(update_id=1, message=message))
        self.service.download.assert_not_awaited()
        return answer

    async def test_check_routes_and_edits_progress_message(self):
        await self.send("/check JM123456")
        self.service.check.assert_awaited_once_with("JM123456", 1001)
        self.reply.edit_text.assert_awaited_once_with(
            describe_manga(sample_manga()), parse_mode="HTML",
        )

    async def test_check_with_bot_mention(self):
        await self.send("/check@test_bot 123456")
        self.service.check.assert_awaited_once_with("123456", 1001)

    async def test_check_addressed_to_other_bot_is_ignored(self):
        answer = await self.send("/check@other_bot 123456")
        self.service.check.assert_not_awaited()
        answer.assert_not_awaited()

    async def test_missing_argument_shows_usage(self):
        answer = await self.send("/check")
        self.assertIn("/check 123456", answer.call_args.args[0])
        self.service.check.assert_not_awaited()

    async def test_unauthorized_user_cannot_check(self):
        answer = await self.send("/check 123456", user_id=9999)
        self.assertIn("仅管理员", answer.call_args.args[0])
        self.service.check.assert_not_awaited()

    async def test_expected_errors_are_escaped(self):
        for error in (ValueError("输入 <无效>"), JobError("NOT_FOUND", "漫画 <不存在>")):
            with self.subTest(error=error):
                self.service.check.side_effect = error
                await self.send("/check 123456")
                text = self.reply.edit_text.call_args.args[0]
                self.assertIn("检查失败", text)
                self.assertIn("&lt;", text)

    async def test_unexpected_error_shows_safe_message(self):
        self.service.check.side_effect = RuntimeError("private provider details")
        with self.assertLogs("hentai_telegram.bot.app", level="ERROR"):
            await self.send("/check 123456")
        text = self.reply.edit_text.call_args.args[0]
        self.assertIn("请稍后重试", text)
        self.assertNotIn("private provider details", text)

    async def test_help_and_registered_menu_include_check(self):
        answer = await self.send("/help")
        self.assertIn("/check", answer.call_args.args[0])
        bot = AsyncMock()
        await configure_commands(bot)
        commands = bot.set_my_commands.call_args.args[0]
        self.assertIn("check", [command.command for command in commands])
