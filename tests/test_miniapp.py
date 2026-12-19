import asyncio
import hashlib
import hmac
import json
import os
import sqlite3
import tempfile
import time
import unittest
from datetime import UTC, datetime
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch
from urllib.parse import urlencode

from aiogram.types import (
    Chat,
    MenuButtonDefault,
    MenuButtonWebApp,
    Message,
    Update,
    User,
)
from aiohttp.test_utils import TestClient, TestServer

from hentai_telegram.bot.app import create_dispatcher, progress_updater
from hentai_telegram.bot.commands import configure_commands, configure_menu_buttons
from hentai_telegram.config import Settings
from hentai_telegram.db.store import Store
from hentai_telegram.domain.models import Chapter, Manga
from hentai_telegram.services.diagnostics import Diagnostics, RecentLogs
from hentai_telegram.services.tasks import TaskService
from hentai_telegram.services.users import UserService
from hentai_telegram.web.auth import InitDataError, validate_init_data
from hentai_telegram.web.server import create_miniapp_app


def build_init_data(
    bot_token: str,
    user: dict,
    *,
    auth_date: int | None = None,
    query_id: str = "AAHdF6IQAAAAAN0XohDhrOrc",
) -> str:
    ts = int(time.time()) if auth_date is None else auth_date
    fields = {
        "auth_date": str(ts),
        "query_id": query_id,
        "user": json.dumps(user, separators=(",", ":"), ensure_ascii=False),
    }
    data_check_string = "\n".join(f"{k}={v}" for k, v in sorted(fields.items()))
    secret_key = hmac.new(b"WebAppData", bot_token.encode("utf-8"), hashlib.sha256).digest()
    sig = hmac.new(secret_key, data_check_string.encode("utf-8"), hashlib.sha256).hexdigest()
    fields["hash"] = sig
    return urlencode(fields)


def _sample_manga(source: str, source_id: str, title: str | None = None) -> Manga:
    return Manga(
        source=source,
        source_id=source_id,
        title=title or f"{source}-{source_id}",
        authors=("作者甲",),
        tags=("标签A", "标签B"),
        chapters=(Chapter(f"{source_id}-c1", 1, "第1话"),),
    )


class TestMiniAppConfigAndAuth(unittest.TestCase):
    def test_miniapp_config_validation(self):
        base = {
            "TELEGRAM_BOT_TOKEN": "123456:valid_bot_token_value",
            "TELEGRAM_ALLOWED_USER_IDS": "1001",
            "TELEGRAM_CHANNEL_ID": "-100123456",
        }
        with patch.dict(os.environ, base, clear=True):
            s = Settings.from_env()
            self.assertFalse(s.miniapp_enabled)
            self.assertEqual(s.miniapp_port, 8080)

        with (
            patch.dict(os.environ, {**base, "MINIAPP_ENABLED": "true"}, clear=True),
            self.assertRaises(ValueError),
        ):
            Settings.from_env()

        with (
            patch.dict(
                os.environ,
                {**base, "MINIAPP_ENABLED": "true", "MINIAPP_PUBLIC_URL": "http://insecure.example.com"},
                clear=True,
            ),
            self.assertRaises(ValueError),
        ):
            Settings.from_env()

        with (
            patch.dict(
                os.environ,
                {**base, "MINIAPP_ENABLED": "true", "MINIAPP_PUBLIC_URL": "https://panel.example.com", "MINIAPP_PORT": "70000"},
                clear=True,
            ),
            self.assertRaises(ValueError),
        ):
            Settings.from_env()

        with patch.dict(
            os.environ,
            {
                **base,
                "MINIAPP_ENABLED": "true",
                "MINIAPP_HOST": "0.0.0.0",
                "MINIAPP_PORT": "8443",
                "MINIAPP_PUBLIC_URL": "https://panel.example.com/",
                "MINIAPP_SEND_BOT_NOTIFICATIONS": "false",
            },
            clear=True,
        ):
            s = Settings.from_env()
            self.assertTrue(s.miniapp_enabled)
            self.assertEqual(s.miniapp_host, "0.0.0.0")
            self.assertEqual(s.miniapp_port, 8443)
            self.assertEqual(s.miniapp_public_url, "https://panel.example.com")
            self.assertFalse(s.miniapp_send_bot_notifications)

    def test_validate_init_data(self):
        token = "123456:ABCdefGHIjklMNOpqrSTUvwxYZ"
        admins = frozenset({1001})
        now = 1_700_000_000.0
        good = build_init_data(token, {"id": 1001, "first_name": "Admin"}, auth_date=int(now - 60))
        res = validate_init_data(good, token, admins, max_age=3600, now=now)
        self.assertEqual(res["user_id"], 1001)

        # Tampered query fails
        with self.assertRaises(InitDataError) as ctx:
            validate_init_data(good.replace("Admin", "Hackr"), token, admins, max_age=3600, now=now)
        self.assertEqual(ctx.exception.status, 401)

        # Expired fails
        expired = build_init_data(token, {"id": 1001}, auth_date=int(now - 7200))
        with self.assertRaises(InitDataError) as ctx:
            validate_init_data(expired, token, admins, max_age=3600, now=now)
        self.assertEqual(ctx.exception.code, "SESSION_EXPIRED")

        # Non-admin fails 403
        guest = build_init_data(token, {"id": 9999, "first_name": "Guest"}, auth_date=int(now - 10))
        with self.assertRaises(InitDataError) as ctx:
            validate_init_data(guest, token, admins, max_age=3600, now=now)
        self.assertEqual(ctx.exception.status, 403)

        # Bot user fails 403
        bot_user = build_init_data(token, {"id": 1001, "is_bot": True}, auth_date=int(now - 10))
        with self.assertRaises(InitDataError) as ctx:
            validate_init_data(bot_user, token, admins, max_age=3600, now=now)
        self.assertEqual(ctx.exception.status, 403)

        # Duplicate keys rejected
        with self.assertRaises(InitDataError):
            validate_init_data(good + "&auth_date=1", token, admins, max_age=3600, now=now)


class TestStoreV22AndQueries(unittest.TestCase):
    def test_v21_migrates_to_v22_and_supports_search_and_nodes(self):
        with tempfile.TemporaryDirectory() as tmp:
            db_path = Path(tmp) / "v21.db"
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
                    pages TEXT, telegraph_url TEXT, telegraph_urls TEXT, status TEXT NOT NULL DEFAULT 'PENDING',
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
                CREATE TABLE batches (
                    id TEXT PRIMARY KEY, user_id INTEGER NOT NULL, chat_id INTEGER NOT NULL,
                    message_id INTEGER, items TEXT NOT NULL, completed INTEGER NOT NULL DEFAULT 0,
                    created_at REAL NOT NULL, updated_at REAL NOT NULL
                );
                PRAGMA user_version=21;
            """)
            conn.close()

            store = Store(db_path)
            try:
                self.assertEqual(store.connection.execute("PRAGMA user_version").fetchone()[0], 22)
                t1 = store.submit(_sample_manga("jmcomic", "101", "100% 恋爱测试_标题"), 1001, 1001)
                store.update_chapter(store.chapters(t1["manga_id"])[0]["id"], telegraph_url="https://telegra.ph/test-1")
                store.update(t1["id"], channel_message_id=501)
                store.finish(t1["id"], "COMPLETED")

                t2 = store.submit(_sample_manga("nhentai", "301", "纯白测试"), 1001, 1001)
                store.finish(t2["id"], "FAILED", "NET", "超时")

                # Display ID search and wildcard escaping
                res_jm = store.search_manga(query="JM101")
                self.assertEqual(res_jm["total"], 1)
                self.assertEqual(res_jm["items"][0]["display_id"], "JM101")

                res_pct = store.search_manga(query="100%")
                self.assertEqual(res_pct["total"], 1)
                res_wild = store.search_manga(query="_标题")
                self.assertEqual(res_wild["total"], 1)

                res_failed = store.search_manga(status="failed")
                self.assertEqual(res_failed["total"], 1)
                self.assertEqual(res_failed["items"][0]["source"], "nhentai")

                stats = store.overview_stats()
                self.assertEqual(stats["manga_total"], 2)
                self.assertEqual(stats["completed_tasks"], 1)
                self.assertEqual(stats["failed_tasks"], 1)

                store.upsert_node("worker-1", name="海外节点", role="worker", capabilities=["exhentai", "nhentai"])
                store.upsert_node("local", name="主节点", role="master", capabilities=["jmcomic"])
                nodes = store.list_nodes()
                self.assertEqual([n["id"] for n in nodes], ["local", "worker-1"])
            finally:
                store.close()


class TestMiniAppApiAndBot(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.store = Store(self.root / "miniapp.db")
        self.bot_token = "123456:ABCdefGHIjklMNOpqrSTUvwxYZ"
        self.admins = frozenset({1001})

        with patch.dict(
            os.environ,
            {
                "TELEGRAM_BOT_TOKEN": self.bot_token,
                "TELEGRAM_ALLOWED_USER_IDS": "1001",
                "TELEGRAM_CHANNEL_ID": "-1001234567890",
                "STORAGE_ROOT": str(self.root / "storage"),
                "MINIAPP_ENABLED": "true",
                "MINIAPP_PUBLIC_URL": "https://panel.example.com",
            },
            clear=True,
        ):
            self.settings = Settings.from_env()

        async def get_jm(source_id):
            return _sample_manga("jmcomic", source_id, f"JM作品-{source_id}")

        async def get_nh(url):
            sid = url.rstrip("/").split("/")[-1]
            return _sample_manga("nhentai", sid, f"NH作品-{sid}")

        self.provider = MagicMock(source="jmcomic", get_manga=AsyncMock(side_effect=get_jm))
        self.nh_provider = MagicMock(source="nhentai", get_manga=AsyncMock(side_effect=get_nh))
        self.telegraph = MagicMock(
            api_url="https://api.telegra.ph",
            access_token="tg_tok",
            token_file=None,
            delete_page=AsyncMock(return_value=True),
        )
        self.s3_client = MagicMock(
            is_configured=MagicMock(return_value=True),
            verify_bucket=MagicMock(return_value={"bucket": "manga", "region": "auto", "public_url": "https://img.example.com"}),
            library_backup_key=MagicMock(return_value="backups/library.json"),
            upload_json=AsyncMock(return_value="https://img.example.com/backups/library.json"),
            delete_manga_objects=AsyncMock(return_value=3),
        )
        self.publisher = MagicMock(
            channel_id="-1001234567890",
            verify_channel=AsyncMock(return_value={"id": -1001234567890, "title": "测试频道", "can_delete_messages": True}),
        )
        self.bot = MagicMock()
        self.bot.send_message = AsyncMock(return_value=SimpleNamespace(message_id=900))
        self.bot.edit_message_text = AsyncMock()
        self.bot.delete_message = AsyncMock()
        self.bot.send_document = AsyncMock()

        self.worker = SimpleNamespace(heartbeat=time.monotonic(), current_task=None, root=self.root)
        self.logs = RecentLogs()
        self.users = UserService(self.admins)
        self.diagnostics = Diagnostics(self.users, self.worker, self.logs, self.publisher)

        self.service = TaskService(
            self.store,
            self.provider,
            (),
            self.admins,
            telegraph=self.telegraph,
            s3_client=self.s3_client,
            nhentai_provider=self.nh_provider,
        )
        self.service.republish_telegraph = AsyncMock(
            return_value={
                "source": "jmcomic",
                "source_id": "101",
                "title": "JM作品-101",
                "new_telegraph_count": 1,
                "new_preview_url": "https://telegra.ph/new-101",
                "new_channel_message_id": 777,
                "deleted_channel_msgs": 1,
                "failed_channel_msgs": 0,
                "deleted_telegraph_count": 1,
            }
        )
        self.updater = MagicMock()
        self.updater.run_update = AsyncMock(return_value={"mode": "git", "updated": False, "new_commit": "abc1234"})

        static_dir = self.root / "static"
        static_dir.mkdir(parents=True, exist_ok=True)
        (static_dir / "index.html").write_text("<html><body>miniapp</body></html>", encoding="utf-8")

        app, _ = create_miniapp_app(
            settings=self.settings,
            store=self.store,
            service=self.service,
            diagnostics=self.diagnostics,
            worker=self.worker,
            publisher=self.publisher,
            bot=self.bot,
            s3_client=self.s3_client,
            storage_root=self.root / "storage",
            telegraph=self.telegraph,
            updater=self.updater,
            static_dir=static_dir,
        )
        self.client = TestClient(TestServer(app))
        await self.client.start_server()
        self.admin_headers = {
            "X-Telegram-Init-Data": build_init_data(self.bot_token, {"id": 1001, "first_name": "Admin"})
        }

    async def asyncTearDown(self):
        await self.client.close()
        self.store.close()
        self.temp.cleanup()

    async def test_auth_headers_and_static_spa(self):
        spa = await self.client.get("/")
        self.assertEqual(spa.status, 200)
        self.assertIn("https://web.telegram.org", spa.headers.get("Content-Security-Policy", ""))
        self.assertNotIn("X-Frame-Options", spa.headers)

        unauth = await self.client.get("/api/v1/me")
        self.assertEqual(unauth.status, 401)

        guest_hdr = {"X-Telegram-Init-Data": build_init_data(self.bot_token, {"id": 2002, "first_name": "Guest"})}
        forbidden = await self.client.get("/api/v1/me", headers=guest_hdr)
        self.assertEqual(forbidden.status, 403)

        ok = await self.client.get("/api/v1/me", headers=self.admin_headers)
        self.assertEqual(ok.status, 200)
        payload = await ok.json()
        self.assertTrue(payload["ok"])
        self.assertEqual(payload["data"]["user"]["id"], 1001)

    async def test_overview_batch_nodes_and_library_workflow(self):
        # 1. Batch preview & async batch creation
        prev_resp = await self.client.post(
            "/api/v1/batches/preview",
            headers=self.admin_headers,
            json={"text": "101\nNH301\nbad line"},
        )
        self.assertEqual(prev_resp.status, 200)
        prev_data = (await prev_resp.json())["data"]
        self.assertEqual(prev_data["valid_count"], 2)
        self.assertEqual(prev_data["invalid_count"], 1)

        create_resp = await self.client.post(
            "/api/v1/batches",
            headers=self.admin_headers,
            json={"text": "101\nNH301", "force": False, "notify_bot": True},
        )
        self.assertEqual(create_resp.status, 202)
        batch_id = (await create_resp.json())["data"]["id"]

        for _ in range(30):
            b_resp = await self.client.get(f"/api/v1/batches/{batch_id}", headers=self.admin_headers)
            batch_data = (await b_resp.json())["data"]
            if batch_data["submit_state"] == "READY":
                break
            await asyncio.sleep(0.05)
        self.assertEqual(batch_data["submit_state"], "READY")
        self.assertEqual(batch_data["stats"]["queued"], 2)

        # Cancel remaining in batch
        cancel_b = await self.client.post(f"/api/v1/batches/{batch_id}/cancel", headers=self.admin_headers)
        self.assertEqual((await cancel_b.json())["data"]["cancelled_count"], 2)

        # 2. Overview
        ov_resp = await self.client.get("/api/v1/overview", headers=self.admin_headers)
        ov_data = (await ov_resp.json())["data"]
        self.assertEqual(ov_data["stats"]["manga_total"], 2)
        self.assertEqual(ov_data["stats"]["cancelled_tasks"], 2)

        # 3. Nodes & probes & logs
        nodes_resp = await self.client.get("/api/v1/nodes", headers=self.admin_headers)
        nodes_data = (await nodes_resp.json())["data"]
        self.assertEqual(nodes_data["nodes"][0]["id"], "local")
        self.assertEqual(nodes_data["nodes"][0]["status"], "ONLINE")

        fake_tg_resp = MagicMock(status=200)
        fake_tg_cm = MagicMock(__aenter__=AsyncMock(return_value=fake_tg_resp), __aexit__=AsyncMock(return_value=False))
        with patch("hentai_telegram.web.node_info.aiohttp.ClientSession.get", return_value=fake_tg_cm):
            probe_resp = await self.client.post("/api/v1/nodes/probes", headers=self.admin_headers, json={"force": True})
        self.assertEqual(probe_resp.status, 200)
        probe_data = (await probe_resp.json())["data"]
        self.assertTrue(probe_data["channel"]["ok"])
        self.assertTrue(probe_data["storage"]["ok"])
        self.assertTrue(probe_data["telegraph"]["ok"])

        import logging
        logging.getLogger("test_miniapp").info("secret=%s status=ok", self.bot_token)
        logs_resp = await self.client.get("/api/v1/logs?level=INFO", headers=self.admin_headers)
        logs_data = (await logs_resp.json())["data"]
        joined = "\n".join(logs_data["lines"])
        self.assertNotIn(self.bot_token, joined)

        # 4. Library list, detail, patch, republish, export, delete, delete-all
        lib_resp = await self.client.get("/api/v1/manga?q=JM101", headers=self.admin_headers)
        lib_data = (await lib_resp.json())["data"]
        self.assertEqual(lib_data["total"], 1)

        patch_resp = await self.client.patch(
            "/api/v1/manga/jmcomic/101",
            headers=self.admin_headers,
            json={"title": "已修改标题", "authors": ["新作者"], "tags": ["标签1", "标签2"]},
        )
        self.assertEqual(patch_resp.status, 200)
        self.assertEqual((await patch_resp.json())["data"]["title"], "已修改标题")

        rp_resp = await self.client.post("/api/v1/manga/jmcomic/101/republish", headers=self.admin_headers)
        self.assertEqual(rp_resp.status, 202)
        rp_job_id = (await rp_resp.json())["data"]["id"]
        await asyncio.sleep(0.05)
        job_resp = await self.client.get(f"/api/v1/jobs/{rp_job_id}", headers=self.admin_headers)
        self.assertEqual((await job_resp.json())["data"]["status"], "COMPLETED")

        exp_resp = await self.client.post("/api/v1/manga/export", headers=self.admin_headers)
        self.assertTrue((await exp_resp.json())["data"]["sent"])
        self.bot.send_document.assert_awaited_once()

        del_resp = await self.client.delete("/api/v1/manga/jmcomic/101", headers=self.admin_headers)
        self.assertEqual(del_resp.status, 200)
        self.assertTrue((await del_resp.json())["data"]["found_in_db"])

        bad_delall = await self.client.post(
            "/api/v1/system/delete-all",
            headers=self.admin_headers,
            json={"confirm_phrase": "NOPE"},
        )
        self.assertEqual(bad_delall.status, 400)

        ok_delall = await self.client.post(
            "/api/v1/system/delete-all",
            headers=self.admin_headers,
            json={"confirm_phrase": "DELETE ALL"},
        )
        self.assertEqual(ok_delall.status, 202)
        delall_job_id = (await ok_delall.json())["data"]["id"]
        await asyncio.sleep(0.05)
        delall_status = await self.client.get(f"/api/v1/jobs/{delall_job_id}", headers=self.admin_headers)
        self.assertEqual((await delall_status.json())["data"]["status"], "COMPLETED")
        self.assertEqual(self.store.count_manga(), 0)

    async def test_bot_panel_command_menu_buttons_and_submitting_batch_updater(self):
        bot = MagicMock()
        bot.set_my_commands = AsyncMock()
        bot.delete_my_commands = AsyncMock()
        bot.set_chat_menu_button = AsyncMock()
        await configure_commands(bot)
        cmd_names = [c.command for c in bot.set_my_commands.call_args.args[0]]
        self.assertIn("panel", cmd_names)

        await configure_menu_buttons(bot, frozenset({1001}), "https://panel.example.com")
        self.assertIsInstance(bot.set_chat_menu_button.call_args.kwargs["menu_button"], MenuButtonWebApp)

        await configure_menu_buttons(bot, frozenset({1001}), "")
        self.assertIsInstance(bot.set_chat_menu_button.call_args.kwargs["menu_button"], MenuButtonDefault)

        # /panel command reply contains WebApp button
        dispatcher = create_dispatcher(
            self.service,
            self.diagnostics,
            self.publisher,
            self.admins,
            miniapp_url="https://panel.example.com",
        )
        msg = Message(
            message_id=10,
            date=datetime.now(UTC),
            chat=Chat(id=1001, type="private"),
            from_user=User(id=1001, is_bot=False, first_name="Admin"),
            text="/panel",
        )
        with patch.object(Message, "answer", new_callable=AsyncMock) as answer_mock:
            await dispatcher.feed_update(bot, Update(update_id=10, message=msg))
        markup = answer_mock.call_args.kwargs["reply_markup"]
        self.assertEqual(markup.inline_keyboard[0][0].web_app.url, "https://panel.example.com")

        # progress_updater keeps SUBMITTING batches and active silent batches open
        submitting_batch = self.store.create_batch(
            1001, 1001, None, [{"raw": "1", "state": "pending", "task_id": None}],
            completed=False, submit_state="SUBMITTING",
        )
        silent_task = self.store.submit(_sample_manga("jmcomic", "555"), 1001, 1001)
        silent_batch = self.store.create_batch(
            1001, 1001, None, [{"raw": "555", "state": "queued", "task_id": silent_task["id"]}],
            completed=False, submit_state="READY",
        )
        updater_task = asyncio.create_task(progress_updater(bot, self.store, "-1001234567890"))
        await asyncio.sleep(0.05)
        updater_task.cancel()
        await asyncio.gather(updater_task, return_exceptions=True)

        self.assertEqual(self.store.get_batch(submitting_batch["id"])["completed"], 0)
        self.assertEqual(self.store.get_batch(silent_batch["id"])["completed"], 0)

        self.store.finish(silent_task["id"], "COMPLETED")
        updater_task = asyncio.create_task(progress_updater(bot, self.store, "-1001234567890"))
        await asyncio.sleep(0.05)
        updater_task.cancel()
        await asyncio.gather(updater_task, return_exceptions=True)
        self.assertEqual(self.store.get_batch(silent_batch["id"])["completed"], 1)


if __name__ == "__main__":
    unittest.main()
