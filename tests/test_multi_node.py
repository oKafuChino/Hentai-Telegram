import io
import os
import tempfile
import time
import unittest
from datetime import UTC, datetime
from pathlib import Path
from unittest.mock import AsyncMock, MagicMock, patch

from aiogram.types import Chat, Message, Update, User
from aiohttp.test_utils import TestClient, TestServer
from PIL import Image

from hentai_telegram.bot.app import create_dispatcher
from hentai_telegram.bot.presentation import describe_batch, describe_task
from hentai_telegram.config import Settings, WorkerNodeSettings
from hentai_telegram.db.store import Store
from hentai_telegram.domain.errors import JobError, LeaseConflictError
from hentai_telegram.domain.models import Chapter, Manga, Page
from hentai_telegram.integrations.telegraph import TelegraphClient
from hentai_telegram.services.channel_push import ChannelPublisher
from hentai_telegram.services.diagnostics import Diagnostics, RecentLogs
from hentai_telegram.services.tasks import TaskService
from hentai_telegram.services.users import UserService
from hentai_telegram.storage.s3 import S3StorageClient
from hentai_telegram.web.server import create_miniapp_app
from hentai_telegram.workers.queue import MasterPublisher, Worker
from hentai_telegram.workers.remote import RemoteWorkerClient, RemoteWorkerRunner
from tests.test_miniapp import build_init_data


def _png_bytes() -> bytes:
    buf = io.BytesIO()
    Image.new("RGB", (12, 12), "white").save(buf, "PNG")
    return buf.getvalue()


def _manga(source: str, source_id: str, chapters_count: int = 1) -> Manga:
    chapters = tuple(
        Chapter(f"{source_id}-ch{i}", i, f"第{i}话")
        for i in range(1, chapters_count + 1)
    )
    return Manga(
        source=source,
        source_id=source_id,
        title=f"{source}-{source_id}",
        authors=("作者测试",),
        tags=("测试标签",),
        chapters=chapters,
    )


class FakeSourceProvider:
    def __init__(self, source: str, *, fail_chapter: str | None = None):
        self.source = source
        self.fail_chapter = fail_chapter
        self.downloaded_chapters: list[str] = []

    async def get_manga(self, ref: str) -> Manga:
        sid = ref.rstrip("/").split("/")[-1]
        return _manga(self.source, sid)

    async def get_pages(self, chapter_id: str):
        return (Page(1, f"{self.source}:{chapter_id}:1"), Page(2, f"{self.source}:{chapter_id}:2"))

    async def download(self, page: Page, destination: Path, max_bytes: int):
        chapter_tag = page.url.split(":")[1]
        if self.fail_chapter and chapter_tag == self.fail_chapter:
            raise JobError("NETWORK", "模拟章节下载失败", retryable=True)
        if chapter_tag not in self.downloaded_chapters:
            self.downloaded_chapters.append(chapter_tag)
        destination.write_bytes(_png_bytes())


class TestMultiNodeConfig(unittest.TestCase):
    def test_master_and_worker_node_settings(self):
        base = {
            "TELEGRAM_BOT_TOKEN": "123456:valid_bot_token_value",
            "TELEGRAM_ALLOWED_USER_IDS": "1001",
            "TELEGRAM_CHANNEL_ID": "-100123456",
        }
        with patch.dict(os.environ, base, clear=True):
            s = Settings.from_env()
            self.assertFalse(s.multi_node_enabled)
            self.assertTrue(s.local_worker_enabled)
            self.assertFalse(s.worker_api_enabled)
            self.assertEqual(s.node_lease_seconds, 120)
            self.assertEqual(s.node_heartbeat_interval, 20)
            self.assertEqual(s.node_dispatch_policy, "affinity")

        with patch.dict(os.environ, {**base, "MULTI_NODE_ENABLED": "true"}, clear=True):
            s = Settings.from_env()
            self.assertTrue(s.multi_node_enabled)
            self.assertTrue(s.worker_api_enabled)

        with (
            patch.dict(os.environ, {**base, "NODE_LEASE_SECONDS": "10"}, clear=True),
            self.assertRaises(ValueError),
        ):
            Settings.from_env()

        with (
            patch.dict(os.environ, {**base, "NODE_DISPATCH_POLICY": "invalid"}, clear=True),
            self.assertRaises(ValueError),
        ):
            Settings.from_env()

        # WorkerNodeSettings works without Bot token or allowed user IDs
        with patch.dict(
            os.environ,
            {
                "MASTER_URL": "https://master.example.com/",
                "WORKER_TOKEN": "secret-worker-token",
                "WORKER_SOURCES": "ex,nh",
                "DOWNLOAD_CONCURRENCY": "4",
            },
            clear=True,
        ):
            ws = WorkerNodeSettings.from_env()
            self.assertEqual(ws.master_url, "https://master.example.com")
            self.assertEqual(ws.capabilities, ("exhentai", "nhentai"))
            self.assertEqual(ws.download_concurrency, 4)


class TestMultiNodeStoreAndScheduler(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.store = Store(self.root / "store.db")

    def tearDown(self):
        self.store.close()
        self.temp.cleanup()

    def test_one_book_per_node_fencing_and_reclaim(self):
        self.store.upsert_node(
            "local", name="主节点", role="master", status="ONLINE",
            capabilities=["jmcomic", "exhentai", "ehentai", "nhentai"], concurrency_limit=1,
        )
        n1, tok1 = self.store.create_worker_node("Tokyo-1", capabilities=["jmcomic", "exhentai"])
        n2, _tok2 = self.store.create_worker_node("US-2", capabilities=["jmcomic", "nhentai"])
        self.store.record_node_heartbeat(n1["id"], worker_capabilities=["jmcomic", "exhentai"])
        self.store.record_node_heartbeat(n2["id"], worker_capabilities=["jmcomic", "nhentai"])

        # Token auth
        auth_ok = self.store.authenticate_worker_token(tok1)
        self.assertIsNotNone(auth_ok)
        self.assertEqual(auth_ok["id"], n1["id"])
        self.assertIsNone(self.store.authenticate_worker_token("wrong-token"))

        t1 = self.store.submit(_manga("jmcomic", "1001"), 1001, 1001)
        t2 = self.store.submit(_manga("nhentai", "2002"), 1001, 1001)
        t3 = self.store.submit(_manga("jmcomic", "3003"), 1001, 1001)

        # Node 1 claims 1 book; a second claim on Node 1 must return None (1 book per node)
        c1 = self.store.claim_task(n1["id"], ["jmcomic", "exhentai"], dispatch_policy="fifo")
        self.assertEqual(c1["id"], t1["id"])
        self.assertIsNone(self.store.claim_task(n1["id"], ["jmcomic", "exhentai"], dispatch_policy="fifo"))

        # Node 2 claims Book 2, Local claims Book 3
        c2 = self.store.claim_task(n2["id"], ["jmcomic", "nhentai"], dispatch_policy="fifo")
        self.assertEqual(c2["id"], t2["id"])
        c3 = self.store.claim_task("local", ["jmcomic", "exhentai", "ehentai", "nhentai"], dispatch_policy="fifo")
        self.assertEqual(c3["id"], t3["id"])

        # Fencing token validation
        with self.assertRaises(LeaseConflictError):
            self.store.renew_task_lease(t1["id"], n1["id"], "stale-token")
        with self.assertRaises(LeaseConflictError):
            self.store.complete_task_download(t1["id"], n2["id"], c1["lease_token"])

        # Expired lease reclaim puts task back to QUEUED and frees node
        with self.store.transaction() as db:
            db.execute("UPDATE tasks SET lease_expires_at=? WHERE id=?", (time.time() - 5, t1["id"]))
        reclaimed = self.store.reclaim_expired_leases()
        self.assertEqual(reclaimed, 1)
        self.assertEqual(self.store.get(t1["id"])["status"], "QUEUED")
        self.assertIsNone(self.store.get(t1["id"])["assigned_node_id"])
        self.assertEqual(self.store.get_node(n1["id"])["active_tasks"], 0)

        # Old lease_token now rejected even if Node 1 wakes up
        with self.assertRaises(LeaseConflictError):
            self.store.renew_task_lease(t1["id"], n1["id"], c1["lease_token"])

        # Rotate token invalidates old token
        _, tok1_new = self.store.rotate_node_token(n1["id"])
        self.assertIsNone(self.store.authenticate_worker_token(tok1))
        self.assertEqual(self.store.authenticate_worker_token(tok1_new)["id"], n1["id"])
        self.assertNotEqual(tok1, tok1_new)

    def test_dispatch_affinity_and_drain_and_recover(self):
        self.store.upsert_node(
            "local", name="主节点", role="master", status="ONLINE",
            capabilities=["jmcomic", "exhentai", "ehentai", "nhentai"], concurrency_limit=1,
        )
        ex_node, _ = self.store.create_worker_node("EX-Node", capabilities=["exhentai"])
        self.store.record_node_heartbeat(ex_node["id"], worker_capabilities=["exhentai"])

        ex_task = self.store.submit(_manga("exhentai", "9001"), 1001, 1001)
        jm_task = self.store.submit(_manga("jmcomic", "9002"), 1001, 1001)

        # Under affinity policy, local generalist yields fresh exhentai task to idle EX-Node and takes jmcomic
        c_local = self.store.claim_task(
            "local", ["jmcomic", "exhentai", "ehentai", "nhentai"], dispatch_policy="affinity"
        )
        self.assertEqual(c_local["id"], jm_task["id"])

        c_ex = self.store.claim_task(ex_node["id"], ["exhentai"], dispatch_policy="affinity")
        self.assertEqual(c_ex["id"], ex_task["id"])

        # Strict mode blocks generalist from taking specialized source even if specialized node is busy
        ex_task_2 = self.store.submit(_manga("exhentai", "9003"), 1001, 1001)
        self.store.complete_task_download(
            jm_task["id"], "local", c_local["lease_token"],
            [{"chapter_id": c_local["chapters"][0]["id"], "image_urls": ["https://img.example.com/1.webp"]}],
        )
        self.assertEqual(self.store.get(jm_task["id"])["status"], "READY_TO_PUBLISH")
        self.assertIsNone(
            self.store.claim_task("local", ["jmcomic", "exhentai", "ehentai", "nhentai"], dispatch_policy="strict")
        )

        # Draining node refuses new claims
        self.store.update_node_config("local", drain_requested=True)
        jm_task_2 = self.store.submit(_manga("jmcomic", "9004"), 1001, 1001)
        self.assertIsNone(
            self.store.claim_task("local", ["jmcomic", "exhentai", "ehentai", "nhentai"], dispatch_policy="fifo")
        )

        # Master recover(multi_node=True): keeps alive remote lease, resets PUBLISHING -> READY_TO_PUBLISH
        pub_claim = self.store.claim_publish_task()
        self.assertEqual(pub_claim["id"], jm_task["id"])
        self.assertEqual(self.store.get(jm_task["id"])["status"], "PUBLISHING")
        self.store.recover(multi_node=True)
        self.assertEqual(self.store.get(jm_task["id"])["status"], "READY_TO_PUBLISH")
        self.assertEqual(self.store.get(ex_task["id"])["status"], "DOWNLOADING")
        self.assertEqual(self.store.get(ex_task["id"])["assigned_node_id"], ex_node["id"])
        self.assertEqual(self.store.get(ex_task_2["id"])["status"], "QUEUED")
        self.assertEqual(self.store.get(jm_task_2["id"])["status"], "QUEUED")

    def test_node_priority_dispatch_and_validation(self):
        self.store.upsert_node(
            "local", name="主节点", role="master", status="ONLINE",
            capabilities=["jmcomic", "exhentai", "ehentai", "nhentai"], concurrency_limit=1,
        )
        high_node, _ = self.store.create_worker_node(
            "High-Node", capabilities=["jmcomic", "exhentai", "ehentai", "nhentai"], priority=20,
        )
        low_node, _ = self.store.create_worker_node(
            "Low-Node", capabilities=["jmcomic", "exhentai", "ehentai", "nhentai"], priority=-10,
        )
        self.store.record_node_heartbeat(high_node["id"], worker_capabilities=["jmcomic", "exhentai", "ehentai", "nhentai"])
        self.store.record_node_heartbeat(low_node["id"], worker_capabilities=["jmcomic", "exhentai", "ehentai", "nhentai"])

        # Ordering: High-Node (20), local (0), Low-Node (-10)
        ordered_ids = [n["id"] for n in self.store.list_nodes()]
        self.assertEqual(ordered_ids, [high_node["id"], "local", low_node["id"]])

        # Validation rejects bool, string, and out-of-range values
        for bad in (True, "10", 101, -101, 1.5):
            with self.assertRaises((ValueError, TypeError)):
                self.store.update_node_config("local", priority=bad)

        # Updating local priority persists across upsert_node
        self.store.update_node_config("local", priority=5)
        self.store.upsert_node(
            "local", name="主节点", role="master", status="ONLINE",
            capabilities=["jmcomic", "exhentai", "ehentai", "nhentai"], concurrency_limit=1,
        )
        self.assertEqual(self.store.get_node("local")["priority"], 5)

        t1 = self.store.submit(_manga("jmcomic", "5001"), 1001, 1001)
        t2 = self.store.submit(_manga("jmcomic", "5002"), 1001, 1001)

        # Lower-priority idle nodes yield fresh tasks to idle High-Node
        self.assertIsNone(
            self.store.claim_task("local", ["jmcomic", "exhentai", "ehentai", "nhentai"], dispatch_policy="fifo")
        )
        self.assertIsNone(
            self.store.claim_task(low_node["id"], ["jmcomic", "exhentai", "ehentai", "nhentai"], dispatch_policy="fifo")
        )

        # High-Node claims t1; once High-Node is busy, local (5) beats Low-Node (-10) for t2
        c1 = self.store.claim_task(high_node["id"], ["jmcomic", "exhentai", "ehentai", "nhentai"], dispatch_policy="fifo")
        self.assertEqual(c1["id"], t1["id"])
        self.assertIsNone(
            self.store.claim_task(low_node["id"], ["jmcomic", "exhentai", "ehentai", "nhentai"], dispatch_policy="fifo")
        )
        c2 = self.store.claim_task("local", ["jmcomic", "exhentai", "ehentai", "nhentai"], dispatch_policy="fifo")
        self.assertEqual(c2["id"], t2["id"])

        # Anti-starvation: after grace window expires, low_node can claim t3 even if High-Node is idle
        with self.store.transaction() as db:
            db.execute("UPDATE tasks SET status='COMPLETED', assigned_node_id=NULL WHERE id IN (?, ?)", (t1["id"], t2["id"]))
        self.store._refresh_node_active_count_tx(self.store.connection, high_node["id"], time.time())
        t3 = self.store.submit(_manga("jmcomic", "5003"), 1001, 1001)
        with self.store.transaction() as db:
            db.execute("UPDATE tasks SET created_at=? WHERE id=?", (time.time() - 30, t3["id"]))
        c3 = self.store.claim_task(low_node["id"], ["jmcomic", "exhentai", "ehentai", "nhentai"], dispatch_policy="fifo")
        self.assertEqual(c3["id"], t3["id"])


class TestMultiNodeEndToEnd(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.store = Store(self.root / "e2e.db")
        self.bot_token = "123456:ABCdefGHIjklMNOpqrSTUvwxYZ"
        self.admins = frozenset({1001})

        with patch.dict(
            os.environ,
            {
                "TELEGRAM_BOT_TOKEN": self.bot_token,
                "TELEGRAM_ALLOWED_USER_IDS": "1001",
                "TELEGRAM_CHANNEL_ID": "-1001234567890",
                "STORAGE_ROOT": str(self.root / "master_storage"),
                "MINIAPP_ENABLED": "true",
                "MINIAPP_PUBLIC_URL": "https://panel.example.com",
                "MULTI_NODE_ENABLED": "true",
                "LOCAL_WORKER_ENABLED": "true",
                "WORKER_API_ENABLED": "true",
                "TELEGRAPH_PUBLISH_DELAY": "0",
                "INSTANT_VIEW_PREWARM_DELAY": "0",
                "IMAGE_OPTIMIZE_ENABLED": "false",
                "TELEGRAPH_COVER_JPEG": "false",
            },
            clear=True,
        ):
            self.settings = Settings.from_env()

        self.jm_provider = FakeSourceProvider("jmcomic")
        self.ex_provider = FakeSourceProvider("exhentai")
        self.telegraph = TelegraphClient(
            api_url="https://api.telegra.ph",
            access_token="master_tg_token",
            token_file=self.root / "telegraph_token.txt",
        )
        self.telegraph.upload_image = AsyncMock(return_value="https://img.example.com/local/p1.png")
        self.telegraph.create_chapter_page = AsyncMock(side_effect=[
            "https://telegra.ph/ch-1",
            "https://telegra.ph/ch-2",
            "https://telegra.ph/ch-3",
        ])
        self.telegraph.create_index_page = AsyncMock(return_value="https://telegra.ph/index")

        self.s3_client = S3StorageClient(
            endpoint_url="https://r2.example.com",
            bucket_name="manga-bucket",
            access_key_id="ak",
            secret_access_key="sk",
            public_url="https://img.example.com",
        )
        self.s3_client.generate_presigned_put_sync = MagicMock(
            side_effect=lambda key, ext, expires_in=900: {
                "upload_url": f"https://presigned.example.com/{key}",
                "public_url": f"https://img.example.com/{key}",
                "object_key": key,
                "headers": {"Content-Type": "image/png"},
                "expires_in": expires_in,
            }
        )
        self.s3_client.upload_json = AsyncMock(return_value="https://img.example.com/manga/_backup/library.json")

        self.bot = MagicMock()
        self.bot.session = AsyncMock()
        self.publisher = ChannelPublisher(self.bot, self.settings.telegram_channel_id, prewarm_delay=0.0)
        self.publisher.publish = AsyncMock(side_effect=[701, 702, 703])

        self.worker = Worker(
            self.store,
            self.jm_provider,
            self.telegraph,
            self.publisher,
            self.settings,
            exhentai_provider=self.ex_provider,
            s3_client=self.s3_client,
        )
        self.master_pub = MasterPublisher(
            self.store,
            self.telegraph,
            self.publisher,
            self.settings,
            s3_client=self.s3_client,
        )
        self.logs = RecentLogs()
        self.users = UserService(self.admins)
        self.diagnostics = Diagnostics(self.users, self.worker, self.logs, self.publisher)
        self.service = TaskService(
            self.store,
            self.jm_provider,
            (),
            self.admins,
            telegraph=self.telegraph,
            s3_client=self.s3_client,
            exhentai_provider=self.ex_provider,
        )

        static_dir = self.root / "static"
        static_dir.mkdir(parents=True, exist_ok=True)
        (static_dir / "index.html").write_text("<html></html>", encoding="utf-8")

        app, _ = create_miniapp_app(
            settings=self.settings,
            store=self.store,
            service=self.service,
            diagnostics=self.diagnostics,
            worker=self.worker,
            publisher=self.publisher,
            bot=self.bot,
            s3_client=self.s3_client,
            storage_root=Path(self.settings.storage_root),
            telegraph=self.telegraph,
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

    async def test_admin_node_api_and_distributed_download_publish(self):
        # 0. One-click install script is publicly served with no secrets
        install_resp = await self.client.get("/worker/install.sh")
        self.assertEqual(install_resp.status, 200)
        self.assertIn("shellscript", install_resp.headers.get("Content-Type", ""))
        script_body = await install_resp.text()
        self.assertIn("hentai-telegram-agent", script_body)
        self.assertIn("openrc-run", script_body)
        self.assertIn("systemctl", script_body)
        self.assertNotIn("docker run", script_body)
        self.assertNotIn(self.bot_token, script_body)

        # 1. Create remote node via Mini App admin API
        create_resp = await self.client.post(
            "/api/v1/nodes",
            headers=self.admin_headers,
            json={"name": "Tokyo-EX", "capabilities": ["exhentai"]},
        )
        self.assertEqual(create_resp.status, 201)
        created = (await create_resp.json())["data"]
        node_id = created["node"]["id"]
        worker_token = created["token"]
        self.assertTrue(worker_token)

        # Worker auth rejects invalid token, rejects admin endpoint with worker token
        bad_hb = await self.client.post(
            "/api/worker/v1/heartbeat",
            headers={"Authorization": "Bearer wrong-token"},
            json={},
        )
        self.assertEqual(bad_hb.status, 401)
        wrong_scope = await self.client.get(
            "/api/v1/nodes",
            headers={"Authorization": f"Bearer {worker_token}"},
        )
        self.assertEqual(wrong_scope.status, 401)

        # 2. Submit 2 books (exhentai + jmcomic)
        t_ex = self.store.submit(_manga("exhentai", "5001"), 1001, 1001)
        t_jm = self.store.submit(_manga("jmcomic", "6001"), 1001, 1001)

        # 3. Remote worker runs 1 cycle: pulls EX book, presigns, PUTs, completes
        worker_settings = WorkerNodeSettings(
            master_url="",
            worker_token=worker_token,
            storage_root=str(self.root / "worker_storage"),
            capabilities=("exhentai",),
            download_concurrency=2,
        )
        put_calls: list[str] = []

        class FakePutResp:
            status = 200
            async def __aenter__(self):
                return self
            async def __aexit__(self, *args):
                return False
            async def text(self):
                return ""

        upload_session = MagicMock()
        upload_session.put = MagicMock(side_effect=lambda url, **kw: (put_calls.append(url), FakePutResp())[1])

        base_url = str(self.client.make_url("/")).rstrip("/")
        remote_client = RemoteWorkerClient(base_url, worker_token, self.client.session)
        runner = RemoteWorkerRunner(
            worker_settings,
            providers={"exhentai": self.ex_provider},
            client=remote_client,
            upload_session=upload_session,
        )
        did_remote = await runner.run_once()
        self.assertTrue(did_remote)
        self.assertEqual(len(put_calls), 2)
        self.assertEqual(self.store.get(t_ex["id"])["status"], "READY_TO_PUBLISH")

        # Remote worker will NOT pull jmcomic (outside its capabilities)
        self.assertFalse(await runner.run_once())

        # 4. Local worker pulls jmcomic and moves it to READY_TO_PUBLISH
        did_local = await self.worker.run_once()
        self.assertTrue(did_local)
        self.assertEqual(self.store.get(t_jm["id"])["status"], "READY_TO_PUBLISH")

        # 5. MasterPublisher publishes both to Telegraph + Telegram Channel
        self.assertTrue(await self.master_pub.run_once())
        self.assertTrue(await self.master_pub.run_once())
        self.assertFalse(await self.master_pub.run_once())

        self.assertEqual(self.store.get(t_ex["id"])["status"], "COMPLETED")
        self.assertEqual(self.store.get(t_jm["id"])["status"], "COMPLETED")
        self.assertEqual(self.store.get(t_ex["id"])["channel_message_id"], 701)
        self.assertEqual(self.store.get(t_jm["id"])["channel_message_id"], 702)

        # 6. Check /api/v1/nodes reflects Tokyo-EX online with prefix and supports priority updates
        nodes_resp = await self.client.get("/api/v1/nodes", headers=self.admin_headers)
        nodes_payload = (await nodes_resp.json())["data"]
        self.assertTrue(nodes_payload["summary"]["multi_node_enabled"])
        tokyo = next(n for n in nodes_payload["nodes"] if n["id"] == node_id)
        self.assertEqual(tokyo["status"], "ONLINE")
        self.assertEqual(tokyo["token_prefix"], worker_token[:8])
        self.assertEqual(tokyo["priority"], 0)

        prio_resp = await self.client.patch(
            f"/api/v1/nodes/{node_id}",
            headers=self.admin_headers,
            json={"priority": 25},
        )
        self.assertEqual(prio_resp.status, 200)
        self.assertEqual((await prio_resp.json())["data"]["node"]["priority"], 25)

        local_prio_resp = await self.client.patch(
            "/api/v1/nodes/local",
            headers=self.admin_headers,
            json={"priority": -5},
        )
        self.assertEqual(local_prio_resp.status, 200)
        self.assertEqual((await local_prio_resp.json())["data"]["node"]["priority"], -5)

        bad_prio_resp = await self.client.patch(
            f"/api/v1/nodes/{node_id}",
            headers=self.admin_headers,
            json={"priority": "high"},
        )
        self.assertEqual(bad_prio_resp.status, 400)

        ordered_resp = await self.client.get("/api/v1/nodes", headers=self.admin_headers)
        ordered_ids = [n["id"] for n in (await ordered_resp.json())["data"]["nodes"]]
        self.assertEqual(ordered_ids[0], node_id)

        # 7. Disable, rotate token, and delete node
        patch_resp = await self.client.patch(
            f"/api/v1/nodes/{node_id}",
            headers=self.admin_headers,
            json={"enabled": False},
        )
        self.assertEqual((await patch_resp.json())["data"]["node"]["status"], "DISABLED")
        disabled_hb = await self.client.post(
            "/api/worker/v1/heartbeat",
            headers={"Authorization": f"Bearer {worker_token}"},
            json={},
        )
        self.assertEqual(disabled_hb.status, 403)

        del_resp = await self.client.delete(f"/api/v1/nodes/{node_id}", headers=self.admin_headers)
        self.assertEqual(del_resp.status, 200)

    async def test_chapter_checkpoint_resume_and_cancellation(self):
        _node, token = self.store.create_worker_node("Resume-Node", capabilities=["jmcomic"])
        t = self.store.submit(_manga("jmcomic", "7001", chapters_count=2), 1001, 1001)

        # Provider fails on ch2 during first node run (after ch1 succeeds & checkpoints)
        failing_provider = FakeSourceProvider("jmcomic", fail_chapter="7001-ch2")
        ws = WorkerNodeSettings(
            master_url="",
            worker_token=token,
            storage_root=str(self.root / "w_resume"),
            capabilities=("jmcomic",),
        )

        class FakePutResp:
            status = 200
            async def __aenter__(self):
                return self
            async def __aexit__(self, *args):
                return False
            async def text(self):
                return ""

        upload_session = MagicMock()
        upload_session.put = MagicMock(return_value=FakePutResp())
        base_url = str(self.client.make_url("/")).rstrip("/")
        remote_client = RemoteWorkerClient(base_url, token, self.client.session)

        runner1 = RemoteWorkerRunner(
            ws, providers={"jmcomic": failing_provider}, client=remote_client, upload_session=upload_session,
        )
        await runner1.run_once()
        row_after_fail = self.store.get(t["id"])
        self.assertEqual(row_after_fail["status"], "RETRY_WAIT")

        # Force next_at ready and run second worker with healthy provider
        self.store.update(t["id"], next_at=time.time() - 1)
        healthy_provider = FakeSourceProvider("jmcomic")
        runner2 = RemoteWorkerRunner(
            ws, providers={"jmcomic": healthy_provider}, client=remote_client, upload_session=upload_session,
        )
        self.assertTrue(await runner2.run_once())
        # Chapter 1 was checkpointed, so healthy_provider ONLY downloaded Chapter 2!
        self.assertEqual(healthy_provider.downloaded_chapters, ["7001-ch2"])
        self.assertEqual(self.store.get(t["id"])["status"], "READY_TO_PUBLISH")

        # Cancellation propagation test
        t_cancel = self.store.submit(_manga("jmcomic", "7002"), 1001, 1001)
        claimed = await remote_client.claim_task(["jmcomic"])
        self.assertEqual(claimed["task"]["id"], t_cancel["id"])
        self.service.cancel(t_cancel["id"], 1001)
        prog = await remote_client.report_progress(t_cancel["id"], claimed["task"]["lease_token"])
        self.assertTrue(prog["cancel_requested"])
        await remote_client.fail_task(
            t_cancel["id"], claimed["task"]["lease_token"],
            error_code="CANCELLED", error="已取消", cancelled=True,
        )
        self.assertEqual(self.store.get(t_cancel["id"])["status"], "CANCELLED")

    async def test_bot_nodes_command_and_presentation(self):
        self.store.upsert_node("local", name="主节点 (Local)", role="master", capabilities=["jmcomic"])
        n, _ = self.store.create_worker_node("Tokyo-<01>", capabilities=["exhentai"])
        self.store.record_node_heartbeat(n["id"], worker_capabilities=["exhentai"])
        t = self.store.submit(_manga("exhentai", "8888"), 1001, 1001)
        claimed = self.store.claim_task(n["id"], ["exhentai"])
        self.assertEqual(claimed["id"], t["id"])

        task_view = self.store.tasks(limit=5)[0]
        html_task = describe_task(task_view)
        self.assertIn("Tokyo-&lt;01&gt;", html_task)

        batch_html, has_active = describe_batch(
            [{"state": "queued", "task_id": t["id"], "source": "exhentai", "source_id": "8888"}],
            self.store.get_tasks_by_ids([t["id"]]),
        )
        self.assertTrue(has_active)
        self.assertIn("Tokyo-&lt;01&gt;", batch_html)

        dispatcher = create_dispatcher(
            self.service,
            self.diagnostics,
            self.publisher,
            self.admins,
            miniapp_url="https://panel.example.com",
        )
        msg = Message(
            message_id=21,
            date=datetime.now(UTC),
            chat=Chat(id=1001, type="private"),
            from_user=User(id=1001, is_bot=False, first_name="Admin"),
            text="/nodes",
        )
        with patch.object(Message, "answer", new_callable=AsyncMock) as answer_mock:
            await dispatcher.feed_update(self.bot, Update(update_id=21, message=msg))
        reply_text = answer_mock.call_args.args[0]
        self.assertIn("Tokyo-&lt;01&gt;", reply_text)
        self.assertIn("8888", reply_text)


if __name__ == "__main__":
    unittest.main()
