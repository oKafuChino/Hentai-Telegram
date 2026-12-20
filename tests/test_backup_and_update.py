import io
import json
import os
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch

from aiogram.types import Chat, Message, Update, User
from botocore.exceptions import ClientError

from hentai_telegram.bot.app import create_dispatcher
from hentai_telegram.bot.commands import configure_commands
from hentai_telegram.config import Settings
from hentai_telegram.db.store import Store
from hentai_telegram.domain.models import Chapter, Manga, Page
from hentai_telegram.services.tasks import TaskService, restore_library_if_empty
from hentai_telegram.services.updater import SelfUpdater
from hentai_telegram.storage.s3 import S3StorageClient, S3StorageError
from hentai_telegram.workers.queue import Worker


class _MemoryS3Client:
    def __init__(self):
        self.objects: dict[str, bytes] = {}
        self.key_prefix = "manga/"
        self.public_url = "https://img.example.com"

    def is_configured(self) -> bool:
        return True

    def library_backup_key(self) -> str:
        return f"{self.key_prefix}_backup/library.json"

    async def upload_json(self, object_key: str, data: dict) -> str:
        self.objects[object_key] = json.dumps(data, ensure_ascii=False).encode("utf-8")
        return f"{self.public_url}/{object_key}"

    async def download_json(self, object_key: str) -> dict | None:
        raw = self.objects.get(object_key)
        if raw is None:
            return None
        return json.loads(raw.decode("utf-8"))


class TestR2LibraryBackupAndUpdate(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.temp_dir = tempfile.TemporaryDirectory()
        self.root = Path(self.temp_dir.name)
        self.store = Store(self.root / "primary.db")
        self.s3 = _MemoryS3Client()
        self.provider = SimpleNamespace(source="jmcomic")
        self.service = TaskService(
            self.store,
            self.provider,
            allowed_user_ids=frozenset({1001}),
            s3_client=self.s3,
        )

    async def asyncTearDown(self):
        self.store.close()
        self.temp_dir.cleanup()

    def _seed_manga(self, store: Store, source_id: str = "123456", title: str = "迁移测试") -> None:
        manga = Manga(
            source="jmcomic",
            source_id=source_id,
            title=title,
            authors=("作者A",),
            tags=("纯爱", "全彩"),
            cover_url="https://img.example.com/cover.jpg",
            chapters=(
                Chapter("c1", 1, "第一话", (Page(1, "https://src/1"), Page(2, "https://src/2"))),
                Chapter("c2", 2, "第二话", (Page(1, "https://src/3"),)),
            ),
        )
        t = store.submit(manga, 1001, 1001, message_id=10)
        store.update(t["id"], channel_message_id=777, progress="已成功发布到频道")
        store.finish(t["id"], "COMPLETED")
        chs = store.chapters(t["manga_id"])
        store.update_chapter(
            chs[0]["id"],
            pages=json.dumps([
                {"number": 1, "url": "https://src/1", "headers": {}},
                {"number": 2, "url": "https://src/2", "headers": {}},
            ]),
            telegraph_url="https://telegra.ph/u1",
            telegraph_urls=json.dumps(["https://telegra.ph/u1", "https://telegra.ph/u2"]),
            status="COMPLETED",
        )
        store.update_chapter(chs[1]["id"], telegraph_url="https://telegra.ph/u3", status="COMPLETED")
        store.update_manga(t["manga_id"], index_url="https://telegra.ph/idx")

    async def test_s3_client_json_upload_and_download(self):
        with patch("boto3.client") as mock_boto:
            mock_client = MagicMock()
            mock_boto.return_value = mock_client
            client = S3StorageClient(
                "https://r2.example.com",
                "bucket",
                "ak",
                "sk",
                public_url="https://img.example.com",
                key_prefix="manga/",
            )
            self.assertEqual(client.library_backup_key(), "manga/_backup/library.json")
            url = await client.upload_json(client.library_backup_key(), {"version": 1, "mangas": []})
            self.assertEqual(url, "https://img.example.com/manga/_backup/library.json")
            put_kwargs = mock_client.put_object.call_args.kwargs
            self.assertEqual(put_kwargs["ContentType"], "application/json; charset=utf-8")
            self.assertEqual(put_kwargs["CacheControl"], "no-store")

            mock_client.get_object.return_value = {"Body": io.BytesIO(b'{"version": 1, "mangas": []}')}
            loaded = await client.download_json(client.library_backup_key())
            self.assertEqual(loaded, {"version": 1, "mangas": []})

            mock_client.get_object.side_effect = ClientError(
                {"Error": {"Code": "NoSuchKey", "Message": "Not found"}},
                "GetObject",
            )
            self.assertIsNone(await client.download_json(client.library_backup_key()))

            mock_client.get_object.side_effect = None
            mock_client.get_object.return_value = {"Body": io.BytesIO(b"not-json")}
            with self.assertRaises(S3StorageError):
                await client.download_json(client.library_backup_key())

    async def test_export_import_roundtrip_and_auto_restore_on_empty_db(self):
        self._seed_manga(self.store, "123456", "完整迁移作品")
        # Also seed an in-flight task to ensure import normalizes it to CANCELLED
        in_flight = Manga("nhentai", "654321", "进行中作品", chapters=(Chapter("nc1", 1, "一"),))
        self.store.submit(in_flight, 1001, 1001)

        backup_res = await self.service.backup_library_to_r2(1001)
        self.assertEqual(backup_res["manga_count"], 2)

        # Fresh database simulates migrated bot startup
        migrated_store = Store(self.root / "migrated.db")
        try:
            self.assertEqual(migrated_store.count_manga(), 0)
            stats = await restore_library_if_empty(migrated_store, self.s3)
            self.assertIsNotNone(stats)
            self.assertEqual(stats["imported_manga"], 2)
            self.assertEqual(migrated_store.count_manga(), 2)

            restored = migrated_store.get_manga_with_details("jmcomic", "123456")
            self.assertEqual(restored["title"], "完整迁移作品")
            self.assertEqual(restored["index_url"], "https://telegra.ph/idx")
            self.assertEqual(restored["tasks"][0]["channel_message_id"], 777)
            self.assertEqual(restored["tasks"][0]["status"], "COMPLETED")
            chs = sorted(restored["chapters"], key=lambda c: c["ordinal"])
            self.assertEqual(json.loads(chs[0]["telegraph_urls"]), ["https://telegra.ph/u1", "https://telegra.ph/u2"])
            self.assertEqual(len(json.loads(chs[0]["pages"])), 2)

            # In-flight task normalized to CANCELLED on restore
            nh_restored = migrated_store.get_manga_with_details("nhentai", "654321")
            self.assertEqual(nh_restored["tasks"][0]["status"], "CANCELLED")
            self.assertEqual(migrated_store.count_active_tasks(), 0)

            # Non-empty DB does not auto-restore again
            self.assertIsNone(await restore_library_if_empty(migrated_store, self.s3))

            # Duplicate import without overwrite skips existing; with overwrite replaces
            migrated_svc = TaskService(migrated_store, self.provider, allowed_user_ids=frozenset({1001}), s3_client=self.s3)
            res_skip = await migrated_svc.restore_library_from_r2(1001, overwrite=False)
            self.assertEqual(res_skip["imported_manga"], 0)
            self.assertEqual(res_skip["skipped_manga"], 2)

            res_over = await migrated_svc.restore_library_from_r2(1001, overwrite=True)
            self.assertEqual(res_over["imported_manga"], 2)
        finally:
            migrated_store.close()

    async def test_worker_and_delete_auto_sync_library_to_r2(self):
        from PIL import Image

        buf = io.BytesIO()
        Image.new("RGB", (8, 8), (0, 128, 255)).save(buf, format="PNG")
        png_bytes = buf.getvalue()

        async def fake_dl(_page, dest: Path, _max_bytes: int):
            dest.write_bytes(png_bytes)

        provider = SimpleNamespace(
            source="jmcomic",
            get_pages=AsyncMock(return_value=(Page(1, "https://img/1.png"),)),
            download=AsyncMock(side_effect=fake_dl),
        )
        manga = Manga("jmcomic", "88888", "自动同步测试", chapters=(Chapter("c1", 1, "一"),))
        self.store.submit(manga, 1001, 1001)
        telegraph = MagicMock(
            s3_client=None,
            upload_image=AsyncMock(return_value="https://img.example.com/1.png"),
            create_chapter_page=AsyncMock(return_value="https://telegra.ph/synced"),
        )
        publisher = MagicMock(bot=MagicMock(delete_message=AsyncMock()), publish=AsyncMock(return_value=99))
        settings = Settings(
            "tok",
            frozenset({1001}),
            "-100123",
            storage_root=str(self.root / "storage"),
            image_optimize_enabled=False,
            telegraph_publish_delay=0.0,
        )
        worker = Worker(self.store, provider, telegraph, publisher, settings, s3_client=self.s3)
        self.assertTrue(await worker.run_once())

        snap_after_complete = json.loads(self.s3.objects[self.s3.library_backup_key()].decode("utf-8"))
        self.assertEqual(snap_after_complete["manga_count"], 1)
        self.assertEqual(snap_after_complete["mangas"][0]["source_id"], "88888")

        await self.service.delete("88888", 1001, bot=publisher.bot, channel_id="-100123")
        snap_after_delete = json.loads(self.s3.objects[self.s3.library_backup_key()].decode("utf-8"))
        self.assertEqual(snap_after_delete["manga_count"], 0)

    async def test_updater_git_flow_and_guards(self):
        repo = self.root / "repo"
        (repo / ".git").mkdir(parents=True)
        (repo / "src" / "hentai_telegram").mkdir(parents=True)

        restart_calls = 0

        def mark_restart():
            nonlocal restart_calls
            restart_calls += 1

        updater = SelfUpdater(self.store, repo_root=repo, request_restart=mark_restart, s3_client=self.s3)

        # 1. Dirty worktree rejected without force; stashed automatically with force
        with (
            patch("hentai_telegram.services.updater.shutil.which", return_value="git"),
            patch(
                "hentai_telegram.services.updater._run_cmd",
                new=AsyncMock(return_value=(0, " M README.md", "")),
            ),
            self.assertRaisesRegex(ValueError, "/update force"),
        ):
            await updater.run_update(chat_id=1001, message_id=1)

        responses_stash_uptodate = [
            (0, " M src/hentai_telegram/main.py", ""),  # git status
            (0, "Saved working directory", ""),         # git stash push
            (0, "origin/main", ""),                     # upstream
            (0, "aaaaaaa1111111", ""),                  # HEAD
            (0, "", ""),                                # fetch
            (0, "aaaaaaa1111111", ""),                  # @{upstream}
        ]
        with (
            patch("hentai_telegram.services.updater.shutil.which", return_value="git"),
            patch(
                "hentai_telegram.services.updater._run_cmd",
                new=AsyncMock(side_effect=responses_stash_uptodate),
            ) as mock_git,
        ):
            res_stash = await updater.run_update(chat_id=1001, message_id=1, force=True)
        self.assertFalse(res_stash["updated"])
        self.assertEqual(mock_git.await_args_list[0].args[0][:3], ["git", "-c", "core.filemode=false"])
        self.assertIn("stash", mock_git.await_args_list[1].args[0])

        # 2. Up-to-date repository returns updated=False
        responses_uptodate = [
            (0, "", ""),                # git status
            (0, "origin/main", ""),     # upstream
            (0, "aaaaaaa1111111", ""),  # rev-parse HEAD
            (0, "", ""),                # git fetch
            (0, "aaaaaaa1111111", ""),  # rev-parse @{upstream}
        ]
        with patch("hentai_telegram.services.updater.shutil.which", return_value="git"), patch(
            "hentai_telegram.services.updater._run_cmd",
            new=AsyncMock(side_effect=responses_uptodate),
        ):
            res = await updater.run_update(chat_id=1001, message_id=1)
        self.assertFalse(res["updated"])
        self.assertFalse(res["restarting"])
        self.assertEqual(restart_calls, 0)

        # 3. Active task blocks without force
        self._seed_manga(self.store, "111", "已完成")
        self.store.submit(Manga("jmcomic", "222", "活动中", chapters=(Chapter("c1", 1, "一"),)), 1001, 1001)
        with self.assertRaisesRegex(ValueError, "/update force"):
            await updater.run_update(chat_id=1001, message_id=1, force=False)

        # 4. Pulls updates, skips pip when running from repo src and deps unchanged, records pending notify
        responses_pull = [
            (0, "", ""),                        # git status
            (0, "origin/main", ""),             # upstream
            (0, "aaaaaaa1111111", ""),          # HEAD
            (0, "", ""),                        # fetch
            (0, "bbbbbbb2222222", ""),          # @{upstream}
            (0, "bbbbbbb Add /rp and /update", ""),  # git log
            (0, "src/hentai_telegram/bot/app.py", ""),  # git diff
            (0, "Fast-forward", ""),            # git pull --ff-only
            (0, "bbbbbbb2222222", ""),          # new HEAD
        ]
        with (
            patch("hentai_telegram.services.updater.shutil.which", return_value="git"),
            patch("hentai_telegram.services.updater._is_running_from_repo_src", return_value=True),
            patch("hentai_telegram.services.updater._run_cmd", new=AsyncMock(side_effect=responses_pull)),
        ):
            res = await updater.run_update(chat_id=1001, message_id=9, force=True)

        self.assertTrue(res["updated"])
        self.assertTrue(res["restarting"])
        self.assertEqual(res["commits"], ["bbbbbbb Add /rp and /update"])
        pending = json.loads(self.store.get_setting("pending_update_notify"))
        self.assertEqual(pending["chat_id"], 1001)
        self.assertEqual(pending["new_commit"], "bbbbbbb")
        self.assertIn(self.s3.library_backup_key(), self.s3.objects)
        updater.trigger_restart()
        self.assertEqual(restart_calls, 1)

        # 5. Non-git environment reports clear message
        no_git_dir = self.root / "docker_app"
        no_git_dir.mkdir()
        no_git_updater = SelfUpdater(self.store, repo_root=no_git_dir)
        with self.assertRaisesRegex(ValueError, "setup_host_updater.sh"):
            await no_git_updater.run_update(chat_id=1001, force=True)

        # 5b. Missing host script in UPDATE_COMMAND gives helpful Docker guidance
        bad_cmd_updater = SelfUpdater(
            self.store,
            repo_root=no_git_dir,
            data_dir=self.root,
            update_command="bash /opt/Hentai-Telegram/update.sh",
        )
        with self.assertRaisesRegex(ValueError, "setup_host_updater.sh"):
            await bad_cmd_updater.run_update(chat_id=1001, force=True)

        # 6. Custom UPDATE_COMMAND
        cmd_updater = SelfUpdater(self.store, repo_root=no_git_dir, update_command="echo updated ok", s3_client=self.s3)
        with patch("hentai_telegram.services.updater._run_cmd", new=AsyncMock(return_value=(0, "updated ok", ""))) as mock_cmd:
            cmd_res = await cmd_updater.run_update(chat_id=1001, force=True)
        self.assertEqual(cmd_res["mode"], "command")
        self.assertEqual(cmd_res["output"], "updated ok")
        mock_cmd.assert_awaited_once()

    async def test_updater_docker_host_trigger_flow(self):
        import asyncio

        no_git_dir = self.root / "docker_only"
        no_git_dir.mkdir()
        data_dir = self.root / "app_data"
        data_dir.mkdir()
        (data_dir / ".host_updater_ready").write_text("", encoding="utf-8")
        (data_dir / ".app_commit").write_text("1111111", encoding="utf-8")

        updater = SelfUpdater(
            self.store,
            repo_root=no_git_dir,
            data_dir=data_dir,
            # Even if stale UPDATE_COMMAND pointing to host update.sh remains in .env, host trigger still works
            update_command="bash /opt/Hentai-Telegram/update.sh",
            s3_client=self.s3,
            host_pickup_timeout=0.6,
            host_update_timeout=5.0,
        )

        # 1. Host watcher unresponsive -> cleans up request and pending_update_notify
        with self.assertRaisesRegex(RuntimeError, "未响应"):
            await updater.run_update(chat_id=1001, message_id=5, force=True)
        self.assertFalse((data_dir / "update.request").exists())
        self.assertEqual(self.store.get_setting("pending_update_notify"), "")

        # 2. Host reports already up-to-date
        async def simulate_host(payload: dict):
            for _ in range(50):
                if (data_dir / "update.request").is_file():
                    (data_dir / "update.request").unlink(missing_ok=True)
                    (data_dir / "update.status").write_text(json.dumps(payload), encoding="utf-8")
                    return
                await asyncio.sleep(0.05)

        sim = asyncio.create_task(simulate_host({"ok": True, "updated": False, "message": "ok", "commit": "1111111"}))
        res_same = await updater.run_update(chat_id=1001, message_id=6, force=True)
        await sim
        self.assertFalse(res_same["updated"])
        self.assertEqual(res_same["new_commit"], "1111111")
        self.assertEqual(self.store.get_setting("pending_update_notify"), "")

        # 3. Host reports failure
        sim_err = asyncio.create_task(simulate_host({"ok": False, "updated": False, "message": "git pull failed"}))
        with self.assertRaisesRegex(RuntimeError, "git pull failed"):
            await updater.run_update(chat_id=1001, message_id=7, force=True)
        await sim_err
        self.assertEqual(self.store.get_setting("pending_update_notify"), "")

        # 4. Host reports success
        sim_ok = asyncio.create_task(simulate_host({"ok": True, "updated": True, "message": "更新完成", "commit": "2222222"}))
        res_ok = await updater.run_update(chat_id=1001, message_id=8, force=True)
        await sim_ok
        self.assertEqual(res_ok["mode"], "host_trigger")
        self.assertEqual(res_ok["new_commit"], "2222222")
        self.assertTrue(res_ok["updated"])

    async def test_bot_commands_backup_restore_update_and_menu(self):
        bot_menu = AsyncMock()
        await configure_commands(bot_menu)
        names = [cmd.command for cmd in bot_menu.set_my_commands.call_args.args[0]]
        for name in ("backup", "restore", "update"):
            self.assertIn(name, names)

        self._seed_manga(self.store, "123456", "机器人命令测试")
        mock_updater = SimpleNamespace(
            run_update=AsyncMock(return_value={
                "mode": "git",
                "updated": True,
                "restarting": True,
                "old_commit": "1111111aaaa",
                "new_commit": "2222222bbbb",
                "commits": ["2222222 feat: auto update"],
            }),
            trigger_restart=MagicMock(),
        )
        dispatcher = create_dispatcher(
            self.service,
            MagicMock(),
            MagicMock(),
            frozenset({1001}),
            s3_client=self.s3,
            updater=mock_updater,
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
            with patch.object(Message, "answer", new=AsyncMock(return_value=status_msg)):
                await dispatcher.feed_update(MagicMock(), Update(update_id=1, message=msg))
                return status_msg

        status_backup = await send("/backup")
        self.assertIn("已备份至 R2", status_backup.edit_text.call_args.args[0])
        self.assertIn("1 本", status_backup.edit_text.call_args.args[0])

        status_restore = await send("/restore overwrite")
        self.assertIn("R2 漫画库恢复完成", status_restore.edit_text.call_args.args[0])
        self.assertIn("本次恢复</b>：1 本", status_restore.edit_text.call_args.args[0])

        with patch("hentai_telegram.bot.app.asyncio.sleep", new_callable=AsyncMock):
            status_update = await send("/update force")
        update_text = status_update.edit_text.call_args.args[0]
        self.assertIn("代码更新成功", update_text)
        self.assertIn("1111111", update_text)
        self.assertIn("2222222", update_text)
        self.assertIn("正在重启机器人", update_text)
        mock_updater.run_update.assert_awaited_once()
        self.assertTrue(mock_updater.run_update.call_args.kwargs["force"])
        mock_updater.trigger_restart.assert_called_once()

    def test_settings_update_command_from_env(self):
        with patch.dict(
            os.environ,
            {
                "TELEGRAM_BOT_TOKEN": "valid_token",
                "TELEGRAM_ALLOWED_USER_IDS": "123",
                "UPDATE_COMMAND": "bash /opt/update.sh",
            },
            clear=True,
        ):
            s = Settings.from_env()
            self.assertEqual(s.update_command, "bash /opt/update.sh")


if __name__ == "__main__":
    unittest.main()
