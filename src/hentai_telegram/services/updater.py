import asyncio
import json
import logging
import os
import shlex
import shutil
import sys
import tempfile
import time
from collections.abc import Awaitable, Callable
from pathlib import Path
from typing import Any

import hentai_telegram
from hentai_telegram.db.store import Store
from hentai_telegram.services.diagnostics import redact_secrets
from hentai_telegram.services.tasks import sync_library_to_r2

logger = logging.getLogger(__name__)


def find_repo_root(start: Path | None = None) -> Path | None:
    """Locate the enclosing git repository root, if present."""
    candidates = [start] if start is not None else [Path.cwd(), Path(__file__).resolve().parent]
    for base in candidates:
        resolved = base.resolve()
        for directory in (resolved, *resolved.parents):
            if (directory / ".git").exists():
                return directory
    return None


async def _run_cmd(args: list[str], cwd: Path, timeout: float = 120.0) -> tuple[int, str, str]:
    proc = await asyncio.create_subprocess_exec(
        *args,
        cwd=str(cwd),
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )
    try:
        stdout, stderr = await asyncio.wait_for(proc.communicate(), timeout=timeout)
    except asyncio.CancelledError:
        if proc.returncode is None:
            proc.kill()
            await proc.communicate()
        raise
    except TimeoutError as exc:
        if proc.returncode is None:
            proc.kill()
            await proc.communicate()
        raise RuntimeError(f"命令执行超时: {redact_secrets(' '.join(args))}") from exc
    return (
        proc.returncode or 0,
        stdout.decode("utf-8", errors="replace").strip(),
        stderr.decode("utf-8", errors="replace").strip(),
    )


def _is_running_from_repo_src(repo_root: Path) -> bool:
    pkg_file = getattr(hentai_telegram, "__file__", None)
    if not pkg_file:
        return False
    try:
        Path(pkg_file).resolve().relative_to((repo_root / "src").resolve())
        return True
    except ValueError:
        return False


class SelfUpdater:
    """Handle /update self-updates via git pull (+ restart) or custom UPDATE_COMMAND."""

    def __init__(
        self,
        store: Store,
        *,
        repo_root: Path | None = None,
        data_dir: Path | None = None,
        update_command: str = "",
        request_restart: Callable[[], None] | None = None,
        s3_client: Any = None,
        host_pickup_timeout: float = 10.0,
        host_update_timeout: float = 300.0,
    ):
        self.store = store
        self.repo_root = repo_root
        self.data_dir = data_dir
        self.update_command = update_command.strip()
        self.request_restart = request_restart
        self.s3_client = s3_client
        self.host_pickup_timeout = max(0.5, float(host_pickup_timeout))
        self.host_update_timeout = max(5.0, float(host_update_timeout))
        self._lock = asyncio.Lock()

    def _has_host_updater(self) -> bool:
        return bool(self.data_dir and (self.data_dir / ".host_updater_ready").is_file())

    @staticmethod
    def _is_missing_host_script_command(cmd_args: list[str]) -> bool:
        for token in cmd_args:
            if token.endswith("update.sh") and not Path(token).exists():
                return True
        if len(cmd_args) >= 2 and os.path.basename(cmd_args[0]) in {"bash", "sh", "zsh"}:
            target = cmd_args[1]
            if not target.startswith("-") and ("/" in target or "\\" in target) and not Path(target).exists():
                return True
        return False

    async def _run_host_trigger_update(
        self,
        *,
        chat_id: int,
        message_id: int | None,
        force: bool,
        notify: Callable[[str], Awaitable[None]],
    ) -> dict[str, Any]:
        assert self.data_dir is not None
        req_file = self.data_dir / "update.request"
        run_file = self.data_dir / "update.running"
        status_file = self.data_dir / "update.status"
        commit_file = self.data_dir / ".app_commit"

        old_commit = ""
        if commit_file.is_file():
            try:
                old_commit = commit_file.read_text(encoding="utf-8").strip()[:12]
            except OSError:
                old_commit = ""

        if run_file.is_file():
            raise RuntimeError("已有宿主机更新任务正在执行，请稍后再试")

        status_file.unlink(missing_ok=True)
        await sync_library_to_r2(self.store, self.s3_client)

        self.store.set_setting(
            "pending_update_notify",
            json.dumps(
                {
                    "chat_id": chat_id,
                    "message_id": message_id,
                    "old_commit": old_commit[:7],
                    "new_commit": "",
                },
                ensure_ascii=False,
            ),
        )

        picked_up = False
        try:
            fd, tmp_name = tempfile.mkstemp(prefix=".update_req.", dir=self.data_dir)
            tmp_path = Path(tmp_name)
            try:
                with os.fdopen(fd, "w", encoding="utf-8") as fh:
                    json.dump({"force": force, "requested_at": time.time()}, fh)
                tmp_path.chmod(0o644)
                tmp_path.replace(req_file)
            finally:
                tmp_path.unlink(missing_ok=True)

            await notify("⏳ 已通知宿主机执行更新（检查代码并重建容器），请稍候...")

            start = time.monotonic()
            while time.monotonic() - start < self.host_update_timeout:
                if status_file.is_file():
                    try:
                        raw_status = json.loads(status_file.read_text(encoding="utf-8"))
                    except (OSError, json.JSONDecodeError) as exc:
                        raise RuntimeError(f"读取宿主机更新结果失败：{exc}") from exc
                    finally:
                        status_file.unlink(missing_ok=True)

                    if not isinstance(raw_status, dict):
                        raise RuntimeError("宿主机更新结果格式无效")
                    if not raw_status.get("ok"):
                        err_msg = redact_secrets(str(raw_status.get("message") or "未知错误"))[-1200:]
                        raise RuntimeError(f"宿主机更新失败：{err_msg}")

                    commit = str(raw_status.get("commit") or "").strip()
                    if not raw_status.get("updated"):
                        self.store.set_setting("pending_update_notify", "")
                        return {
                            "mode": "git",
                            "updated": False,
                            "restarting": False,
                            "old_commit": commit or old_commit,
                            "new_commit": commit or old_commit,
                            "commits": [],
                        }
                    return {
                        "mode": "host_trigger",
                        "updated": True,
                        "restarting": False,
                        "old_commit": old_commit,
                        "new_commit": commit,
                        "commits": [],
                    }

                if not picked_up and (run_file.is_file() or not req_file.is_file()):
                    picked_up = True
                if not picked_up and time.monotonic() - start >= self.host_pickup_timeout:
                    raise RuntimeError(
                        "宿主机自动更新监听器未响应，请检查 `systemctl status hentai-telegram-updater.path` "
                        "或直接在宿主机运行 `bash /opt/Hentai-Telegram/update.sh`"
                    )

                await asyncio.sleep(0.5)

            raise RuntimeError("等待宿主机更新超时，请检查宿主机 docker compose 日志或手动执行 bash update.sh")
        except BaseException:
            if not picked_up:
                req_file.unlink(missing_ok=True)
            self.store.set_setting("pending_update_notify", "")
            raise

    def trigger_restart(self) -> bool:
        if self.request_restart is None:
            return False
        self.request_restart()
        return True

    async def run_update(
        self,
        *,
        chat_id: int,
        message_id: int | None = None,
        force: bool = False,
        on_progress: Callable[[str], Awaitable[None]] | None = None,
    ) -> dict[str, Any]:
        if self._lock.locked():
            raise ValueError("已有更新操作正在执行，请稍候")

        async def _notify(text: str) -> None:
            if on_progress is not None:
                await on_progress(text)

        async with self._lock:
            active_count = self.store.count_active_tasks()
            if active_count and not force:
                raise ValueError(
                    f"当前还有 {active_count} 个未结束的任务，请等待任务完成后更新，或发送 /update force 强制更新"
                )

            if self.update_command:
                try:
                    cmd_args = shlex.split(self.update_command)
                except ValueError as exc:
                    raise ValueError(f"UPDATE_COMMAND 格式无效: {exc}") from exc
                if not cmd_args:
                    raise ValueError("UPDATE_COMMAND 为空")
                if self._is_missing_host_script_command(cmd_args):
                    if self._has_host_updater():
                        return await self._run_host_trigger_update(
                            chat_id=chat_id,
                            message_id=message_id,
                            force=force,
                            notify=_notify,
                        )
                    raise ValueError(
                        "UPDATE_COMMAND 指向的宿主机脚本在当前容器内不存在（"
                        f"{cmd_args[1] if len(cmd_args) > 1 else cmd_args[0]}）。\n"
                        "请删除 .env 中的 UPDATE_COMMAND，并在宿主机运行一次："
                        "bash /opt/Hentai-Telegram/scripts/setup_host_updater.sh"
                    )
                await sync_library_to_r2(self.store, self.s3_client)
                await _notify("⏳ 正在执行自定义更新命令...")
                cwd = self.repo_root if self.repo_root is not None else (find_repo_root() or Path.cwd())
                rc, out, err = await _run_cmd(cmd_args, cwd, timeout=300.0)
                if rc != 0:
                    detail = redact_secrets(err or out or f"退出码 {rc}")[-1200:]
                    raise RuntimeError(f"自定义更新命令执行失败：{detail}")
                output = redact_secrets(out or err)[-1200:]
                return {
                    "mode": "command",
                    "updated": True,
                    "restarting": False,
                    "output": output,
                }

            root = self.repo_root if self.repo_root is not None else find_repo_root()
            if root is None or not (root / ".git").exists():
                if self._has_host_updater():
                    return await self._run_host_trigger_update(
                        chat_id=chat_id,
                        message_id=message_id,
                        force=force,
                        notify=_notify,
                    )
                raise ValueError(
                    "当前运行在容器环境中且未启用宿主机自动更新服务。\n"
                    "请在宿主机执行一次：bash /opt/Hentai-Telegram/scripts/setup_host_updater.sh，"
                    "或直接在宿主机运行 bash /opt/Hentai-Telegram/update.sh"
                )

            if not shutil.which("git"):
                raise ValueError("未找到 git 命令，请先安装 git")

            await _notify("⏳ 正在检查本地仓库与远程更新...")
            rc, status_out, status_err = await _run_cmd(
                ["git", "-c", "core.filemode=false", "status", "--porcelain", "--untracked-files=normal"],
                root,
            )
            if rc != 0:
                raise RuntimeError(f"检查仓库状态失败：{redact_secrets(status_err or status_out)[-1200:]}")
            has_local_changes = bool(status_out)
            if has_local_changes and not force:
                raise ValueError(
                    "项目存在本地未提交改动或未跟踪文件，已中止自动更新（可发送 /update force 自动暂存并更新）"
                )

            rc, _, up_err = await _run_cmd(
                ["git", "rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{upstream}"],
                root,
            )
            if rc != 0:
                raise ValueError(f"当前分支未配置远程跟踪分支（upstream），无法自动更新：{redact_secrets(up_err)}".rstrip("："))

            rc, old_commit, err = await _run_cmd(["git", "rev-parse", "HEAD"], root)
            if rc != 0:
                raise RuntimeError(f"读取当前提交失败：{redact_secrets(err)}")

            rc, fetch_out, fetch_err = await _run_cmd(["git", "fetch"], root, timeout=60.0)
            if rc != 0:
                raise RuntimeError(f"git fetch 失败：{redact_secrets(fetch_err or fetch_out)[-1200:]}")

            rc, upstream_commit, err = await _run_cmd(["git", "rev-parse", "@{upstream}"], root)
            if rc != 0:
                raise RuntimeError(f"读取远程分支提交失败：{redact_secrets(err)}")

            if old_commit == upstream_commit:
                return {
                    "mode": "git",
                    "updated": False,
                    "restarting": False,
                    "old_commit": old_commit,
                    "new_commit": old_commit,
                    "commits": [],
                }

            if has_local_changes and force:
                await _notify("⏳ 检测到本地改动，正在自动暂存 (git stash)...")
                rc, stash_out, stash_err = await _run_cmd(
                    [
                        "git",
                        "-c",
                        "core.filemode=false",
                        "stash",
                        "push",
                        "--include-untracked",
                        "-m",
                        "auto-stash before /update force",
                    ],
                    root,
                )
                if rc != 0:
                    raise RuntimeError(f"自动暂存本地改动失败：{redact_secrets(stash_err or stash_out)[-1200:]}")

            _, log_out, _ = await _run_cmd(["git", "log", "--oneline", "-n", "10", f"HEAD..{upstream_commit}"], root)
            commits = [line for line in log_out.splitlines() if line.strip()]
            _, diff_out, _ = await _run_cmd(["git", "diff", "--name-only", "HEAD", upstream_commit], root)
            changed_files = {line.strip() for line in diff_out.splitlines() if line.strip()}

            await sync_library_to_r2(self.store, self.s3_client)
            await _notify(f"⏳ 发现 {len(commits) or 1} 个新提交，正在拉取代码...")

            rc, pull_out, pull_err = await _run_cmd(
                ["git", "-c", "core.filemode=false", "merge", "--ff-only", upstream_commit],
                root,
                timeout=120.0,
            )
            if rc != 0:
                raise RuntimeError(f"git merge 失败：{pull_err or pull_out}")

            rc, new_commit, err = await _run_cmd(["git", "rev-parse", "HEAD"], root)
            if rc != 0:
                new_commit = upstream_commit

            deps_changed = bool(changed_files & {"pyproject.toml", "requirements.txt"})
            editable_src = _is_running_from_repo_src(root)
            if deps_changed or not editable_src:
                await _notify("⏳ 正在同步 Python 包与依赖...")
                if deps_changed and (root / "requirements.txt").is_file():
                    pip_args = [sys.executable, "-m", "pip", "install", "-r", "requirements.txt"]
                    rc, pip_out, pip_err = await _run_cmd(pip_args, root, timeout=300.0)
                    if rc != 0:
                        raise RuntimeError(f"依赖安装失败：{(pip_err or pip_out)[-1200:]}")
                if deps_changed or not editable_src:
                    pkg_args = [
                        sys.executable,
                        "-m",
                        "pip",
                        "install",
                        "--no-deps",
                        "--no-build-isolation",
                        *(["-e", "."] if editable_src else ["."]),
                    ]
                    rc, pip_out, pip_err = await _run_cmd(pkg_args, root, timeout=180.0)
                    if rc != 0:
                        raise RuntimeError(f"包安装失败：{(pip_err or pip_out)[-1200:]}")

            self.store.set_setting(
                "pending_update_notify",
                json.dumps(
                    {
                        "chat_id": chat_id,
                        "message_id": message_id,
                        "old_commit": old_commit[:7],
                        "new_commit": new_commit[:7],
                    },
                    ensure_ascii=False,
                ),
            )
            return {
                "mode": "git",
                "updated": True,
                "restarting": self.request_restart is not None,
                "old_commit": old_commit,
                "new_commit": new_commit,
                "commits": commits,
            }
