import asyncio
import io
import socket
import ssl
import tempfile
import unittest
from contextlib import asynccontextmanager
from datetime import UTC, datetime
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch

import aiohttp
from aiogram import Bot
from aiogram.types import Chat, Message, Update, User
from aiohttp.client_reqrep import ConnectionKey
from PIL import Image

from hentai_telegram.bot.app import create_dispatcher
from hentai_telegram.config import Settings
from hentai_telegram.db.store import Store
from hentai_telegram.domain.errors import JobError
from hentai_telegram.domain.models import Chapter, Manga, Page
from hentai_telegram.providers.ehentai import EHentaiProvider, _describe_network_error
from hentai_telegram.providers.exhentai import ExHentaiProvider
from hentai_telegram.providers.reference import parse_exhentai_reference, parse_gallery_reference
from hentai_telegram.services.tasks import TaskService
from hentai_telegram.workers.queue import Worker

GALLERY = "https://exhentai.org/g/123456/0123456789/"
PAGE_ONE = "https://exhentai.org/s/1111111111/123456-1"
PAGE_TWO = "https://exhentai.org/s/2222222222/123456-2"
IMAGE_ONE = "https://images.hath.network:34567/h/first.png"
IMAGE_TWO = "https://images.hath.network:34567/h/second.png"
COOKIES = "ipb_member_id=123; ipb_pass_hash=sample; igneous=sample"
PUBLIC_GALLERY = GALLERY.replace("exhentai.org", "e-hentai.org")


def gallery_html(page_url):
    return (
        '<h1 id="gn">Gallery &amp; preview</h1><td class="gdt2">2 pages</td>'
        '<a id="ta_artist:artist">Artist</a>'
        f'<div id="gdt"><div><a href="{page_url}">thumbnail</a></div></div>'
        '<a href="/s/0000000000/123456-2">comment link</a>'
    ).encode()


class MockExSession:
    def __init__(self, host="exhentai.org"):
        image = io.BytesIO()
        Image.new("RGB", (2, 2), "white").save(image, format="PNG")
        self.image = image.getvalue()
        gallery, page_one, page_two = (
            url.replace("exhentai.org", host) for url in (GALLERY, PAGE_ONE, PAGE_TWO)
        )
        self.responses = {
            gallery: (200, "text/html", gallery_html(page_one)),
            f"{gallery}?p=1": (200, "text/html", gallery_html("/s/2222222222/123456-2")),
            page_one: (200, "text/html", f'<img src="{IMAGE_ONE}" id="img">'.encode()),
            page_two: (200, "text/html", f'<img id="img" src="{IMAGE_TWO}">'.encode()),
            IMAGE_ONE: (200, "image/png", self.image),
            IMAGE_TWO: (200, "image/png", self.image),
        }
        self.requests = []

    async def __aenter__(self):
        return self

    async def __aexit__(self, *args):
        pass

    @asynccontextmanager
    async def get(self, url, *, headers, allow_redirects):
        self.requests.append((url, headers, allow_redirects))
        payload = self.responses[url]
        if isinstance(payload, Exception):
            raise payload
        status, content_type, data = payload

        async def iter_chunked(size):
            for offset in range(0, len(data), size):
                yield data[offset:offset + size]

        yield SimpleNamespace(
            status=status, content_type=content_type, content_length=None,
            content=SimpleNamespace(iter_chunked=iter_chunked),
        )


class TestExHentai(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.store = Store(self.root / "test.db")
        self.addCleanup(self.store.close)
        self.http = MockExSession()
        self.provider = ExHentaiProvider(f"{COOKIES}; extra=discarded", timeout=2, max_pages=10)
        sessions = patch.object(self.provider, "_session", return_value=self.http)
        sessions.start()
        self.addCleanup(sessions.stop)
        self.jm = MagicMock(source="jmcomic")
        self.jm.get_manga = AsyncMock(return_value=Manga(
            "jmcomic", "123456", "JM gallery", chapters=(Chapter("123456", 1, "Chapter"),),
        ))
        self.service = TaskService(
            self.store, self.jm, allowed_user_ids=frozenset({1001}), exhentai_provider=self.provider,
        )

    def test_reference_uses_exact_gallery_host_and_path(self):
        self.assertEqual(parse_exhentai_reference(f"{GALLERY}?p=2#item"), ("123456", GALLERY))
        for url in (
            "123456", PAGE_ONE, GALLERY.replace("https:", "http:"),
            GALLERY.replace("exhentai.org", "exhentai.org.example.com"),
            GALLERY.replace("exhentai.org", "user@exhentai.org"),
            GALLERY.replace("exhentai.org", "exhentai.org:8443"),
        ):
            with self.subTest(url=url), self.assertRaises(ValueError):
                parse_exhentai_reference(url)

    async def send_command(self, text, service, *, chat_type="private", user_id=1001):
        bot = Bot("123456:TEST_TOKEN")
        self.addAsyncCleanup(bot.session.close)
        dispatcher = create_dispatcher(service, MagicMock(), MagicMock(), frozenset({1001}))
        reply = SimpleNamespace(message_id=50, edit_text=AsyncMock())
        chat_id = user_id if chat_type == "private" else -1001
        message = Message(
            message_id=1, date=datetime.now(UTC), chat=Chat(id=chat_id, type=chat_type),
            from_user=User(id=user_id, is_bot=False, first_name="Admin"), text=text,
        )
        with patch.object(Message, "answer", new_callable=AsyncMock, return_value=reply) as answer:
            await dispatcher.feed_update(bot, Update(update_id=1, message=message))
        return reply, answer

    async def test_submission_download_and_publish_use_exhentai(self):
        group_reply, group_answer = await self.send_command(f"/ex {GALLERY}?p=1", self.service, chat_type="supergroup")
        group_answer.assert_not_awaited()
        group_reply.edit_text.assert_not_awaited()
        self.assertEqual(self.store.tasks(), [])

        reply, _ = await self.send_command(f"/ex {GALLERY}?p=1", self.service)
        task, = self.store.tasks()
        self.assertEqual(task["status"], "QUEUED")
        self.assertEqual(task["source"], "exhentai")
        self.assertEqual(task["message_id"], 50)
        self.assertIn("EX123456", reply.edit_text.call_args.args[0])
        self.jm.get_manga.assert_not_awaited()
        self.assertEqual(self.store.get_manga("exhentai", "123456")["title"], "Gallery & preview")
        with self.assertRaisesRegex(ValueError, "已有正在处理"):
            await self.service.download_exhentai(GALLERY, 1001, 1001)

        telegraph = MagicMock()
        telegraph.upload_image = AsyncMock(side_effect=["https://example.com/1", "https://example.com/2"])
        telegraph.create_chapter_page = AsyncMock(return_value="https://telegra.ph/example")
        publisher = MagicMock()
        publisher.publish = AsyncMock(return_value=99)
        settings = Settings("token", frozenset({1001}), "@channel", storage_root=str(self.root), telegraph_publish_delay=0.0)
        worker = Worker(self.store, self.jm, telegraph, publisher, settings, exhentai_provider=self.provider)
        self.assertTrue(await worker.run_once())
        self.assertEqual(self.store.get(task["id"])["status"], "COMPLETED")
        self.assertEqual(self.store.get(task["id"])["channel_message_id"], 99)
        self.jm.get_pages.assert_not_called()
        self.assertEqual(publisher.publish.call_args.kwargs["manga"].authors, ("Artist",))
        self.assertEqual(telegraph.create_chapter_page.call_args.kwargs["image_urls"], [
            "https://example.com/1", "https://example.com/2",
        ])
        self.assertEqual([call.args[0] for call in telegraph.s3_client.build_key.call_args_list], [
            "exhentai-123456", "exhentai-123456",
        ])
        for url, headers, redirects in self.http.requests:
            self.assertFalse(redirects)
            if url.startswith("https://exhentai.org/"):
                self.assertEqual(headers.get("Cookie"), COOKIES)
            else:
                self.assertNotIn("Cookie", headers)

        await self.service.download("123456", 1001, 1001)
        s3 = MagicMock(
            delete_manga_objects=AsyncMock(return_value=2),
            upload_json=AsyncMock(return_value="https://r2.test/backup.json"),
        )
        await self.service.delete(GALLERY, 1001, s3_client=s3)
        s3.delete_manga_objects.assert_awaited_once_with("exhentai-123456")
        self.assertIsNone(self.store.get_manga("exhentai", "123456"))
        self.assertIsNotNone(self.store.get_manga("jmcomic", "123456"))

    async def test_eh_command_downloads_anonymously_with_separate_source_id(self):
        public_http = MockExSession("e-hentai.org")
        public_provider = EHentaiProvider(timeout=2, max_pages=10)
        service = TaskService(
            self.store, self.jm, allowed_user_ids=frozenset({1001}),
            exhentai_provider=self.provider, ehentai_provider=public_provider,
        )
        telegraph = MagicMock()
        telegraph.upload_image = AsyncMock(return_value="https://example.com/image")
        telegraph.create_chapter_page = AsyncMock(return_value="https://telegra.ph/example")
        publisher = MagicMock(publish=AsyncMock(return_value=99))
        settings = Settings("token", frozenset({1001}), "@channel", storage_root=str(self.root), telegraph_publish_delay=0.0)
        worker = Worker(
            self.store, self.jm, telegraph, publisher, settings,
            ehentai_provider=public_provider, exhentai_provider=self.provider,
        )

        with patch.object(public_provider, "_session", return_value=public_http):
            reply, _ = await self.send_command(f"/eh {PUBLIC_GALLERY}?p=1", service)
            self.assertIn("EH123456", reply.edit_text.call_args.args[0])
            public_task, = self.store.tasks()
            self.assertEqual(public_task["source"], "ehentai")
            self.assertTrue(await worker.run_once())
            self.assertEqual(self.store.get(public_task["id"])["status"], "COMPLETED")
            with self.assertRaisesRegex(ValueError, "/eh .* force"):
                await service.download_gallery(PUBLIC_GALLERY, 1001, 1001, source="ehentai")

        self.assertIn(f"{PUBLIC_GALLERY}?p=1", [url for url, _, _ in public_http.requests])
        self.assertEqual(telegraph.upload_image.await_count, 2)
        self.assertTrue(all("Cookie" not in headers for _, headers, _ in public_http.requests))
        self.assertEqual(self.http.requests, [])
        self.assertEqual(publisher.publish.call_args.kwargs["manga"].source, "ehentai")
        self.assertEqual([call.args[0] for call in telegraph.s3_client.build_key.call_args_list], [
            "ehentai-123456", "ehentai-123456",
        ])

        await service.download_exhentai(GALLERY, 1001, 1001)
        s3 = MagicMock(
            delete_manga_objects=AsyncMock(return_value=2),
            upload_json=AsyncMock(return_value="https://r2.test/backup.json"),
        )
        await service.delete(PUBLIC_GALLERY, 1001, s3_client=s3)
        s3.delete_manga_objects.assert_awaited_once_with("ehentai-123456")
        self.assertIsNone(self.store.get_manga("ehentai", "123456"))
        self.assertIsNotNone(self.store.get_manga("exhentai", "123456"))

    def test_public_reference_rejects_other_sources_and_hosts(self):
        self.assertEqual(parse_gallery_reference(f"{PUBLIC_GALLERY}?p=1", "ehentai"), ("123456", PUBLIC_GALLERY))
        for url in (GALLERY, PUBLIC_GALLERY.replace("e-hentai.org", "e-hentai.org.example.com")):
            with self.subTest(url=url), self.assertRaises(ValueError):
                parse_gallery_reference(url, "ehentai")

    async def test_eh_reloads_failed_image_through_reader_page(self):
        provider = EHentaiProvider(timeout=2, max_pages=10)
        http = MockExSession("e-hentai.org")
        reader = PAGE_ONE.replace("exhentai.org", "e-hentai.org")
        reload_url = f"{reader}?nl=try-another-node"
        http.responses.update({
            reader: (200, "text/html", (
                f'<img id="img" src="{IMAGE_ONE}">'
                '<a id="loadfail" onclick="return nl(\'try-another-node\')">Reload</a>'
            ).encode()),
            IMAGE_ONE: aiohttp.ServerDisconnectedError(),
            reload_url: (200, "text/html", f'<img id="img" src="{IMAGE_TWO}">'.encode()),
        })
        destination = self.root / "page.part"
        with patch.object(provider, "_session", return_value=http):
            await provider.download(Page(1, reader), destination, 1024)
        self.assertEqual(destination.read_bytes(), http.image)
        self.assertEqual([url for url, _, _ in http.requests], [reader, IMAGE_ONE, reload_url, IMAGE_TWO])
        self.assertEqual(http.requests[-1][1], {"Referer": reader})

    async def test_eh_reports_failed_reload_and_does_not_reload_quota_errors(self):
        provider = EHentaiProvider(timeout=2, max_pages=10)
        http = MockExSession("e-hentai.org")
        reader = PAGE_ONE.replace("exhentai.org", "e-hentai.org")
        reload_url = f"{reader}?nl=node-2"
        http.responses.update({
            reader: (200, "text/html", (
                f'<img id="img" src="{IMAGE_ONE}" onerror="nl(\'node-2\')">'
            ).encode()),
            IMAGE_ONE: (403, "text/plain", b"forbidden"),
            reload_url: (200, "text/html", f'<img id="img" src="{IMAGE_TWO}">'.encode()),
            IMAGE_TWO: aiohttp.ServerDisconnectedError(),
        })
        destination = self.root / "page.part"
        with patch.object(provider, "_session", return_value=http):
            with self.assertRaisesRegex(JobError, "第 1 页重载后仍失败.*图片服务器连接失败") as error:
                await provider.download(Page(1, reader), destination, 1024)
            self.assertTrue(error.exception.retryable)
            self.assertEqual(error.exception.code, "NETWORK")

            http.requests.clear()
            http.responses[IMAGE_ONE] = (509, "text/plain", b"bandwidth exceeded")
            with self.assertRaises(JobError) as error:
                await provider.download(Page(1, reader), destination, 1024)
            self.assertEqual(error.exception.code, "EHENTAI_QUOTA")
            self.assertEqual([request[0] for request in http.requests], [reader, IMAGE_ONE])

    async def test_missing_configuration_and_unauthorized_submission(self):
        missing = ExHentaiProvider("", timeout=2, max_pages=10)
        with self.assertRaises(JobError) as error:
            await missing.get_manga(GALLERY)
        self.assertEqual(error.exception.code, "EXHENTAI_CONFIG")
        with self.assertRaises(ValueError):
            await self.service.download_exhentai(GALLERY, 9999, 9999)
        self.assertEqual(self.http.requests, [])
        self.assertEqual(self.store.tasks(), [])

    async def test_download_rejects_untrusted_media_and_removes_oversized_partial(self):
        pages = (Page(1, PAGE_ONE),)
        stage = self.root / "stage"
        stage.mkdir()
        with self.assertRaises(JobError) as error:
            await self.provider.download_batch(pages, stage, 1000, 100, len(self.http.image) - 1)
        self.assertEqual(error.exception.code, "SIZE_LIMIT")
        self.assertEqual(list(stage.iterdir()), [])

        self.http.requests.clear()
        self.http.responses[PAGE_ONE] = (200, "text/html", b'<img id="img" src="https://example.com/1.png">')
        with self.assertRaises(JobError) as error:
            await self.provider.download_batch(pages, stage, 1000, 100, 1000)
        self.assertEqual(error.exception.code, "EXHENTAI_IMAGE")
        self.assertEqual([request[0] for request in self.http.requests], [PAGE_ONE])

    async def test_eh_chains_multiple_nl_reloads_and_stops_on_repeated_token(self):
        provider = EHentaiProvider(timeout=2, max_pages=10)
        http = MockExSession("e-hentai.org")
        reader = PAGE_ONE.replace("exhentai.org", "e-hentai.org")
        reload_one = f"{reader}?nl=node-1"
        reload_two = f"{reader}?nl=node-2"
        image_three = "https://images.hath.network:34567/h/third.png"
        http.responses.update({
            reader: (200, "text/html", (
                f'<img id="img" src="{IMAGE_ONE}" onerror="nl(\'node-1\')">'
            ).encode()),
            IMAGE_ONE: aiohttp.ServerDisconnectedError(),
            reload_one: (200, "text/html", (
                f'<img id="img" src="{IMAGE_TWO}" onerror="nl(\'node-2\')">'
            ).encode()),
            IMAGE_TWO: (503, "text/plain", b"busy"),
            reload_two: (200, "text/html", f'<img id="img" src="{image_three}">'.encode()),
            image_three: (200, "image/png", http.image),
        })
        destination = self.root / "page.part"
        with patch.object(provider, "_session", return_value=http):
            await provider.download(Page(1, reader), destination, 1024)
        self.assertEqual(destination.read_bytes(), http.image)
        self.assertEqual(
            [url for url, _, _ in http.requests],
            [reader, IMAGE_ONE, reload_one, IMAGE_TWO, reload_two, image_three],
        )

        # Repeated reload token must stop immediately rather than looping infinitely.
        http.requests.clear()
        http.responses[reload_two] = (
            200, "text/html", f'<img id="img" src="{image_three}" onerror="nl(\'node-1\')">'.encode(),
        )
        http.responses[image_three] = aiohttp.ServerDisconnectedError()
        with patch.object(provider, "_session", return_value=http), self.assertRaisesRegex(
            JobError, "第 1 页重载后仍失败.*图片服务器连接失败.*ServerDisconnectedError",
        ):
            await provider.download(Page(1, reader), destination, 1024)
        self.assertEqual(
            [url for url, _, _ in http.requests],
            [reader, IMAGE_ONE, reload_one, IMAGE_TWO, reload_two, image_three],
        )

    async def test_eh_session_defaults_and_real_fallback_connection_recovery(self):
        provider = EHentaiProvider(timeout=5, max_pages=10)
        session = provider._session()
        try:
            self.assertTrue(session.trust_env)
            self.assertIn("Mozilla/5.0", session.headers["User-Agent"])
            self.assertIsInstance(session.cookie_jar, aiohttp.DummyCookieJar)
            self.assertGreaterEqual(session._read_bufsize, 4 * 1024 * 1024)
            self.assertEqual(session.connector._ssl.verify_mode, ssl.CERT_REQUIRED)
            eof_flag = getattr(ssl, "OP_IGNORE_UNEXPECTED_EOF", 0)
            if eof_flag:
                self.assertTrue(session.connector._ssl.options & eof_flag)
        finally:
            await session.close()

        captured_headers: list[str] = []
        attempts = 0
        payload = self.http.image

        async def handle_client(reader, writer):
            nonlocal attempts
            attempts += 1
            raw = await reader.readuntil(b"\r\n\r\n")
            captured_headers.append(raw.decode("latin1"))
            if attempts == 1:
                writer.close()
                await writer.wait_closed()
                return
            writer.write(
                f"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {len(payload)}\r\n"
                "Connection: close\r\n\r\n".encode("ascii") + payload
            )
            await writer.drain()
            writer.close()
            await writer.wait_closed()

        server = await asyncio.start_server(handle_client, "127.0.0.1", 0)
        port = server.sockets[0].getsockname()[1]

        async def close_server():
            server.close()
            await server.wait_closed()

        self.addAsyncCleanup(close_server)

        image_url = f"http://127.0.0.1:{port}/h/test.png"
        referer = PAGE_ONE.replace("exhentai.org", "e-hentai.org")
        destination = self.root / "fallback.part"
        ex_provider = ExHentaiProvider(COOKIES, timeout=5, max_pages=10)

        async def run_stream(active_session):
            async with ex_provider._get(active_session, image_url, stage="image", referer=referer) as resp:
                from hentai_telegram.providers.http_download import stream_image
                return await stream_image(resp, destination, 1024, ex_provider.name)

        async with ex_provider._session() as real_session:
            with patch("hentai_telegram.providers.ehentai._fallback_family", return_value=socket.AF_INET):
                written = await ex_provider._with_fallback(real_session, run_stream)

        self.assertEqual(written, len(payload))
        self.assertEqual(destination.read_bytes(), payload)
        self.assertEqual(attempts, 2)
        self.assertIn("User-Agent: Mozilla/5.0", captured_headers[1])
        self.assertIn(f"Referer: {referer}", captured_headers[1])
        self.assertNotIn("Cookie:", captured_headers[1])

    def test_describe_network_error_strips_urls(self):
        key = ConnectionKey("node.hath.network", 443, True, True, None, None, None)
        conn_err = aiohttp.ClientConnectorError(key, OSError(111, "Connection refused"))
        self.assertEqual(_describe_network_error(conn_err), "ClientConnectorError: [Errno 111] Connection refused")
        cert_err = aiohttp.ClientConnectorCertificateError(
            key, ssl.SSLCertVerificationError(1, "certificate verify failed: https://secret.example/token"),
        )
        summary = _describe_network_error(cert_err)
        self.assertIn("ClientConnectorCertificateError", summary)
        self.assertNotIn("secret.example", summary)

        payload_err = aiohttp.ClientPayloadError(
            "Response payload is not completed: <ContentLengthError: 400, "
            "message='Not enough data to satisfy content length header (received 123 of 456 bytes).'>"
        )
        self.assertIn("(received 123 of 456 bytes)", _describe_network_error(payload_err))

    async def test_eh_requests_fallback_resumes_truncated_payload_with_range(self):
        payload = self.http.image
        split = len(payload) // 2
        seen_headers: list[str] = []
        calls = 0

        async def handle_client(reader, writer):
            nonlocal calls
            calls += 1
            raw = await reader.readuntil(b"\r\n\r\n")
            text = raw.decode("latin1")
            seen_headers.append(text)
            if calls <= 2:
                # Truncate both primary and aiohttp-fallback transfers before Content-Length completes.
                writer.write(
                    f"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {len(payload)}\r\n"
                    "Connection: close\r\n\r\n".encode("ascii") + payload[:split]
                )
            elif "Range: bytes=" in text:
                writer.write(
                    f"HTTP/1.1 206 Partial Content\r\nContent-Type: image/png\r\n"
                    f"Content-Range: bytes {split}-{len(payload) - 1}/{len(payload)}\r\n"
                    f"Content-Length: {len(payload) - split}\r\nConnection: close\r\n\r\n".encode("ascii")
                    + payload[split:]
                )
            else:
                writer.write(
                    f"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {len(payload)}\r\n"
                    "Connection: close\r\n\r\n".encode("ascii") + payload[:split]
                )
            await writer.drain()
            writer.close()
            await writer.wait_closed()

        server = await asyncio.start_server(handle_client, "127.0.0.1", 0)
        port = server.sockets[0].getsockname()[1]

        async def close_server():
            server.close()
            await server.wait_closed()

        self.addAsyncCleanup(close_server)

        image_url = f"https://images.hath.network:{port}/h/test.png"
        local_url = f"http://127.0.0.1:{port}/h/test.png"
        reader = PAGE_ONE.replace("exhentai.org", "e-hentai.org")
        destination = self.root / "resumed.part"
        ex_provider = ExHentaiProvider(COOKIES, timeout=5, max_pages=10)
        html = SimpleNamespace(image=image_url, reload_token="")

        with (
            patch("hentai_telegram.providers.ehentai._media_url", return_value=local_url),
            patch("hentai_telegram.providers.ehentai._fallback_family", return_value=socket.AF_INET),
        ):
            async with ex_provider._session() as real_session:
                written = await ex_provider._fetch_image(real_session, html, reader, destination, 1024)

        self.assertEqual(written, len(payload))
        self.assertEqual(destination.read_bytes(), payload)
        self.assertEqual(calls, 4)
        self.assertIn(f"Range: bytes={split}-", seen_headers[3])
        self.assertIn(f"Referer: {reader}", seen_headers[3])
        self.assertNotIn("Cookie:", seen_headers[3])
