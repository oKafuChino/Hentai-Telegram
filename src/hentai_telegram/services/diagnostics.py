import logging
import os
import re
import shutil
import time
from collections import deque
from html import escape

from hentai_telegram.services.users import UserService

_SECRET_ENV_MARKERS = (
    "TOKEN", "PASSWORD", "SECRET", "COOKIE", "API_KEY",
    "ACCESS_KEY", "KEY_ID", "APPLICATION_KEY", "USERHASH",
)


def collect_env_secrets() -> tuple[str, ...]:
    return tuple(
        v for k, v in os.environ.items()
        if len(v) >= 4 and any(marker in k.upper() for marker in _SECRET_ENV_MARKERS)
    )


def redact_secrets(
    text: object,
    *,
    secrets: tuple[str, ...] | None = None,
    redact_urls: bool = False,
    max_len: int | None = None,
) -> str:
    value = str(text)
    secret_values = collect_env_secrets() if secrets is None else secrets
    for secret in sorted(secret_values, key=len, reverse=True):
        if secret:
            value = value.replace(secret, "[REDACTED]")
    value = re.sub(r"\b\d{5,}:[A-Za-z0-9_-]{20,}\b", "[REDACTED]", value)
    if redact_urls:
        value = re.sub(r"https?://\S+", "[URL REDACTED]", value)
    value = re.sub(
        r"(?i)(password|token|secret|cookie|authorization)([\"']?\s*[:=]\s*)(?:(?:Bearer|Key|Basic)\s+)?([^\s,}]+)",
        r"\1\2[REDACTED]",
        value,
    )
    if max_len is not None:
        return value[:max_len]
    return value


class RecentLogs(logging.Handler):
    def __init__(self):
        super().__init__(logging.INFO)
        self.lines = deque(maxlen=100)
        self.secrets = collect_env_secrets()
        self.setFormatter(logging.Formatter("%(asctime)s %(levelname)s %(name)s: %(message)s"))

    def emit(self, record):
        try:
            text = redact_secrets(self.format(record), secrets=self.secrets, redact_urls=True)
            self.lines.append(text.replace("\r", "\\r").replace("\n", "\\n")[:4000])
        except Exception:  # noqa: BLE001
            self.handleError(record)

    def snapshot(self) -> str:
        self.acquire()
        try:
            return "\n".join(self.lines) or "暂无日志"
        finally:
            self.release()


class Diagnostics:
    def __init__(self, users: UserService, worker, logs: RecentLogs, publisher=None):
        self.users, self.worker, self.logs, self.publisher = users, worker, logs, publisher
        self.started = time.monotonic()

    def recent_logs(self, actor: int) -> str:
        self.users.require_admin(actor)
        return self.logs.snapshot()

    async def status(self, actor: int) -> str:
        self.users.require_admin(actor)
        rows = self.worker.store.connection.execute(
            "SELECT status, COUNT(*) FROM tasks GROUP BY status"
        ).fetchall()
        age = max(0, time.monotonic() - self.worker.heartbeat)
        try:
            disk = shutil.disk_usage(self.worker.root)
            disk_text = f"可用 {disk.free / 1024**3:.1f} / 总计 {disk.total / 1024**3:.1f} GiB"
        except OSError:
            disk_text = "无法读取"

        channel_status = "未配置"
        if self.publisher and self.publisher.channel_id:
            try:
                info = await self.publisher.verify_channel()
                channel_status = escape(f"正常 ({info.get('title', self.publisher.channel_id)})")
            except Exception as exc:  # noqa: BLE001
                safe_err = redact_secrets(exc, max_len=300)
                channel_status = escape(f"异常 ({safe_err})")

        task_lines = "\n".join(f"• {r[0]}: {r[1]}" for r in rows) or "• 暂无任务"
        multi_node_line = ""
        settings = getattr(self.worker, "settings", None)
        if getattr(settings, "multi_node_enabled", False):
            nodes = self.worker.store.list_nodes()
            now = time.time()
            online = sum(
                1
                for n in nodes
                if n.get("enabled", 1)
                and (n["id"] == "local" or (now - float(n.get("last_heartbeat_at") or 0.0)) <= 90.0)
            )
            multi_node_line = f"🌐 多节点模式：已启用（在线 {online}/{len(nodes)}，每节点 1 本）\n"

        return (
            f"🩺 <b>Hentai-Telegram 系统状态</b>\n\n"
            f"⏱ 运行时长：{int(time.monotonic() - self.started)} 秒\n"
            f"⚙️ Worker：{'正常' if age < 30 else '心跳延迟'}（{age:.0f} 秒前）\n"
            f"{multi_node_line}"
            f"💾 缓存磁盘：{disk_text}\n"
            f"📢 发布频道：{channel_status}\n\n"
            f"📊 <b>任务统计</b>：\n{task_lines}"
        )

    def nodes_summary(self, actor: int) -> str:
        self.users.require_admin(actor)
        nodes = self.worker.store.list_nodes()
        active_map = self.worker.store.get_node_active_tasks()
        settings = getattr(self.worker, "settings", None)
        multi_enabled = bool(getattr(settings, "multi_node_enabled", False))
        now = time.time()

        lines = [
            f"🌐 <b>下载节点列表</b>（多节点：{'已开启' if multi_enabled else '未开启'}）",
            "• 调度约束：每个节点同时仅下载 1 本漫画",
            "",
        ]
        if not nodes:
            lines.append("• 当前尚无已登记节点（可在 /panel 的「节点状态」中新增工作节点）")
            return "\n".join(lines)

        for node in nodes:
            nid = node["id"]
            hb_at = float(node.get("last_heartbeat_at") or 0.0)
            stale = nid != "local" and (hb_at <= 0 or (now - hb_at) > 90.0)
            if not node.get("enabled", 1):
                status = "DISABLED"
            elif stale:
                status = "OFFLINE"
            elif node.get("drain_requested"):
                status = "DRAINING"
            else:
                status = node.get("status") or "ONLINE"
            caps = self.worker.store._decode_json_field(node.get("capabilities"), [])
            caps_str = ", ".join(caps) if isinstance(caps, list) and caps else "全部"
            lines.append(
                f"• <b>{escape(str(node['name']))}</b> (<code>{escape(nid)}</code>) — "
                f"<code>{escape(status)}</code> · 图源：{escape(caps_str)}"
            )
            cur = active_map.get(nid)
            if cur:
                lines.append(f"  └ 正在下载：<code>{escape(cur.get('source_id') or '')}</code> {escape(cur.get('title') or '')}")
        return "\n".join(lines)
