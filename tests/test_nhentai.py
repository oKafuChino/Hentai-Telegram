import io
import json
import unittest
from contextlib import asynccontextmanager
from datetime import UTC, datetime
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch

from aiogram import Bot
from aiogram.types import Chat, Message, Update, User
from PIL import Image

from hentai_telegram.bot.app import create_dispatcher
from hentai_telegram.config import Settings
from hentai_telegram.db.store import Store
from hentai_telegram.domain.errors import JobError
from hentai_telegram.domain.models import Chapter, Manga, Page
from hentai_telegram.providers.nhentai import API, NHentaiProvider
from hentai_telegram.providers.reference import parse_gallery_reference
from hentai_telegram.services.tasks import TaskService
from hentai_telegram.workers.queue import Worker

GALLERY = "https://nhentai.net/g/123456/"
DETAIL = f"{API}/galleries/123456"
CDN = "https://i2.nhentai.net"
PATHS = ("galleries/abcdef/1.png", "galleries/abcdef/2.gif")


class TestNHentai(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.provider = NHentaiProvider(timeout=2, max_pages=10, api_key="sample-key")
        self.gallery = {
            "id": 123456, "media_id": "abcdef", "num_pages": 2,
            "title": {"english": "English title", "japanese": "Japanese title", "pretty": "Short title"},
            "tags": [{"type": "artist", "name": "Artist"}, {"type": "language", "name": "Japanese"}],
            "pages": [{"number": 2, "path": f"/{PATHS[1]}"}, {"number": 1, "path": PATHS[0]}],
        }
        self.responses = {
            DETAIL: (200, "application/json", self.gallery),
            f"{API}/cdn": (200, "application/json", {"image_servers": ["https://example.org", CDN]}),
        }
        for path, image_format in zip(PATHS, ("PNG", "GIF"), strict=True):
            with io.BytesIO() as image, Image.new("RGB", (2, 2), "white") as picture:
                picture.save(image, image_format)
                self.responses[f"{CDN}/{path}"] = (200, f"image/{image_format.lower()}", image.getvalue())
        self.requests = []
        self.enterContext(patch.object(self.provider, "_session", self.session))

    @asynccontextmanager
    async def session(self):
        yield SimpleNamespace(get=self.get)

    @asynccontextmanager
    async def get(self, url, *, headers, allow_redirects):
        self.requests.append((url, headers, allow_redirects))
        status, content_type, body = self.responses[url]
        data = json.dumps(body).encode() if isinstance(body, dict) else body

        async def iter_chunked(size):
            for offset in range(0, len(data), min(16, size)):
                yield data[offset:offset + min(16, size)]

        yield SimpleNamespace(
            status=status, content_type=content_type, content_length=None,
            headers={"Retry-After": "60"}, content=SimpleNamespace(iter_chunked=iter_chunked),
        )

    def test_reference_canonicalization_and_rejection(self):
        for ref in ("123456", GALLERY, "https://NHENTAI.NET:443/g/123456?p=1#page"):
            self.assertEqual(parse_gallery_reference(ref, "nhentai"), ("123456", GALLERY))
        for ref in (
            "00123456", "http://nhentai.net/g/123456", "https://nhentai.net/g/123456/1",
            "https://nhentai.net.example.org/g/123456", "https://user@nhentai.net/g/123456",
        ):
            with self.subTest(ref=ref), self.assertRaises(ValueError):
                parse_gallery_reference(ref, "nhentai")

    async def test_gallery_validation_and_http_retry(self):
        self.gallery["num_pages"] = 11
        with self.assertRaises(JobError) as error:
            await self.provider.get_manga("123456")
        self.assertEqual(error.exception.code, "PAGE_LIMIT")
        self.gallery["num_pages"] = 2
        self.gallery["pages"][1]["path"] = "//example.org/image.png"
        with self.assertRaises(JobError) as error:
            await self.provider.get_pages(GALLERY)
        self.assertEqual(error.exception.code, "NHENTAI_PAGES")
        self.responses[DETAIL] = (429, "application/json", {})
        with self.assertRaises(JobError) as error:
            await self.provider.get_manga("123456")
        self.assertEqual((error.exception.code, error.exception.retryable, error.exception.delay),
                         ("RATE_LIMIT", True, 60))

    async def test_title_falls_back_when_japanese_is_blank(self):
        titles = self.gallery["title"]
        titles["japanese"] = "  "
        self.assertEqual((await self.provider.get_manga(GALLERY)).title, "English title")
        titles["english"] = None
        self.assertEqual((await self.provider.get_manga(GALLERY)).title, "Short title")

    async def test_batch_budget_removes_partial_and_rejects_external_url(self):
        stage = Path(self.enterContext(TemporaryDirectory()))
        pages = await self.provider.get_pages(GALLERY)
        first_size = len(self.responses[pages[0].url][2])
        with self.assertRaises(JobError) as error:
            await self.provider.download_batch(pages, stage, 1024, 100, first_size + 8)
        self.assertEqual(error.exception.code, "SIZE_LIMIT")
        self.assertEqual([f.name for f in stage.iterdir()], ["000001.png"])
        before = list(self.requests)
        with self.assertRaises(JobError):
            await self.provider.download(Page(1, "https://example.org/1.png"), stage / "bad", 1024)
        self.assertEqual(self.requests, before)

    async def test_bot_submission_worker_and_source_isolation(self):
        root = Path(self.enterContext(TemporaryDirectory()))
        store = Store(root / "test.db")
        self.addCleanup(store.close)
        admins = frozenset({1001})
        jm = MagicMock(source="jmcomic", get_manga=AsyncMock(return_value=Manga(
            "jmcomic", "123456", "JM gallery", chapters=(Chapter("123456", 1, "Chapter"),),
        )))
        service = TaskService(store, jm, allowed_user_ids=admins, nhentai_provider=self.provider)
        bot = Bot("123456:TEST_TOKEN")
        self.addAsyncCleanup(bot.session.close)
        dispatcher = create_dispatcher(service, MagicMock(), MagicMock(), admins)
        reply = SimpleNamespace(message_id=50, edit_text=AsyncMock())

        async def send(text, chat_type="private", user_id=1001):
            reply.edit_text.reset_mock()
            message = Message(
                message_id=1, date=datetime.now(UTC),
                chat=Chat(id=user_id if chat_type == "private" else -1001, type=chat_type),
                from_user=User(id=user_id, is_bot=False, first_name="Admin"), text=text,
            )
            with patch.object(Message, "answer", new_callable=AsyncMock, return_value=reply) as answer:
                await dispatcher.feed_update(bot, Update(update_id=1, message=message))
            if not reply.edit_text.call_args:
                return answer.call_args.args[0] if answer.call_args else None
            return reply.edit_text.call_args.args[0]

        self.assertIsNone(await send("/nh 123456", "supergroup"))
        self.assertEqual(store.tasks(), [])
        self.assertIn("仅管理员", await send("/nh 123456", "private", user_id=9999))
        self.assertEqual(store.tasks(), [])

        self.assertIn("NH123456", await send("/nh 123456", "private"))
        task, = store.tasks()
        self.assertEqual(task["source"], "nhentai")
        telegraph = MagicMock(
            upload_image=AsyncMock(side_effect=["https://example.org/1", "https://example.org/2"]),
            create_chapter_page=AsyncMock(return_value="https://telegra.ph/sample"),
        )
        publisher = MagicMock(publish=AsyncMock(return_value=99))
        settings = Settings(
            "token", admins, "@channel", storage_root=str(root), image_optimize_enabled=False, telegraph_publish_delay=0.0,
        )
        worker = Worker(store, jm, telegraph, publisher, settings, nhentai_provider=self.provider)
        self.assertTrue(await worker.run_once())
        self.assertEqual(store.get(task["id"])["status"], "COMPLETED")
        self.assertEqual(publisher.publish.call_args.kwargs["manga"].authors, ("Artist",))
        self.assertEqual([call.args[1].suffix for call in telegraph.upload_image.await_args_list], [".png", ".gif"])
        self.assertEqual([call.args[0] for call in telegraph.s3_client.build_key.call_args_list], ["nhentai-123456"] * 2)
        self.assertIn("/nh 123456 force", await send(GALLERY, "private"))
        self.assertIn("/nh 123456 force", await send(f"/nhentai {GALLERY}", "private"))
        self.assertIsNone(await send(f"/nhentai {GALLERY}", "supergroup"))
        self.assertIn("NH123456", await send(f"{GALLERY} force", "private"))
        self.assertEqual((await service.check(GALLERY, 1001)).title, "Japanese title")
        jm.get_manga.assert_not_awaited()
        self.assertIn("JM123456", await send("123456", "private"))
        tasks = {item["source"]: item for item in store.tasks(active_only=True)}
        service.cancel(tasks["nhentai"]["id"], 1001)
        s3 = MagicMock(
            delete_manga_objects=AsyncMock(return_value=2),
            upload_json=AsyncMock(return_value="https://r2.test/backup.json"),
        )
        await service.delete(GALLERY, 1001, s3_client=s3)
        s3.delete_manga_objects.assert_awaited_once_with("nhentai-123456")
        self.assertIsNone(store.get_manga("nhentai", "123456"))
        self.assertIsNotNone(store.get_manga("jmcomic", "123456"))
        for url, headers, redirects in self.requests:
            self.assertFalse(redirects)
            self.assertEqual(headers.get("Authorization"), "Key sample-key" if url.startswith(API) else None)
