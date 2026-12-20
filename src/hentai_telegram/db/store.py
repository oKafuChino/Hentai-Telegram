import hashlib
import hmac
import json
import math
import re
import secrets
import sqlite3
import time
import uuid
from contextlib import contextmanager
from dataclasses import asdict
from datetime import datetime
from pathlib import Path

from hentai_telegram.domain.errors import LeaseConflictError, SubmissionSkippedError
from hentai_telegram.domain.models import (
    GALLERY_SOURCES,
    Chapter,
    Manga,
    Page,
    manga_display_id,
    normalize_tags,
)

TERMINAL = ("COMPLETED", "FAILED", "CANCELLED")
ACTIVE_LEASE_STATUSES = ("DOWNLOADING", "UPLOADING", "CANCEL_REQUESTED")
ALL_SOURCES = ("jmcomic", "exhentai", "ehentai", "nhentai")
_TASK_COLUMNS = frozenset({
    "status", "phase", "attempts", "next_at", "cancel_requested",
    "error_code", "error", "progress", "channel_message_id", "message_id",
    "assigned_node_id", "lease_token", "lease_expires_at", "started_at", "uploaded_at", "updated_at",
})
_CHAPTER_COLUMNS = frozenset({"ordinal", "title", "pages", "image_urls", "telegraph_url", "telegraph_urls", "status"})
_MANGA_COLUMNS = frozenset({"title", "authors", "tags", "cover_url", "index_url"})
_BATCH_COLUMNS = frozenset({"message_id", "items", "completed", "submit_state", "submit_progress", "updated_at"})
_NODE_COLUMNS = frozenset({
    "name", "role", "endpoint_url", "token_hash", "token_prefix", "status",
    "capabilities", "concurrency_limit", "active_tasks", "last_heartbeat_at",
    "drain_requested", "enabled", "last_error", "affinity_mode", "priority", "meta", "updated_at",
})

_SOURCE_ALIASES = {
    "jm": "jmcomic",
    "jmcomic": "jmcomic",
    "ex": "exhentai",
    "exhentai": "exhentai",
    "eh": "ehentai",
    "ehentai": "ehentai",
    "nh": "nhentai",
    "nhentai": "nhentai",
}
_DISPLAY_PREFIX_SOURCES = {
    "JM": "jmcomic",
    "EX": "exhentai",
    "EH": "ehentai",
    "NH": "nhentai",
}


def _escape_like(value: str) -> str:
    return value.replace("\\", "\\\\").replace("%", "\\%").replace("_", "\\_")


def decode_manga(raw) -> Manga:
    data = json.loads(raw) if isinstance(raw, str) else raw
    chapters = tuple(
        Chapter(
            source_id=c["source_id"],
            ordinal=c["ordinal"],
            title=c["title"],
            pages=tuple(Page(**p) for p in c.get("pages", ())),
            telegraph_url=c.get("telegraph_url"),
        )
        for c in data.get("chapters", ())
    )
    return Manga(
        source=data["source"],
        source_id=data["source_id"],
        title=data["title"],
        authors=tuple(data.get("authors", ())),
        chapters=chapters,
        cover_url=data.get("cover_url"),
        tags=normalize_tags(data.get("tags")),
        index_url=data.get("index_url"),
    )


def encode_manga(manga: Manga) -> str:
    return json.dumps(
        {
            "source": manga.source,
            "source_id": manga.source_id,
            "title": manga.title,
            "authors": list(manga.authors),
            "cover_url": manga.cover_url,
            "tags": list(manga.tags),
            "index_url": manga.index_url,
            "chapters": [
                {
                    "source_id": c.source_id,
                    "ordinal": c.ordinal,
                    "title": c.title,
                    "telegraph_url": c.telegraph_url,
                    "pages": [asdict(p) for p in c.pages],
                }
                for c in manga.chapters
            ],
        },
        ensure_ascii=False,
    )


class Store:
    def __init__(self, path: Path):
        path.parent.mkdir(parents=True, exist_ok=True)
        self.path = path
        self.connection = sqlite3.connect(path, isolation_level=None, timeout=10)
        self.connection.row_factory = sqlite3.Row
        self.connection.execute("PRAGMA foreign_keys=ON")
        self.connection.execute("PRAGMA journal_mode=WAL")
        self._init_schema()

    def _init_schema(self):
        version = self.connection.execute("PRAGMA user_version").fetchone()[0]
        if version < 20:
            with self.transaction() as db:
                db.execute("""
                    CREATE TABLE IF NOT EXISTS manga (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        source TEXT NOT NULL,
                        source_id TEXT NOT NULL,
                        title TEXT NOT NULL,
                        authors TEXT NOT NULL DEFAULT '[]',
                        tags TEXT NOT NULL DEFAULT '[]',
                        cover_url TEXT,
                        index_url TEXT,
                        created_at REAL NOT NULL,
                        UNIQUE(source, source_id)
                    )
                """)
                db.execute("""
                    CREATE TABLE IF NOT EXISTS chapters (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        manga_id INTEGER NOT NULL REFERENCES manga(id),
                        source_id TEXT NOT NULL,
                        ordinal INTEGER NOT NULL,
                        title TEXT NOT NULL,
                        pages TEXT,
                        telegraph_url TEXT,
                        telegraph_urls TEXT,
                        status TEXT NOT NULL DEFAULT 'PENDING',
                        UNIQUE(manga_id, source_id)
                    )
                """)
                db.execute("""
                    CREATE TABLE IF NOT EXISTS tasks (
                        id TEXT PRIMARY KEY,
                        manga_id INTEGER NOT NULL REFERENCES manga(id),
                        snapshot TEXT NOT NULL,
                        user_id INTEGER NOT NULL,
                        chat_id INTEGER NOT NULL,
                        message_id INTEGER,
                        channel_message_id INTEGER,
                        status TEXT NOT NULL DEFAULT 'QUEUED',
                        phase TEXT NOT NULL DEFAULT 'queued',
                        attempts INTEGER NOT NULL DEFAULT 0,
                        next_at REAL NOT NULL DEFAULT 0,
                        cancel_requested INTEGER NOT NULL DEFAULT 0,
                        error_code TEXT,
                        error TEXT,
                        progress TEXT NOT NULL DEFAULT '',
                        created_at REAL NOT NULL,
                        updated_at REAL NOT NULL
                    )
                """)
                db.execute("""
                    CREATE TABLE IF NOT EXISTS settings (
                        key TEXT PRIMARY KEY,
                        value TEXT NOT NULL
                    )
                """)
                # Migrations if existing database from older schemas
                cols_chapters = {r[1] for r in db.execute("PRAGMA table_info(chapters)").fetchall()}
                if "telegraph_url" not in cols_chapters:
                    db.execute("ALTER TABLE chapters ADD COLUMN telegraph_url TEXT")
                cols_tasks = {r[1] for r in db.execute("PRAGMA table_info(tasks)").fetchall()}
                if "channel_message_id" not in cols_tasks:
                    db.execute("ALTER TABLE tasks ADD COLUMN channel_message_id INTEGER")
                cols_manga = {r[1] for r in db.execute("PRAGMA table_info(manga)").fetchall()}
                if "index_url" not in cols_manga:
                    db.execute("ALTER TABLE manga ADD COLUMN index_url TEXT")

                db.execute("CREATE UNIQUE INDEX IF NOT EXISTS one_active_manga ON tasks(manga_id) WHERE status NOT IN ('COMPLETED','FAILED','CANCELLED')")
                db.execute("CREATE INDEX IF NOT EXISTS ready_tasks ON tasks(status, next_at)")
                db.execute("PRAGMA user_version=20")
        if version < 21:
            with self.transaction() as db:
                db.execute("""
                    CREATE TABLE IF NOT EXISTS batches (
                        id TEXT PRIMARY KEY,
                        user_id INTEGER NOT NULL,
                        chat_id INTEGER NOT NULL,
                        message_id INTEGER,
                        items TEXT NOT NULL,
                        completed INTEGER NOT NULL DEFAULT 0,
                        created_at REAL NOT NULL,
                        updated_at REAL NOT NULL
                    )
                """)
                db.execute("CREATE INDEX IF NOT EXISTS active_batches_idx ON batches(completed, created_at)")
                db.execute("PRAGMA user_version=21")
        if version < 22:
            with self.transaction() as db:
                db.execute("""
                    CREATE TABLE IF NOT EXISTS nodes (
                        id TEXT PRIMARY KEY,
                        name TEXT NOT NULL,
                        role TEXT NOT NULL DEFAULT 'worker',
                        endpoint_url TEXT,
                        token_hash TEXT,
                        status TEXT NOT NULL DEFAULT 'ONLINE',
                        capabilities TEXT NOT NULL DEFAULT '[]',
                        concurrency_limit INTEGER NOT NULL DEFAULT 2,
                        active_tasks INTEGER NOT NULL DEFAULT 0,
                        last_heartbeat_at REAL NOT NULL DEFAULT 0,
                        meta TEXT NOT NULL DEFAULT '{}',
                        created_at REAL NOT NULL,
                        updated_at REAL NOT NULL
                    )
                """)
                cols_tasks = {r[1] for r in db.execute("PRAGMA table_info(tasks)").fetchall()}
                if "assigned_node_id" not in cols_tasks:
                    db.execute("ALTER TABLE tasks ADD COLUMN assigned_node_id TEXT")
                if "lease_expires_at" not in cols_tasks:
                    db.execute("ALTER TABLE tasks ADD COLUMN lease_expires_at REAL")
                db.execute("CREATE INDEX IF NOT EXISTS tasks_node_lease ON tasks(assigned_node_id, lease_expires_at)")

                cols_batches = {r[1] for r in db.execute("PRAGMA table_info(batches)").fetchall()}
                if "submit_state" not in cols_batches:
                    db.execute("ALTER TABLE batches ADD COLUMN submit_state TEXT NOT NULL DEFAULT 'READY'")
                if "submit_progress" not in cols_batches:
                    db.execute("ALTER TABLE batches ADD COLUMN submit_progress TEXT NOT NULL DEFAULT ''")
                db.execute("PRAGMA user_version=22")
        if version < 23:
            with self.transaction() as db:
                cols_tasks = {r[1] for r in db.execute("PRAGMA table_info(tasks)").fetchall()}
                if "lease_token" not in cols_tasks:
                    db.execute("ALTER TABLE tasks ADD COLUMN lease_token TEXT")
                if "started_at" not in cols_tasks:
                    db.execute("ALTER TABLE tasks ADD COLUMN started_at REAL")
                if "uploaded_at" not in cols_tasks:
                    db.execute("ALTER TABLE tasks ADD COLUMN uploaded_at REAL")
                db.execute("CREATE INDEX IF NOT EXISTS tasks_assigned_status ON tasks(assigned_node_id, status)")

                cols_chapters = {r[1] for r in db.execute("PRAGMA table_info(chapters)").fetchall()}
                if "image_urls" not in cols_chapters:
                    db.execute("ALTER TABLE chapters ADD COLUMN image_urls TEXT")

                cols_nodes = {r[1] for r in db.execute("PRAGMA table_info(nodes)").fetchall()}
                if "token_prefix" not in cols_nodes:
                    db.execute("ALTER TABLE nodes ADD COLUMN token_prefix TEXT")
                if "drain_requested" not in cols_nodes:
                    db.execute("ALTER TABLE nodes ADD COLUMN drain_requested INTEGER NOT NULL DEFAULT 0")
                if "enabled" not in cols_nodes:
                    db.execute("ALTER TABLE nodes ADD COLUMN enabled INTEGER NOT NULL DEFAULT 1")
                if "last_error" not in cols_nodes:
                    db.execute("ALTER TABLE nodes ADD COLUMN last_error TEXT")
                if "affinity_mode" not in cols_nodes:
                    db.execute("ALTER TABLE nodes ADD COLUMN affinity_mode TEXT NOT NULL DEFAULT 'any'")
                db.execute("PRAGMA user_version=23")
        if version < 24:
            with self.transaction() as db:
                cols_nodes = {r[1] for r in db.execute("PRAGMA table_info(nodes)").fetchall()}
                if "priority" not in cols_nodes:
                    db.execute("ALTER TABLE nodes ADD COLUMN priority INTEGER NOT NULL DEFAULT 0")
                db.execute("PRAGMA user_version=24")
        cols_chapters = {r[1] for r in self.connection.execute("PRAGMA table_info(chapters)").fetchall()}
        if "telegraph_urls" not in cols_chapters:
            with self.transaction() as db:
                db.execute("ALTER TABLE chapters ADD COLUMN telegraph_urls TEXT")

    def close(self):
        self.connection.close()

    @contextmanager
    def transaction(self):
        self.connection.execute("BEGIN IMMEDIATE")
        try:
            yield self.connection
            self.connection.execute("COMMIT")
        except BaseException:
            self.connection.execute("ROLLBACK")
            raise

    def get(self, task_id: str) -> dict | None:
        row = self.connection.execute("SELECT * FROM tasks WHERE id=?", (task_id,)).fetchone()
        return dict(row) if row else None

    def resolve_task(self, task_id: str) -> dict | None:
        clean = str(task_id or "").strip()
        if not clean:
            return None
        exact = self.get(clean)
        if exact is not None:
            return exact
        if re.fullmatch(r"[0-9a-f]{6,31}", clean.lower()):
            prefix = clean.lower()
            rows = self.connection.execute(
                "SELECT * FROM tasks WHERE id LIKE ? ESCAPE '\\' ORDER BY created_at DESC LIMIT 2",
                (prefix + "%",),
            ).fetchall()
            if len(rows) > 1:
                raise ValueError("任务 ID 前缀匹配多个任务，请输入更完整的任务 ID")
            if len(rows) == 1:
                return dict(rows[0])
        return None

    def check_submission(self, source: str, source_id: str, user_id: int, force: bool = False):
        row = self.connection.execute(
            """SELECT t.id, t.status, t.user_id FROM tasks t
               JOIN manga m ON m.id = t.manga_id
               WHERE m.source = ? AND m.source_id = ?
               AND t.status NOT IN ('FAILED', 'CANCELLED')
               ORDER BY t.created_at DESC LIMIT 1""",
            (source, source_id),
        ).fetchone()
        if row:
            if row["status"] == "COMPLETED":
                if not force:
                    gallery = GALLERY_SOURCES.get(source)
                    if source == "nhentai":
                        command = f"/nh {source_id} force"
                    else:
                        command = f"/{gallery[1].lower()} <链接> force" if gallery else "/jm <ID> force"
                    raise SubmissionSkippedError(f"该漫画已完成并发布到频道。如需强制重新抓取发布，请使用：{command}")
                return
            raise SubmissionSkippedError(f"该漫画已有正在处理的任务 (状态: {row['status']})")

    def submit(
        self,
        manga: Manga,
        user_id: int,
        chat_id: int,
        message_id: int | None = None,
        retry_of: str | None = None,
        force: bool = False,
    ) -> dict:
        now = time.time()
        with self.transaction() as db:
            manga_row = db.execute(
                "SELECT id FROM manga WHERE source=? AND source_id=?",
                (manga.source, manga.source_id),
            ).fetchone()
            if manga_row:
                manga_id = manga_row["id"]
                active = db.execute(
                    "SELECT status FROM tasks WHERE manga_id=? AND status NOT IN ('COMPLETED', 'FAILED', 'CANCELLED') LIMIT 1",
                    (manga_id,),
                ).fetchone()
                if active:
                    raise SubmissionSkippedError(f"该漫画已有正在处理的任务 (状态: {active['status']})")
                if force:
                    db.execute(
                        "UPDATE manga SET title=?, authors=?, tags=?, cover_url=?, index_url=NULL WHERE id=?",
                        (
                            manga.title,
                            json.dumps(list(manga.authors), ensure_ascii=False),
                            json.dumps(list(manga.tags), ensure_ascii=False),
                            manga.cover_url,
                            manga_id,
                        ),
                    )
                    db.execute(
                        "UPDATE chapters SET telegraph_url=NULL, telegraph_urls=NULL, image_urls=NULL, pages=NULL, status='PENDING' "
                        "WHERE manga_id=?",
                        (manga_id,),
                    )
                else:
                    db.execute(
                        "UPDATE manga SET title=?, authors=?, tags=?, cover_url=? WHERE id=?",
                        (
                            manga.title,
                            json.dumps(list(manga.authors), ensure_ascii=False),
                            json.dumps(list(manga.tags), ensure_ascii=False),
                            manga.cover_url,
                            manga_id,
                        ),
                    )
            else:
                cursor = db.execute(
                    "INSERT INTO manga(source, source_id, title, authors, tags, cover_url, created_at) "
                    "VALUES (?, ?, ?, ?, ?, ?, ?)",
                    (
                        manga.source,
                        manga.source_id,
                        manga.title,
                        json.dumps(list(manga.authors), ensure_ascii=False),
                        json.dumps(list(manga.tags), ensure_ascii=False),
                        manga.cover_url,
                        now,
                    ),
                )
                manga_id = cursor.lastrowid

            if manga.chapters:
                chapter_ids = [ch.source_id for ch in manga.chapters]
                placeholders = ",".join("?" for _ in chapter_ids)
                db.execute(
                    f"DELETE FROM chapters WHERE manga_id=? AND source_id NOT IN ({placeholders})",
                    [manga_id, *chapter_ids],
                )
            for ch in manga.chapters:
                db.execute(
                    "INSERT INTO chapters(manga_id, source_id, ordinal, title) VALUES (?, ?, ?, ?) "
                    "ON CONFLICT(manga_id, source_id) DO UPDATE SET ordinal=excluded.ordinal, title=excluded.title",
                    (manga_id, ch.source_id, ch.ordinal, ch.title),
                )

            task_id = uuid.uuid4().hex
            db.execute(
                "INSERT INTO tasks(id, manga_id, snapshot, user_id, chat_id, message_id, status, created_at, updated_at) "
                "VALUES (?, ?, ?, ?, ?, ?, 'QUEUED', ?, ?)",
                (task_id, manga_id, encode_manga(manga), user_id, chat_id, message_id, now, now),
            )
            return dict(db.execute("SELECT * FROM tasks WHERE id=?", (task_id,)).fetchone())

    @staticmethod
    def _validate_columns(kwargs: dict, allowed: frozenset[str]):
        invalid = set(kwargs) - allowed
        if invalid:
            raise ValueError(f"Unsupported columns: {sorted(invalid)}")

    def update(self, task_id: str, **kwargs):
        if not kwargs:
            return
        kwargs["updated_at"] = time.time()
        self._validate_columns(kwargs, _TASK_COLUMNS)
        clause = ", ".join(f"{k}=?" for k in kwargs)
        values = list(kwargs.values()) + [task_id]
        with self.transaction() as db:
            db.execute(f"UPDATE tasks SET {clause} WHERE id=?", values)

    def finish(self, task_id: str, status: str, error_code: str | None = None, error: str | None = None):
        now = time.time()
        with self.transaction() as db:
            row = db.execute("SELECT assigned_node_id FROM tasks WHERE id=?", (task_id,)).fetchone()
            db.execute(
                "UPDATE tasks SET status=?, error_code=?, error=?, assigned_node_id=NULL, "
                "lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                (status, error_code, error, now, task_id),
            )
            if row and row["assigned_node_id"]:
                self._refresh_node_active_count_tx(db, row["assigned_node_id"], now)

    def request_cancel(self, task_id: str, user_id: int):
        now = time.time()
        with self.transaction() as db:
            row = self._resolve_task_tx(db, task_id)
            if not row:
                raise ValueError("任务不存在")
            if row["status"] in TERMINAL:
                raise ValueError("任务已经结束，无法取消")
            assigned_node_id = row["assigned_node_id"]
            if row["status"] in ("QUEUED", "RETRY_WAIT", "PAUSED_DISK", "READY_TO_PUBLISH"):
                db.execute(
                    "UPDATE tasks SET cancel_requested=1, status='CANCELLED', error_code='CANCELLED', "
                    "error='任务已取消', assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, "
                    "updated_at=? WHERE id=? AND status IN ('QUEUED', 'RETRY_WAIT', 'PAUSED_DISK', 'READY_TO_PUBLISH')",
                    (now, row["id"]),
                )
            else:
                db.execute(
                    "UPDATE tasks SET cancel_requested=1, status='CANCEL_REQUESTED', updated_at=? "
                    "WHERE id=? AND status NOT IN ('COMPLETED', 'FAILED', 'CANCELLED', 'CANCEL_REQUESTED')",
                    (now, row["id"]),
                )
            if assigned_node_id:
                self._refresh_node_active_count_tx(db, assigned_node_id, now)

    def _resolve_task_tx(self, db, task_id: str) -> sqlite3.Row | None:
        raw = str(task_id or "").strip()
        if not raw:
            return None
        row = db.execute("SELECT * FROM tasks WHERE id=?", (raw,)).fetchone()
        if row:
            return row
        if not re.fullmatch(r"[0-9a-fA-F]{4,32}", raw):
            return None
        matches = db.execute(
            "SELECT * FROM tasks WHERE id LIKE ? ORDER BY created_at DESC LIMIT 2",
            (f"{raw.lower()}%",),
        ).fetchall()
        if len(matches) > 1:
            raise ValueError("任务 ID 前缀不唯一，请输入更长的 ID")
        return matches[0] if matches else None

    def cancel_tasks(self, task_ids: list[str] | tuple[str, ...]) -> int:
        clean_ids = [tid for tid in dict.fromkeys(task_ids) if tid]
        if not clean_ids:
            return 0
        now = time.time()
        placeholders = ",".join("?" for _ in clean_ids)
        with self.transaction() as db:
            node_rows = db.execute(
                f"SELECT DISTINCT assigned_node_id FROM tasks WHERE id IN ({placeholders}) "
                f"AND assigned_node_id IS NOT NULL",
                clean_ids,
            ).fetchall()
            cur1 = db.execute(
                f"UPDATE tasks SET cancel_requested=1, status='CANCELLED', error_code='CANCELLED', "
                f"error='任务已取消', assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? "
                f"WHERE id IN ({placeholders}) AND status IN ('QUEUED', 'RETRY_WAIT', 'PAUSED_DISK', 'READY_TO_PUBLISH')",
                [now, *clean_ids],
            )
            cur2 = db.execute(
                f"UPDATE tasks SET cancel_requested=1, status='CANCEL_REQUESTED', updated_at=? "
                f"WHERE id IN ({placeholders}) AND status NOT IN ('COMPLETED', 'FAILED', 'CANCELLED', 'CANCEL_REQUESTED')",
                [now, *clean_ids],
            )
            for node_row in node_rows:
                self._refresh_node_active_count_tx(db, node_row["assigned_node_id"], now)
            return cur1.rowcount + cur2.rowcount

    def next_task(self) -> dict | None:
        now = time.time()
        row = self.connection.execute(
            """SELECT * FROM tasks
               WHERE status='QUEUED' OR (status='RETRY_WAIT' AND next_at <= ?)
               ORDER BY created_at ASC, rowid ASC LIMIT 1""",
            (now,),
        ).fetchone()
        return dict(row) if row else None

    def resume_paused_disk(self) -> int:
        now = time.time()
        with self.transaction() as db:
            cur = db.execute(
                "UPDATE tasks SET status='QUEUED', error_code=NULL, error=NULL, "
                "progress='磁盘空间已恢复，重新排队', updated_at=? "
                "WHERE status='PAUSED_DISK' AND cancel_requested=0",
                (now,),
            )
            return cur.rowcount

    def chapters(self, manga_id: int) -> list[dict]:
        rows = self.connection.execute(
            "SELECT * FROM chapters WHERE manga_id=? ORDER BY ordinal ASC, id ASC",
            (manga_id,),
        ).fetchall()
        return [dict(r) for r in rows]

    def update_chapter(self, chapter_id: int, **kwargs):
        if not kwargs:
            return
        self._validate_columns(kwargs, _CHAPTER_COLUMNS)
        clause = ", ".join(f"{k}=?" for k in kwargs)
        values = list(kwargs.values()) + [chapter_id]
        with self.transaction() as db:
            db.execute(f"UPDATE chapters SET {clause} WHERE id=?", values)

    def update_manga(self, manga_id: int, **kwargs):
        if not kwargs:
            return
        self._validate_columns(kwargs, _MANGA_COLUMNS)
        clause = ", ".join(f"{k}=?" for k in kwargs)
        values = list(kwargs.values()) + [manga_id]
        with self.transaction() as db:
            db.execute(f"UPDATE manga SET {clause} WHERE id=?", values)

    def recover(self, *, multi_node: bool = False):
        """Finalize cancelled tasks and reset interrupted local or expired tasks on master startup."""
        now = time.time()
        with self.transaction() as db:
            if not multi_node:
                db.execute(
                    "UPDATE tasks SET status='CANCELLED', error_code='CANCELLED', "
                    "error='任务已取消；已发布的文件保留', assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? "
                    "WHERE cancel_requested=1 AND status NOT IN ('COMPLETED', 'FAILED', 'CANCELLED')",
                    (now,),
                )
                db.execute(
                    "UPDATE tasks SET status='QUEUED', progress='正在准备重新处理', "
                    "assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? "
                    "WHERE status IN ('DOWNLOADING', 'UPLOADING', 'READY_TO_PUBLISH', 'PUBLISHING', 'CANCEL_REQUESTED')",
                    (now,),
                )
            else:
                # 1. Local / unassigned / expired remote tasks cancelled before shutdown -> CANCELLED
                db.execute(
                    "UPDATE tasks SET status='CANCELLED', error_code='CANCELLED', "
                    "error='任务已取消；已发布的文件保留', assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? "
                    "WHERE cancel_requested=1 AND status NOT IN ('COMPLETED', 'FAILED', 'CANCELLED') "
                    "AND (assigned_node_id IS NULL OR assigned_node_id='local' OR lease_expires_at IS NULL OR lease_expires_at <= ?)",
                    (now, now),
                )
                # 2. Publishing phase already finished image uploads -> return to READY_TO_PUBLISH (skip re-download)
                db.execute(
                    "UPDATE tasks SET status='READY_TO_PUBLISH', phase='publish', "
                    "progress='主节点已重启，等待重新发布', assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? "
                    "WHERE status='PUBLISHING'",
                    (now,),
                )
                # 3. Local / unassigned / expired remote in-flight downloads -> QUEUED
                db.execute(
                    "UPDATE tasks SET status='QUEUED', phase='queued', progress='正在准备重新处理', "
                    "assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? "
                    "WHERE status IN ('DOWNLOADING', 'UPLOADING', 'CANCEL_REQUESTED') "
                    "AND (assigned_node_id IS NULL OR assigned_node_id='local' OR lease_expires_at IS NULL OR lease_expires_at <= ?)",
                    (now, now),
                )
                # 4. Alive remote leases get a short grace extension across master restart
                db.execute(
                    "UPDATE tasks SET lease_expires_at=MAX(lease_expires_at, ?), updated_at=? "
                    "WHERE status IN ('DOWNLOADING', 'UPLOADING', 'CANCEL_REQUESTED') "
                    "AND assigned_node_id IS NOT NULL AND assigned_node_id != 'local' AND lease_expires_at > ?",
                    (now + 30.0, now, now),
                )
                db.execute(
                    "UPDATE nodes SET active_tasks=("
                    "SELECT COUNT(*) FROM tasks WHERE tasks.assigned_node_id=nodes.id "
                    "AND tasks.status IN ('DOWNLOADING', 'UPLOADING', 'CANCEL_REQUESTED')"
                    "), updated_at=?",
                    (now,),
                )
            db.execute(
                "UPDATE batches SET submit_state='READY', updated_at=? "
                "WHERE submit_state='SUBMITTING'",
                (now,),
            )

    def tasks(self, limit: int = 20, active_only: bool = False) -> list[dict]:
        where = "WHERE t.status NOT IN ('COMPLETED', 'FAILED', 'CANCELLED')" if active_only else ""
        rows = self.connection.execute(
            f"""SELECT t.*, m.title, m.source, m.source_id as jm_id, n.name AS assigned_node_name
                FROM tasks t
                JOIN manga m ON m.id = t.manga_id
                LEFT JOIN nodes n ON n.id = t.assigned_node_id
                {where}
                ORDER BY t.created_at DESC, t.rowid DESC LIMIT ?""",
            (limit,),
        ).fetchall()
        return [dict(r) for r in rows]

    def get_setting(self, key: str, default: str = "") -> str:
        row = self.connection.execute("SELECT value FROM settings WHERE key=?", (key,)).fetchone()
        return row["value"] if row else default

    def set_setting(self, key: str, value: str):
        with self.transaction() as db:
            db.execute(
                "INSERT INTO settings(key, value) VALUES (?, ?) "
                "ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                (key, value),
            )

    def get_manga(self, source: str, source_id: str) -> dict | None:
        row = self.connection.execute(
            "SELECT * FROM manga WHERE source=? AND source_id=?",
            (source, source_id),
        ).fetchone()
        return dict(row) if row else None

    def get_manga_with_details(self, source: str, source_id: str) -> dict | None:
        """Fetch a manga with its chapters and tasks from the database without deleting."""
        row = self.connection.execute(
            "SELECT * FROM manga WHERE source=? AND source_id=?",
            (source, source_id),
        ).fetchone()
        if not row:
            return None
        manga_data = dict(row)
        manga_id = manga_data["id"]

        tasks_rows = self.connection.execute(
            "SELECT * FROM tasks WHERE manga_id=? ORDER BY created_at DESC, id DESC",
            (manga_id,),
        ).fetchall()
        manga_data["tasks"] = [dict(r) for r in tasks_rows]

        chapters_rows = self.connection.execute(
            "SELECT * FROM chapters WHERE manga_id=? ORDER BY ordinal ASC, id ASC",
            (manga_id,),
        ).fetchall()
        manga_data["chapters"] = [dict(r) for r in chapters_rows]

        return manga_data

    def list_manga_with_details(self) -> list[dict]:
        """Fetch all manga records with their chapters and tasks, newest first."""
        manga_rows = self.connection.execute(
            "SELECT * FROM manga ORDER BY created_at DESC, id DESC"
        ).fetchall()
        if not manga_rows:
            return []

        chapters_by_manga: dict[int, list[dict]] = {}
        for row in self.connection.execute(
            "SELECT * FROM chapters ORDER BY manga_id ASC, ordinal ASC, id ASC"
        ).fetchall():
            chapters_by_manga.setdefault(row["manga_id"], []).append(dict(row))

        tasks_by_manga: dict[int, list[dict]] = {}
        for row in self.connection.execute(
            "SELECT * FROM tasks ORDER BY created_at DESC, id DESC"
        ).fetchall():
            tasks_by_manga.setdefault(row["manga_id"], []).append(dict(row))

        result = []
        for row in manga_rows:
            manga_data = dict(row)
            manga_id = manga_data["id"]
            manga_data["tasks"] = tasks_by_manga.get(manga_id, [])
            manga_data["chapters"] = chapters_by_manga.get(manga_id, [])
            result.append(manga_data)
        return result

    def count_manga(self) -> int:
        row = self.connection.execute("SELECT COUNT(*) FROM manga").fetchone()
        return int(row[0]) if row else 0

    @staticmethod
    def _decode_json_field(raw, default):
        if raw is None or raw == "":
            return default
        if isinstance(raw, str):
            try:
                return json.loads(raw)
            except json.JSONDecodeError:
                return default
        return raw

    def export_library(self) -> dict:
        """Export all manga, chapters, and tasks into a portable JSON-serializable snapshot."""
        mangas = self.list_manga_with_details()
        exported: list[dict] = []
        for m in mangas:
            chapters = [
                {
                    "source_id": ch["source_id"],
                    "ordinal": ch["ordinal"],
                    "title": ch["title"],
                    "pages": self._decode_json_field(ch.get("pages"), None),
                    "image_urls": self._decode_json_field(ch.get("image_urls"), None),
                    "telegraph_url": ch.get("telegraph_url"),
                    "telegraph_urls": self._decode_json_field(ch.get("telegraph_urls"), None),
                    "status": ch.get("status", "PENDING"),
                }
                for ch in m.get("chapters", [])
            ]
            tasks = [
                {
                    "id": t["id"],
                    "snapshot": self._decode_json_field(t.get("snapshot"), {}),
                    "user_id": t["user_id"],
                    "chat_id": t["chat_id"],
                    "message_id": t.get("message_id"),
                    "channel_message_id": t.get("channel_message_id"),
                    "status": t["status"],
                    "phase": t.get("phase", "queued"),
                    "attempts": t.get("attempts", 0),
                    "next_at": t.get("next_at", 0),
                    "cancel_requested": t.get("cancel_requested", 0),
                    "error_code": t.get("error_code"),
                    "error": t.get("error"),
                    "progress": t.get("progress", ""),
                    "created_at": t["created_at"],
                    "updated_at": t["updated_at"],
                }
                for t in m.get("tasks", [])
            ]
            exported.append({
                "source": m["source"],
                "source_id": m["source_id"],
                "title": m["title"],
                "authors": self._decode_json_field(m.get("authors"), []),
                "tags": self._decode_json_field(m.get("tags"), []),
                "cover_url": m.get("cover_url"),
                "index_url": m.get("index_url"),
                "created_at": m["created_at"],
                "chapters": chapters,
                "tasks": tasks,
            })
        return {
            "version": 1,
            "exported_at": time.time(),
            "manga_count": len(exported),
            "mangas": exported,
        }

    def import_library(self, payload: dict, *, overwrite: bool = False) -> dict[str, int]:
        """Import manga, chapters, and tasks from a backup snapshot into the local database."""
        mangas = payload.get("mangas") if isinstance(payload, dict) else None
        if not isinstance(mangas, list):
            raise TypeError("无效的漫画库备份格式")
        version = payload.get("version", 1)
        if version != 1:
            raise ValueError(f"不支持的备份版本: {version}")

        now = time.time()
        imported_manga = 0
        skipped_manga = 0
        imported_chapters = 0
        imported_tasks = 0

        with self.transaction() as db:
            for entry in payload["mangas"]:
                if not isinstance(entry, dict):
                    continue
                source = str(entry.get("source") or "").strip()
                source_id = str(entry.get("source_id") or "").strip()
                title = str(entry.get("title") or "").strip()
                if not source or not source_id or not title:
                    continue

                existing = db.execute(
                    "SELECT id FROM manga WHERE source=? AND source_id=?",
                    (source, source_id),
                ).fetchone()
                if existing:
                    if not overwrite:
                        skipped_manga += 1
                        continue
                    active = db.execute(
                        "SELECT 1 FROM tasks WHERE manga_id=? AND status NOT IN ('COMPLETED', 'FAILED', 'CANCELLED') LIMIT 1",
                        (existing["id"],),
                    ).fetchone()
                    if active:
                        skipped_manga += 1
                        continue
                    db.execute("DELETE FROM tasks WHERE manga_id=?", (existing["id"],))
                    db.execute("DELETE FROM chapters WHERE manga_id=?", (existing["id"],))
                    db.execute("DELETE FROM manga WHERE id=?", (existing["id"],))

                authors = entry.get("authors") if isinstance(entry.get("authors"), list) else []
                tags = entry.get("tags") if isinstance(entry.get("tags"), list) else []
                created_at = float(entry.get("created_at") or now)
                cursor = db.execute(
                    "INSERT INTO manga(source, source_id, title, authors, tags, cover_url, index_url, created_at) "
                    "VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                    (
                        source,
                        source_id,
                        title,
                        json.dumps(authors, ensure_ascii=False),
                        json.dumps(tags, ensure_ascii=False),
                        entry.get("cover_url"),
                        entry.get("index_url"),
                        created_at,
                    ),
                )
                manga_id = cursor.lastrowid
                imported_manga += 1

                for ch in entry.get("chapters") or ():
                    if not isinstance(ch, dict) or not ch.get("source_id"):
                        continue
                    pages_val = ch.get("pages")
                    pages_str = json.dumps(pages_val, ensure_ascii=False) if isinstance(pages_val, list) else pages_val
                    img_urls_val = ch.get("image_urls")
                    img_urls_str = (
                        json.dumps(img_urls_val, ensure_ascii=False)
                        if isinstance(img_urls_val, list)
                        else img_urls_val
                    )
                    tg_urls_val = ch.get("telegraph_urls")
                    tg_urls_str = (
                        json.dumps(tg_urls_val, ensure_ascii=False)
                        if isinstance(tg_urls_val, list)
                        else tg_urls_val
                    )
                    db.execute(
                        "INSERT INTO chapters(manga_id, source_id, ordinal, title, pages, image_urls, telegraph_url, telegraph_urls, status) "
                        "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) "
                        "ON CONFLICT(manga_id, source_id) DO UPDATE SET "
                        "ordinal=excluded.ordinal, title=excluded.title, pages=excluded.pages, "
                        "image_urls=excluded.image_urls, telegraph_url=excluded.telegraph_url, "
                        "telegraph_urls=excluded.telegraph_urls, status=excluded.status",
                        (
                            manga_id,
                            str(ch["source_id"]),
                            int(ch.get("ordinal") or 1),
                            str(ch.get("title") or ""),
                            pages_str,
                            img_urls_str,
                            ch.get("telegraph_url"),
                            tg_urls_str,
                            str(ch.get("status") or "PENDING"),
                        ),
                    )
                    imported_chapters += 1

                for t in entry.get("tasks") or ():
                    if not isinstance(t, dict):
                        continue
                    raw_tid = str(t.get("id") or "").strip()
                    if not raw_tid or db.execute("SELECT 1 FROM tasks WHERE id=?", (raw_tid,)).fetchone():
                        task_id = uuid.uuid4().hex
                    else:
                        task_id = raw_tid
                    raw_snap = t.get("snapshot")
                    if isinstance(raw_snap, dict):
                        snap_str = json.dumps(raw_snap, ensure_ascii=False)
                    elif isinstance(raw_snap, str) and raw_snap.strip():
                        snap_str = raw_snap
                    else:
                        snap_str = encode_manga(Manga(source=source, source_id=source_id, title=title))
                    raw_status = str(t.get("status") or "COMPLETED")
                    status = raw_status if raw_status in TERMINAL else "CANCELLED"
                    db.execute(
                        "INSERT INTO tasks(id, manga_id, snapshot, user_id, chat_id, message_id, channel_message_id, "
                        "status, phase, attempts, next_at, cancel_requested, error_code, error, progress, created_at, updated_at) "
                        "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                        (
                            task_id,
                            manga_id,
                            snap_str,
                            int(t.get("user_id") or 0),
                            int(t.get("chat_id") or 0),
                            t.get("message_id"),
                            t.get("channel_message_id"),
                            status,
                            str(t.get("phase") or "publish"),
                            int(t.get("attempts") or 0),
                            float(t.get("next_at") or 0),
                            0,
                            t.get("error_code"),
                            t.get("error"),
                            str(t.get("progress") or ""),
                            float(t.get("created_at") or created_at),
                            float(t.get("updated_at") or created_at),
                        ),
                    )
                    imported_tasks += 1

        return {
            "imported_manga": imported_manga,
            "skipped_manga": skipped_manga,
            "imported_chapters": imported_chapters,
            "imported_tasks": imported_tasks,
        }

    def count_active_tasks(self) -> int:
        row = self.connection.execute(
            "SELECT COUNT(*) FROM tasks WHERE status NOT IN ('COMPLETED', 'FAILED', 'CANCELLED')"
        ).fetchone()
        return int(row[0]) if row else 0

    def delete_manga(self, source: str, source_id: str) -> dict | None:
        """Delete a manga and its chapters and tasks from the database."""
        with self.transaction() as db:
            manga_row = db.execute(
                "SELECT * FROM manga WHERE source=? AND source_id=?",
                (source, source_id),
            ).fetchone()
            if not manga_row:
                return None
            manga_data = dict(manga_row)
            manga_id = manga_data["id"]

            tasks_rows = db.execute("SELECT * FROM tasks WHERE manga_id=?", (manga_id,)).fetchall()
            manga_data["tasks"] = [dict(r) for r in tasks_rows]

            chapters_rows = db.execute("SELECT * FROM chapters WHERE manga_id=?", (manga_id,)).fetchall()
            manga_data["chapters"] = [dict(r) for r in chapters_rows]

            db.execute("DELETE FROM tasks WHERE manga_id=?", (manga_id,))
            db.execute("DELETE FROM chapters WHERE manga_id=?", (manga_id,))
            db.execute("DELETE FROM manga WHERE id=?", (manga_id,))

            return manga_data

    def create_batch(
        self,
        user_id: int,
        chat_id: int,
        message_id: int | None,
        items: list[dict],
        *,
        completed: bool = False,
        submit_state: str = "READY",
        submit_progress: str = "",
    ) -> dict:
        batch_id = uuid.uuid4().hex
        now = time.time()
        payload = json.dumps(items, ensure_ascii=False)
        with self.transaction() as db:
            db.execute(
                "INSERT INTO batches(id, user_id, chat_id, message_id, items, completed, submit_state, submit_progress, created_at, updated_at) "
                "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                (batch_id, user_id, chat_id, message_id, payload, int(completed), submit_state, submit_progress, now, now),
            )
            return dict(db.execute("SELECT * FROM batches WHERE id=?", (batch_id,)).fetchone())

    def update_batch(self, batch_id: str, **kwargs):
        if not kwargs:
            return
        if "items" in kwargs and not isinstance(kwargs["items"], str):
            kwargs["items"] = json.dumps(kwargs["items"], ensure_ascii=False)
        if "completed" in kwargs:
            kwargs["completed"] = int(bool(kwargs["completed"]))
        kwargs["updated_at"] = time.time()
        self._validate_columns(kwargs, _BATCH_COLUMNS)
        clause = ", ".join(f"{k}=?" for k in kwargs)
        values = list(kwargs.values()) + [batch_id]
        with self.transaction() as db:
            db.execute(f"UPDATE batches SET {clause} WHERE id=?", values)

    def get_batch(self, batch_id: str) -> dict | None:
        row = self.connection.execute("SELECT * FROM batches WHERE id=?", (batch_id,)).fetchone()
        return dict(row) if row else None

    def active_batches(self, limit: int = 20) -> list[dict]:
        rows = self.connection.execute(
            "SELECT * FROM batches WHERE completed=0 ORDER BY created_at ASC, rowid ASC LIMIT ?",
            (limit,),
        ).fetchall()
        return [dict(r) for r in rows]

    def list_batches(
        self,
        *,
        active_only: bool | None = None,
        limit: int = 20,
        offset: int = 0,
    ) -> tuple[list[dict], int]:
        where = ""
        if active_only is True:
            where = "WHERE completed=0"
        elif active_only is False:
            where = "WHERE completed=1"
        total = int(self.connection.execute(f"SELECT COUNT(*) FROM batches {where}").fetchone()[0])
        rows = self.connection.execute(
            f"SELECT * FROM batches {where} ORDER BY created_at DESC, rowid DESC LIMIT ? OFFSET ?",
            (max(1, min(limit, 100)), max(0, offset)),
        ).fetchall()
        return [dict(r) for r in rows], total

    def mark_batch_completed(self, batch_id: str):
        now = time.time()
        with self.transaction() as db:
            db.execute(
                "UPDATE batches SET completed=1, updated_at=? WHERE id=?",
                (now, batch_id),
            )

    def clear_batches(self) -> int:
        with self.transaction() as db:
            return db.execute("DELETE FROM batches").rowcount

    def get_tasks_by_ids(self, task_ids: list[str] | tuple[str, ...]) -> dict[str, dict]:
        clean_ids = [tid for tid in dict.fromkeys(task_ids) if tid]
        if not clean_ids:
            return {}
        placeholders = ",".join("?" for _ in clean_ids)
        rows = self.connection.execute(
            f"""SELECT t.*, m.title, m.source, m.source_id as jm_id, n.name AS assigned_node_name
                FROM tasks t
                LEFT JOIN manga m ON m.id = t.manga_id
                LEFT JOIN nodes n ON n.id = t.assigned_node_id
                WHERE t.id IN ({placeholders})""",
            clean_ids,
        ).fetchall()
        return {row["id"]: dict(row) for row in rows}

    def overview_stats(self) -> dict:
        manga_total = self.count_manga()
        chapter_total = int(self.connection.execute("SELECT COUNT(*) FROM chapters").fetchone()[0])
        source_rows = self.connection.execute(
            "SELECT source, COUNT(*) as cnt FROM manga GROUP BY source"
        ).fetchall()
        manga_by_source = {row["source"]: int(row["cnt"]) for row in source_rows}

        status_rows = self.connection.execute(
            "SELECT status, COUNT(*) as cnt FROM tasks GROUP BY status"
        ).fetchall()
        task_counts = {row["status"]: int(row["cnt"]) for row in status_rows}

        now_dt = datetime.now()
        midnight_ts = now_dt.replace(hour=0, minute=0, second=0, microsecond=0).timestamp()
        completed_today = int(
            self.connection.execute(
                "SELECT COUNT(*) FROM tasks WHERE status='COMPLETED' AND updated_at >= ?",
                (midnight_ts,),
            ).fetchone()[0]
        )
        active_batches = int(
            self.connection.execute("SELECT COUNT(*) FROM batches WHERE completed=0").fetchone()[0]
        )

        queued_tasks = sum(task_counts.get(s, 0) for s in ("QUEUED", "RETRY_WAIT", "PAUSED_DISK"))
        running_tasks = sum(
            task_counts.get(s, 0)
            for s in ("DOWNLOADING", "UPLOADING", "READY_TO_PUBLISH", "PUBLISHING", "CANCEL_REQUESTED")
        )
        return {
            "manga_total": manga_total,
            "chapter_total": chapter_total,
            "manga_by_source": manga_by_source,
            "task_counts": task_counts,
            "active_tasks": queued_tasks + running_tasks,
            "queued_tasks": queued_tasks,
            "running_tasks": running_tasks,
            "completed_today": completed_today,
            "failed_tasks": task_counts.get("FAILED", 0),
            "cancelled_tasks": task_counts.get("CANCELLED", 0),
            "completed_tasks": task_counts.get("COMPLETED", 0),
            "active_batches": active_batches,
        }

    def upsert_node(
        self,
        node_id: str,
        *,
        name: str,
        role: str = "worker",
        status: str = "ONLINE",
        capabilities: list[str] | tuple[str, ...] = (),
        concurrency_limit: int = 1,
        active_tasks: int = 0,
        last_heartbeat_at: float | None = None,
        meta: dict | None = None,
        endpoint_url: str | None = None,
    ) -> dict:
        now = time.time()
        hb = now if last_heartbeat_at is None else float(last_heartbeat_at)
        caps_json = json.dumps(list(capabilities), ensure_ascii=False)
        meta_json = json.dumps(meta or {}, ensure_ascii=False)
        with self.transaction() as db:
            db.execute(
                """
                INSERT INTO nodes(
                    id, name, role, endpoint_url, status, capabilities,
                    concurrency_limit, active_tasks, last_heartbeat_at, meta, created_at, updated_at
                )
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(id) DO UPDATE SET
                    name=excluded.name,
                    role=excluded.role,
                    endpoint_url=COALESCE(excluded.endpoint_url, nodes.endpoint_url),
                    status=excluded.status,
                    capabilities=excluded.capabilities,
                    concurrency_limit=excluded.concurrency_limit,
                    active_tasks=excluded.active_tasks,
                    last_heartbeat_at=excluded.last_heartbeat_at,
                    meta=excluded.meta,
                    updated_at=excluded.updated_at
                """,
                (
                    node_id,
                    name,
                    role,
                    endpoint_url,
                    status,
                    caps_json,
                    int(concurrency_limit),
                    int(active_tasks),
                    hb,
                    meta_json,
                    now,
                    now,
                ),
            )
            return dict(db.execute("SELECT * FROM nodes WHERE id=?", (node_id,)).fetchone())

    def get_node(self, node_id: str) -> dict | None:
        row = self.connection.execute("SELECT * FROM nodes WHERE id=?", (node_id,)).fetchone()
        return dict(row) if row else None

    def list_nodes(self) -> list[dict]:
        rows = self.connection.execute(
            "SELECT * FROM nodes ORDER BY priority DESC, CASE WHEN role='master' THEN 0 ELSE 1 END, created_at ASC"
        ).fetchall()
        return [dict(r) for r in rows]

    @staticmethod
    def _hash_token(raw_token: str) -> str:
        return hashlib.sha256(raw_token.encode("utf-8")).hexdigest()

    @staticmethod
    def _refresh_node_active_count_tx(db, node_id: str, now: float) -> int:
        cnt = int(
            db.execute(
                "SELECT COUNT(*) FROM tasks WHERE assigned_node_id=? "
                "AND status IN ('DOWNLOADING', 'UPLOADING', 'CANCEL_REQUESTED')",
                (node_id,),
            ).fetchone()[0]
        )
        db.execute(
            "UPDATE nodes SET active_tasks=?, updated_at=? WHERE id=?",
            (cnt, now, node_id),
        )
        return cnt

    def _reclaim_expired_leases_tx(self, db, now: float) -> int:
        expired = db.execute(
            "SELECT id, assigned_node_id, cancel_requested FROM tasks "
            "WHERE status IN ('DOWNLOADING', 'UPLOADING', 'CANCEL_REQUESTED') "
            "AND lease_expires_at IS NOT NULL AND lease_expires_at <= ?",
            (now,),
        ).fetchall()
        if not expired:
            return 0
        affected_nodes: set[str] = set()
        for row in expired:
            if row["assigned_node_id"]:
                affected_nodes.add(str(row["assigned_node_id"]))
            if row["cancel_requested"]:
                db.execute(
                    "UPDATE tasks SET status='CANCELLED', error_code='CANCELLED', "
                    "error='任务已取消（节点租约超时）', assigned_node_id=NULL, "
                    "lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                    (now, row["id"]),
                )
            else:
                db.execute(
                    "UPDATE tasks SET status='QUEUED', phase='queued', "
                    "progress='节点租约超时，已重新排队', assigned_node_id=NULL, "
                    "lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                    (now, row["id"]),
                )
        for nid in affected_nodes:
            self._refresh_node_active_count_tx(db, nid, now)
        return len(expired)

    def reclaim_expired_leases(self) -> int:
        now = time.time()
        with self.transaction() as db:
            return self._reclaim_expired_leases_tx(db, now)

    @staticmethod
    def _normalize_priority(value: int | object) -> int:
        if isinstance(value, bool) or not isinstance(value, int):
            raise TypeError("priority 必须是整数")
        if not (-100 <= value <= 100):
            raise ValueError("priority 必须在 -100 到 100 之间")
        return value

    def create_worker_node(
        self,
        name: str,
        *,
        capabilities: list[str] | tuple[str, ...] = ALL_SOURCES,
        node_id: str | None = None,
        enabled: bool = True,
        endpoint_url: str | None = None,
        affinity_mode: str = "any",
        priority: int = 0,
    ) -> tuple[dict, str]:
        clean_priority = self._normalize_priority(priority)
        clean_name = " ".join(str(name or "").split())[:64]
        if not clean_name:
            raise ValueError("节点名称不能为空")
        nid = str(node_id or f"node-{uuid.uuid4().hex[:12]}").strip()
        if nid == "local" or not re.fullmatch(r"[A-Za-z0-9_-]{2,48}", nid):
            raise ValueError("节点 ID 格式无效")
        caps = [str(c).strip().lower() for c in (capabilities or ALL_SOURCES) if str(c).strip()]
        if not caps:
            caps = list(ALL_SOURCES)
        invalid_caps = [c for c in caps if c not in ALL_SOURCES]
        if invalid_caps:
            raise ValueError(f"不支持的图源: {', '.join(invalid_caps)}")
        caps = list(dict.fromkeys(caps))

        raw_token = secrets.token_urlsafe(32)
        token_hash = self._hash_token(raw_token)
        token_prefix = raw_token[:8]
        now = time.time()
        with self.transaction() as db:
            if db.execute("SELECT 1 FROM nodes WHERE id=?", (nid,)).fetchone():
                raise ValueError(f"节点 ID 已存在: {nid}")
            db.execute(
                """
                INSERT INTO nodes(
                    id, name, role, endpoint_url, token_hash, token_prefix, status,
                    capabilities, concurrency_limit, active_tasks, last_heartbeat_at,
                    drain_requested, enabled, affinity_mode, priority, meta, created_at, updated_at
                )
                VALUES (?, ?, 'worker', ?, ?, ?, 'OFFLINE', ?, 1, 0, 0, 0, ?, ?, ?, '{}', ?, ?)
                """,
                (
                    nid,
                    clean_name,
                    endpoint_url,
                    token_hash,
                    token_prefix,
                    json.dumps(caps, ensure_ascii=False),
                    int(bool(enabled)),
                    affinity_mode,
                    clean_priority,
                    now,
                    now,
                ),
            )
            row = dict(db.execute("SELECT * FROM nodes WHERE id=?", (nid,)).fetchone())
            return row, raw_token

    def rotate_node_token(self, node_id: str) -> tuple[dict, str]:
        if node_id == "local":
            raise ValueError("本地主节点无需接入令牌")
        raw_token = secrets.token_urlsafe(32)
        token_hash = self._hash_token(raw_token)
        token_prefix = raw_token[:8]
        now = time.time()
        with self.transaction() as db:
            cur = db.execute(
                "UPDATE nodes SET token_hash=?, token_prefix=?, updated_at=? WHERE id=? AND role='worker'",
                (token_hash, token_prefix, now, node_id),
            )
            if cur.rowcount == 0:
                raise ValueError("节点不存在")
            row = dict(db.execute("SELECT * FROM nodes WHERE id=?", (node_id,)).fetchone())
            return row, raw_token

    def update_node_config(
        self,
        node_id: str,
        *,
        name: str | None = None,
        capabilities: list[str] | tuple[str, ...] | None = None,
        drain_requested: bool | None = None,
        enabled: bool | None = None,
        affinity_mode: str | None = None,
        priority: int | None = None,
    ) -> dict:
        updates: dict[str, object] = {}
        if name is not None:
            clean_name = " ".join(str(name).split())[:64]
            if not clean_name:
                raise ValueError("节点名称不能为空")
            updates["name"] = clean_name
        if capabilities is not None:
            if node_id == "local":
                raise ValueError("本地主节点图源能力由配置文件控制")
            caps = [str(c).strip().lower() for c in capabilities if str(c).strip()]
            if not caps:
                raise ValueError("至少保留一个支持的图源")
            invalid_caps = [c for c in caps if c not in ALL_SOURCES]
            if invalid_caps:
                raise ValueError(f"不支持的图源: {', '.join(invalid_caps)}")
            updates["capabilities"] = json.dumps(list(dict.fromkeys(caps)), ensure_ascii=False)
        if drain_requested is not None:
            updates["drain_requested"] = int(bool(drain_requested))
        if enabled is not None:
            updates["enabled"] = int(bool(enabled))
        if affinity_mode is not None:
            clean_mode = str(affinity_mode).strip().lower() or "any"
            if clean_mode not in {"any", "affinity", "strict", "preferred"}:
                raise ValueError(f"不支持的 affinity_mode: {clean_mode}")
            updates["affinity_mode"] = clean_mode
        if priority is not None:
            updates["priority"] = self._normalize_priority(priority)

        if not updates:
            row = self.get_node(node_id)
            if not row:
                raise ValueError("节点不存在")
            return row

        updates["updated_at"] = time.time()
        self._validate_columns(updates, _NODE_COLUMNS)
        clause = ", ".join(f"{k}=?" for k in updates)
        values = list(updates.values()) + [node_id]
        with self.transaction() as db:
            cur = db.execute(f"UPDATE nodes SET {clause} WHERE id=?", values)
            if cur.rowcount == 0:
                raise ValueError("节点不存在")
            return dict(db.execute("SELECT * FROM nodes WHERE id=?", (node_id,)).fetchone())

    def delete_node(self, node_id: str) -> bool:
        if node_id == "local":
            raise ValueError("不能删除本地主节点")
        now = time.time()
        with self.transaction() as db:
            self._reclaim_expired_leases_tx(db, now)
            node = db.execute("SELECT * FROM nodes WHERE id=?", (node_id,)).fetchone()
            if not node:
                raise ValueError("节点不存在")
            active_cnt = int(
                db.execute(
                    "SELECT COUNT(*) FROM tasks WHERE assigned_node_id=? AND status NOT IN ('COMPLETED','FAILED','CANCELLED')",
                    (node_id,),
                ).fetchone()[0]
            )
            if active_cnt > 0:
                raise ValueError("该节点当前仍有正在执行的任务，请先排空或取消任务后再删除")
            db.execute("DELETE FROM nodes WHERE id=?", (node_id,))
            return True

    def authenticate_worker_token(self, raw_token: str) -> dict | None:
        token = (raw_token or "").strip()
        if not token:
            return None
        candidate_hash = self._hash_token(token)
        rows = self.connection.execute(
            "SELECT * FROM nodes WHERE role='worker' AND token_hash IS NOT NULL"
        ).fetchall()
        matched: dict | None = None
        for row in rows:
            stored_hash = str(row["token_hash"] or "")
            if hmac.compare_digest(stored_hash, candidate_hash):
                matched = dict(row)
        return matched

    def record_node_heartbeat(
        self,
        node_id: str,
        *,
        status: str = "ONLINE",
        worker_capabilities: list[str] | tuple[str, ...] | None = None,
        meta: dict | None = None,
        last_error: str | None = None,
        active_task_id: str | None = None,
    ) -> dict:
        now = time.time()
        with self.transaction() as db:
            self._reclaim_expired_leases_tx(db, now)
            row = db.execute("SELECT * FROM nodes WHERE id=?", (node_id,)).fetchone()
            if not row:
                raise ValueError("节点不存在")

            existing_meta = self._decode_json_field(row["meta"], {})
            if not isinstance(existing_meta, dict):
                existing_meta = {}
            merged_meta = dict(existing_meta)
            if isinstance(meta, dict):
                candidate_meta = dict(merged_meta)
                for mk, mv in meta.items():
                    if isinstance(mk, str) and mk != "worker_capabilities" and len(mk) <= 64:
                        candidate_meta[mk] = mv
                if len(json.dumps(candidate_meta, ensure_ascii=False).encode("utf-8")) <= 16384:
                    merged_meta = candidate_meta
            if worker_capabilities is not None:
                clean_caps = [
                    str(c).strip().lower()
                    for c in worker_capabilities
                    if str(c).strip().lower() in ALL_SOURCES
                ]
                merged_meta["worker_capabilities"] = list(dict.fromkeys(clean_caps))

            active_cnt = self._refresh_node_active_count_tx(db, node_id, now)
            if not row["enabled"]:
                effective_status = "DISABLED"
            elif row["drain_requested"]:
                effective_status = "DRAINING"
            elif status in {"ONLINE", "DEGRADED", "OFFLINE"}:
                effective_status = status
            else:
                effective_status = "ONLINE"

            update_error = row["last_error"] if last_error is None else (str(last_error)[:500] or None)
            db.execute(
                "UPDATE nodes SET status=?, active_tasks=?, last_heartbeat_at=?, meta=?, last_error=?, updated_at=? WHERE id=?",
                (
                    effective_status,
                    active_cnt,
                    now,
                    json.dumps(merged_meta, ensure_ascii=False),
                    update_error,
                    now,
                    node_id,
                ),
            )

            cancel_requested = False
            if active_task_id:
                task_row = db.execute(
                    "SELECT cancel_requested, assigned_node_id, status FROM tasks WHERE id=?",
                    (active_task_id,),
                ).fetchone()
                if task_row and task_row["assigned_node_id"] == node_id and task_row["cancel_requested"]:
                    cancel_requested = True

            updated_node = dict(db.execute("SELECT * FROM nodes WHERE id=?", (node_id,)).fetchone())
            updated_node["cancel_requested"] = cancel_requested
            return updated_node

    def _effective_node_capabilities(self, node_row: dict | sqlite3.Row, override_caps=None) -> set[str]:
        admin_caps_raw = self._decode_json_field(node_row["capabilities"], list(ALL_SOURCES))
        admin_caps = {
            str(c).strip().lower()
            for c in (admin_caps_raw if isinstance(admin_caps_raw, list) else ALL_SOURCES)
            if str(c).strip().lower() in ALL_SOURCES
        }
        if override_caps is not None:
            worker_caps = {
                str(c).strip().lower()
                for c in override_caps
                if str(c).strip().lower() in ALL_SOURCES
            }
            return admin_caps & worker_caps
        meta = self._decode_json_field(node_row["meta"], {})
        if isinstance(meta, dict) and isinstance(meta.get("worker_capabilities"), list):
            worker_caps = {
                str(c).strip().lower()
                for c in meta["worker_capabilities"]
                if str(c).strip().lower() in ALL_SOURCES
            }
            return admin_caps & worker_caps
        return admin_caps

    def claim_task(
        self,
        node_id: str,
        worker_capabilities: list[str] | tuple[str, ...] | None = None,
        *,
        lease_seconds: float = 120.0,
        dispatch_policy: str = "affinity",
        stale_seconds: float = 90.0,
        affinity_grace_seconds: float = 10.0,
    ) -> dict | None:
        now = time.time()
        lease_ttl = max(30.0, float(lease_seconds))
        with self.transaction() as db:
            self._reclaim_expired_leases_tx(db, now)

            node_row = db.execute("SELECT * FROM nodes WHERE id=?", (node_id,)).fetchone()
            if not node_row or not node_row["enabled"] or node_row["drain_requested"]:
                return None

            # Enforce strict per-node cap: 1 active book per node.
            active_cnt = self._refresh_node_active_count_tx(db, node_id, now)
            if active_cnt >= 1:
                return None

            my_caps = self._effective_node_capabilities(node_row, worker_capabilities)
            if not my_caps:
                return None

            cap_list = sorted(my_caps)
            cap_placeholders = ",".join("?" for _ in cap_list)
            candidates = db.execute(
                f"""
                SELECT t.*, m.source, m.source_id AS manga_source_id, m.title AS manga_title
                FROM tasks t
                JOIN manga m ON m.id = t.manga_id
                WHERE (t.status='QUEUED' OR (t.status='RETRY_WAIT' AND t.phase!='publish' AND t.next_at <= ?))
                  AND t.assigned_node_id IS NULL
                  AND t.cancel_requested = 0
                  AND LOWER(m.source) IN ({cap_placeholders})
                ORDER BY t.created_at ASC, t.rowid ASC
                LIMIT 100
                """,
                [now, *cap_list],
            ).fetchall()
            if not candidates:
                return None

            policy = (dispatch_policy or "affinity").strip().lower()
            my_priority = int(node_row["priority"] or 0)
            specialized_online_sources: set[str] = set()
            specialized_idle_sources: set[str] = set()
            higher_priority_idle_sources: set[str] = set()
            is_full_node = len(my_caps) >= len(ALL_SOURCES)
            check_affinity = policy in {"affinity", "strict"} and is_full_node
            peer_active_map = {
                r[0]: int(r[1])
                for r in db.execute(
                    "SELECT assigned_node_id, COUNT(*) FROM tasks "
                    "WHERE assigned_node_id IS NOT NULL "
                    "AND status IN ('DOWNLOADING', 'UPLOADING', 'CANCEL_REQUESTED') "
                    "GROUP BY assigned_node_id"
                ).fetchall()
            }
            all_nodes = db.execute(
                "SELECT * FROM nodes WHERE enabled=1 AND drain_requested=0 "
                "AND concurrency_limit > 0 AND status NOT IN ('DISABLED', 'OFFLINE')"
            ).fetchall()
            online_peers: list[tuple[sqlite3.Row, set[str], bool, int]] = []
            all_specialized_online_sources: set[str] = set() if is_full_node else set(my_caps)
            for peer in all_nodes:
                if peer["id"] == node_id:
                    continue
                hb_at = float(peer["last_heartbeat_at"] or 0.0)
                if hb_at <= 0 or (now - hb_at) > stale_seconds:
                    continue
                peer_caps = self._effective_node_capabilities(peer)
                if not peer_caps:
                    continue
                peer_idle = peer_active_map.get(peer["id"], 0) == 0
                peer_priority = int(peer["priority"] or 0)
                if len(peer_caps) < len(ALL_SOURCES):
                    all_specialized_online_sources.update(peer_caps)
                online_peers.append((peer, peer_caps, peer_idle, peer_priority))

            for _, peer_caps, peer_idle, peer_priority in online_peers:
                if peer_idle and peer_priority > my_priority:
                    peer_is_full = len(peer_caps) >= len(ALL_SOURCES)
                    for cap in peer_caps:
                        # Under strict policy, a full-capability peer cannot claim sources
                        # covered by an online specialized node, so don't yield to it.
                        if policy == "strict" and peer_is_full and cap in all_specialized_online_sources:
                            continue
                        higher_priority_idle_sources.add(cap)
                if check_affinity and len(peer_caps) < len(ALL_SOURCES):
                    specialized_online_sources.update(peer_caps)
                    # Only yield to a specialized peer when its priority >= ours so
                    # specialized/full nodes never mutually defer to each other.
                    if peer_idle and (policy == "strict" or peer_priority >= my_priority):
                        specialized_idle_sources.update(peer_caps)

            chosen = None
            fallback = None
            for cand in candidates:
                src = str(cand["source"] or "").lower()
                if src not in my_caps:
                    continue
                if policy == "strict" and is_full_node and src in specialized_online_sources:
                    continue
                task_age = max(0.0, now - float(cand["created_at"] or now))
                if src in higher_priority_idle_sources:
                    if task_age < affinity_grace_seconds:
                        continue
                    if fallback is None:
                        fallback = cand
                    continue
                if policy == "affinity" and is_full_node and src in specialized_idle_sources:
                    if task_age < affinity_grace_seconds:
                        continue
                    if fallback is None:
                        fallback = cand
                    continue
                chosen = cand
                break

            if chosen is None:
                chosen = fallback
            if chosen is None:
                return None

            lease_token = uuid.uuid4().hex
            lease_expires_at = now + lease_ttl
            node_name = str(node_row["name"] or node_id)
            db.execute(
                """
                UPDATE tasks
                SET status='DOWNLOADING',
                    phase='download',
                    assigned_node_id=?,
                    lease_token=?,
                    lease_expires_at=?,
                    started_at=COALESCE(started_at, ?),
                    progress=?,
                    updated_at=?
                WHERE id=? AND assigned_node_id IS NULL
                  AND status IN ('QUEUED', 'RETRY_WAIT')
                """,
                (
                    node_id,
                    lease_token,
                    lease_expires_at,
                    now,
                    f"已分配节点 {node_name}，准备下载",
                    now,
                    chosen["id"],
                ),
            )
            claimed_row = db.execute(
                "SELECT t.*, m.source, m.source_id AS jm_id, m.title FROM tasks t "
                "JOIN manga m ON m.id = t.manga_id WHERE t.id=?",
                (chosen["id"],),
            ).fetchone()
            if not claimed_row or claimed_row["lease_token"] != lease_token:
                return None

            self._refresh_node_active_count_tx(db, node_id, now)
            chapters = [
                dict(r)
                for r in db.execute(
                    "SELECT * FROM chapters WHERE manga_id=? ORDER BY ordinal ASC, id ASC",
                    (claimed_row["manga_id"],),
                ).fetchall()
            ]
            result = dict(claimed_row)
            result["chapters"] = chapters
            return result

    def _verify_lease_tx(self, db, task_id: str, node_id: str, lease_token: str) -> sqlite3.Row:
        row = db.execute("SELECT * FROM tasks WHERE id=?", (task_id,)).fetchone()
        expires_at = row["lease_expires_at"] if row else None
        expired = expires_at is None or float(expires_at) <= time.time()
        stored_token = str(row["lease_token"] or "") if row else ""
        if (
            not row
            or row["assigned_node_id"] != node_id
            or not lease_token
            or not hmac.compare_digest(stored_token.encode("utf-8"), str(lease_token).encode("utf-8"))
            or row["status"] not in ACTIVE_LEASE_STATUSES
            or expired
        ):
            raise LeaseConflictError("任务租约已失效或已被其他节点接管")
        return row

    def verify_task_lease(self, task_id: str, node_id: str, lease_token: str) -> dict:
        with self.transaction() as db:
            return dict(self._verify_lease_tx(db, task_id, node_id, lease_token))

    def renew_task_lease(
        self,
        task_id: str,
        node_id: str,
        lease_token: str,
        *,
        lease_seconds: float = 120.0,
        status: str | None = None,
        phase: str | None = None,
        progress: str | None = None,
    ) -> dict:
        now = time.time()
        lease_ttl = max(30.0, float(lease_seconds))
        with self.transaction() as db:
            row = self._verify_lease_tx(db, task_id, node_id, lease_token)
            lease_expires_at = now + lease_ttl
            updates: dict[str, object] = {
                "lease_expires_at": lease_expires_at,
                "updated_at": now,
            }
            if not row["cancel_requested"]:
                if status in {"DOWNLOADING", "UPLOADING"}:
                    updates["status"] = status
                if phase in {"download", "upload"}:
                    updates["phase"] = phase
                if progress is not None:
                    updates["progress"] = str(progress)[:300]
            clause = ", ".join(f"{k}=?" for k in updates)
            db.execute(f"UPDATE tasks SET {clause} WHERE id=?", [*updates.values(), task_id])
            db.execute(
                "UPDATE nodes SET last_heartbeat_at=?, updated_at=? WHERE id=?",
                (now, now, node_id),
            )
            return {
                "lease_expires_at": lease_expires_at,
                "cancel_requested": bool(row["cancel_requested"]),
            }

    def save_chapter_checkpoint(
        self,
        task_id: str,
        node_id: str,
        lease_token: str,
        chapter_id: int,
        *,
        pages: list[dict] | None = None,
        image_urls: list[str] | None = None,
        lease_seconds: float = 120.0,
    ) -> dict:
        now = time.time()
        lease_ttl = max(30.0, float(lease_seconds))
        with self.transaction() as db:
            row = self._verify_lease_tx(db, task_id, node_id, lease_token)
            ch_row = db.execute(
                "SELECT * FROM chapters WHERE id=? AND manga_id=?",
                (chapter_id, row["manga_id"]),
            ).fetchone()
            if not ch_row:
                raise ValueError("章节不属于当前任务")
            ch_updates: dict[str, object] = {}
            if pages is not None:
                ch_updates["pages"] = json.dumps(pages, ensure_ascii=False)
            if image_urls is not None:
                ch_updates["image_urls"] = json.dumps(image_urls, ensure_ascii=False)
            if ch_updates:
                clause = ", ".join(f"{k}=?" for k in ch_updates)
                db.execute(f"UPDATE chapters SET {clause} WHERE id=?", [*ch_updates.values(), chapter_id])
            lease_expires_at = now + lease_ttl
            db.execute(
                "UPDATE tasks SET lease_expires_at=?, updated_at=? WHERE id=?",
                (lease_expires_at, now, task_id),
            )
            db.execute(
                "UPDATE nodes SET last_heartbeat_at=?, updated_at=? WHERE id=?",
                (now, now, node_id),
            )
            return {
                "lease_expires_at": lease_expires_at,
                "cancel_requested": bool(row["cancel_requested"]),
            }

    def complete_task_download(
        self,
        task_id: str,
        node_id: str,
        lease_token: str,
        chapters_payload: list[dict] | None = None,
    ) -> dict:
        now = time.time()
        with self.transaction() as db:
            row = self._verify_lease_tx(db, task_id, node_id, lease_token)
            if row["cancel_requested"]:
                db.execute(
                    "UPDATE tasks SET status='CANCELLED', error_code='CANCELLED', "
                    "error='任务已取消；已发布的文件保留', assigned_node_id=NULL, "
                    "lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                    (now, task_id),
                )
                self._refresh_node_active_count_tx(db, node_id, now)
                return dict(db.execute("SELECT * FROM tasks WHERE id=?", (task_id,)).fetchone())

            if chapters_payload:
                for entry in chapters_payload:
                    ch_id = int(entry["chapter_id"])
                    ch_updates: dict[str, object] = {}
                    if entry.get("pages") is not None:
                        ch_updates["pages"] = json.dumps(entry["pages"], ensure_ascii=False)
                    if entry.get("image_urls") is not None:
                        ch_updates["image_urls"] = json.dumps(entry["image_urls"], ensure_ascii=False)
                    if ch_updates:
                        clause = ", ".join(f"{k}=?" for k in ch_updates)
                        cur = db.execute(
                            f"UPDATE chapters SET {clause} WHERE id=? AND manga_id=?",
                            [*ch_updates.values(), ch_id, row["manga_id"]],
                        )
                        if cur.rowcount == 0:
                            raise ValueError(f"章节 {ch_id} 不属于当前任务")

            ch_rows = db.execute(
                "SELECT id, ordinal, telegraph_url, image_urls FROM chapters WHERE manga_id=?",
                (row["manga_id"],),
            ).fetchall()
            for ch in ch_rows:
                if ch["telegraph_url"]:
                    continue
                urls = self._decode_json_field(ch["image_urls"], [])
                if not urls:
                    raise ValueError(f"第 {ch['ordinal']} 话尚未完成图片上传")

            db.execute(
                """
                UPDATE tasks
                SET status='READY_TO_PUBLISH',
                    phase='publish',
                    assigned_node_id=NULL,
                    lease_token=NULL,
                    lease_expires_at=NULL,
                    uploaded_at=?,
                    progress='图片已上传，等待主节点生成 Telegraph 并发布',
                    updated_at=?
                WHERE id=?
                """,
                (now, now, task_id),
            )
            self._refresh_node_active_count_tx(db, node_id, now)
            return dict(db.execute("SELECT * FROM tasks WHERE id=?", (task_id,)).fetchone())

    def fail_task_lease(
        self,
        task_id: str,
        node_id: str,
        lease_token: str,
        *,
        error_code: str,
        error: str,
        retryable: bool = False,
        delay: float = 0.0,
        cancelled: bool = False,
        retry_max_attempts: int = 3,
        pause_on_disk_low: bool = False,
    ) -> dict:
        now = time.time()
        with self.transaction() as db:
            row = self._verify_lease_tx(db, task_id, node_id, lease_token)
            clean_code = str(error_code or "INTERNAL")[:64]
            clean_err = str(error or "节点执行失败")[:500]
            attempts = int(row["attempts"] or 0) + 1

            try:
                safe_delay = float(delay or 0.0)
            except (TypeError, ValueError):
                safe_delay = 0.0
            if not math.isfinite(safe_delay):
                safe_delay = 0.0
            safe_delay = max(0.0, min(safe_delay, 3600.0))

            if cancelled or row["cancel_requested"] or clean_code == "CANCELLED":
                db.execute(
                    "UPDATE tasks SET status='CANCELLED', error_code='CANCELLED', error=?, "
                    "assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                    (clean_err or "任务已取消", now, task_id),
                )
            elif clean_code == "DISK_LOW" and (pause_on_disk_low or attempts >= max(retry_max_attempts, 5)):
                db.execute(
                    "UPDATE tasks SET status='PAUSED_DISK', attempts=?, error_code=?, error=?, "
                    "assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                    (attempts, clean_code, clean_err, now, task_id),
                )
            elif clean_code == "DISK_LOW":
                disk_wait = min(60.0, 5.0 * (2 ** min(attempts - 1, 4)))
                db.execute(
                    "UPDATE tasks SET status='RETRY_WAIT', phase='queued', attempts=?, next_at=?, "
                    "error_code=?, error=?, progress=?, assigned_node_id=NULL, "
                    "lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                    (
                        attempts,
                        now + disk_wait,
                        clean_code,
                        clean_err,
                        f"节点磁盘空间不足，等待重新调度: {clean_err}"[:300],
                        now,
                        task_id,
                    ),
                )
            elif retryable and attempts < retry_max_attempts:
                wait_sec = max(safe_delay, float(min(300, 2**attempts)))
                db.execute(
                    "UPDATE tasks SET status='RETRY_WAIT', phase='queued', attempts=?, next_at=?, "
                    "error_code=?, error=?, progress=?, assigned_node_id=NULL, "
                    "lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                    (
                        attempts,
                        now + wait_sec,
                        clean_code,
                        clean_err,
                        f"重试等待中 (第 {attempts}/{retry_max_attempts} 次): {clean_err}"[:300],
                        now,
                        task_id,
                    ),
                )
            else:
                db.execute(
                    "UPDATE tasks SET status='FAILED', attempts=?, error_code=?, error=?, "
                    "assigned_node_id=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=? WHERE id=?",
                    (attempts, clean_code, clean_err, now, task_id),
                )

            if not (cancelled or row["cancel_requested"] or clean_code == "CANCELLED"):
                db.execute(
                    "UPDATE nodes SET last_error=?, updated_at=? WHERE id=?",
                    (f"[{clean_code}] {clean_err}"[:500], now, node_id),
                )
            self._refresh_node_active_count_tx(db, node_id, now)
            return dict(db.execute("SELECT * FROM tasks WHERE id=?", (task_id,)).fetchone())

    def claim_publish_task(self) -> dict | None:
        now = time.time()
        with self.transaction() as db:
            row = db.execute(
                "SELECT * FROM tasks WHERE (status='READY_TO_PUBLISH' "
                "OR (status='RETRY_WAIT' AND phase='publish' AND next_at <= ?)) "
                "AND cancel_requested=0 "
                "ORDER BY COALESCE(uploaded_at, updated_at) ASC, rowid ASC LIMIT 1",
                (now,),
            ).fetchone()
            if not row:
                return None
            db.execute(
                "UPDATE tasks SET status='PUBLISHING', phase='publish', "
                "progress='正在生成 Telegraph 页面并发布到频道', updated_at=? "
                "WHERE id=? AND (status='READY_TO_PUBLISH' OR status='RETRY_WAIT')",
                (now, row["id"]),
            )
            return dict(db.execute("SELECT * FROM tasks WHERE id=?", (row["id"],)).fetchone())

    def get_node_active_tasks(self) -> dict[str, dict]:
        rows = self.connection.execute(
            """
            SELECT t.id, t.assigned_node_id, t.status, t.progress, t.snapshot,
                   m.title, m.source, m.source_id
            FROM tasks t
            LEFT JOIN manga m ON m.id = t.manga_id
            WHERE t.assigned_node_id IS NOT NULL
              AND t.status IN ('DOWNLOADING', 'UPLOADING', 'CANCEL_REQUESTED')
            ORDER BY t.updated_at DESC
            """
        ).fetchall()
        result: dict[str, dict] = {}
        for row in rows:
            nid = str(row["assigned_node_id"])
            if nid in result:
                continue
            snap = self._decode_json_field(row["snapshot"], {})
            result[nid] = {
                "id": row["id"],
                "status": row["status"],
                "progress": row["progress"] or "",
                "title": str(row["title"] or snap.get("title") or "")[:120],
                "source": str(row["source"] or snap.get("source") or ""),
                "source_id": str(row["source_id"] or snap.get("source_id") or ""),
            }
        return result

    def search_manga(
        self,
        *,
        query: str = "",
        source: str = "",
        status: str = "",
        sort: str = "newest",
        page: int = 1,
        page_size: int = 20,
    ) -> dict:
        page = max(1, int(page))
        page_size = max(1, min(int(page_size), 100))

        latest_task_cte = """
            WITH latest_tasks AS (
                SELECT t.*,
                       ROW_NUMBER() OVER (PARTITION BY t.manga_id ORDER BY t.created_at DESC, t.rowid DESC) AS rn
                FROM tasks t
            ),
            chapter_stats AS (
                SELECT manga_id,
                       COUNT(*) AS chapter_count,
                       SUM(CASE WHEN telegraph_url IS NOT NULL AND telegraph_url != '' THEN 1 ELSE 0 END) AS uploaded_chapter_count,
                       MIN(CASE WHEN telegraph_url IS NOT NULL AND telegraph_url != '' THEN telegraph_url END) AS first_telegraph_url
                FROM chapters
                GROUP BY manga_id
            ),
            channel_msgs AS (
                SELECT manga_id,
                       MAX(channel_message_id) AS latest_channel_message_id
                FROM tasks
                WHERE channel_message_id IS NOT NULL
                GROUP BY manga_id
            )
        """
        base_from = """
            FROM manga m
            LEFT JOIN latest_tasks lt ON lt.manga_id = m.id AND lt.rn = 1
            LEFT JOIN chapter_stats cs ON cs.manga_id = m.id
            LEFT JOIN channel_msgs cm ON cm.manga_id = m.id
        """

        conditions: list[str] = []
        params: list = []

        clean_source = _SOURCE_ALIASES.get(source.strip().lower(), source.strip().lower())
        if clean_source and clean_source != "all":
            conditions.append("m.source = ?")
            params.append(clean_source)

        clean_query = " ".join(query.strip().split())
        if clean_query:
            pattern = f"%{_escape_like(clean_query)}%"
            sub_clauses = [
                "m.title LIKE ? ESCAPE '\\'",
                "m.authors LIKE ? ESCAPE '\\'",
                "m.tags LIKE ? ESCAPE '\\'",
                "m.source_id LIKE ? ESCAPE '\\'",
            ]
            sub_params = [pattern, pattern, pattern, pattern]
            prefix_match = re.fullmatch(r"(JM|EX|EH|NH)([0-9]{1,16})", clean_query, re.IGNORECASE)
            if prefix_match:
                mapped_source = _DISPLAY_PREFIX_SOURCES[prefix_match.group(1).upper()]
                id_pattern = f"%{_escape_like(prefix_match.group(2))}%"
                sub_clauses.append("(m.source = ? AND m.source_id LIKE ? ESCAPE '\\')")
                sub_params.extend([mapped_source, id_pattern])
            conditions.append("(" + " OR ".join(sub_clauses) + ")")
            params.extend(sub_params)

        clean_status = status.strip().lower()
        if clean_status == "completed":
            conditions.append("lt.status = 'COMPLETED'")
        elif clean_status == "active":
            conditions.append("lt.status IS NOT NULL AND lt.status NOT IN ('COMPLETED', 'FAILED', 'CANCELLED')")
        elif clean_status == "failed":
            conditions.append("lt.status IN ('FAILED', 'CANCELLED')")
        elif clean_status == "no_telegraph":
            conditions.append(
                "(COALESCE(cs.chapter_count, 0) = 0 OR COALESCE(cs.uploaded_chapter_count, 0) < COALESCE(cs.chapter_count, 0))"
            )

        where_sql = f"WHERE {' AND '.join(conditions)}" if conditions else ""
        order_map = {
            "newest": "m.created_at DESC, m.id DESC",
            "oldest": "m.created_at ASC, m.id ASC",
            "title": "m.title COLLATE NOCASE ASC, m.id DESC",
            "chapters": "COALESCE(cs.chapter_count, 0) DESC, m.created_at DESC, m.id DESC",
        }
        order_sql = order_map.get(sort, order_map["newest"])

        total = int(
            self.connection.execute(
                f"{latest_task_cte} SELECT COUNT(*) {base_from} {where_sql}",
                params,
            ).fetchone()[0]
        )

        offset = (page - 1) * page_size
        rows = self.connection.execute(
            f"""
            {latest_task_cte}
            SELECT
                m.*,
                COALESCE(cs.chapter_count, 0) AS chapter_count,
                COALESCE(cs.uploaded_chapter_count, 0) AS uploaded_chapter_count,
                cs.first_telegraph_url,
                cm.latest_channel_message_id,
                lt.id AS latest_task_id,
                lt.status AS latest_task_status,
                lt.phase AS latest_task_phase,
                lt.progress AS latest_task_progress,
                lt.error_code AS latest_task_error_code,
                lt.error AS latest_task_error,
                lt.channel_message_id AS latest_task_channel_message_id,
                lt.updated_at AS latest_task_updated_at
            {base_from}
            {where_sql}
            ORDER BY {order_sql}
            LIMIT ? OFFSET ?
            """,
            [*params, page_size, offset],
        ).fetchall()

        manga_ids = [int(r["id"]) for r in rows]
        pages_count_by_manga: dict[int, int] = {}
        if manga_ids:
            placeholders = ",".join("?" for _ in manga_ids)
            ch_rows = self.connection.execute(
                f"SELECT manga_id, pages FROM chapters WHERE manga_id IN ({placeholders}) AND pages IS NOT NULL",
                manga_ids,
            ).fetchall()
            for ch in ch_rows:
                raw_pages = self._decode_json_field(ch["pages"], [])
                if isinstance(raw_pages, list):
                    mid = int(ch["manga_id"])
                    pages_count_by_manga[mid] = pages_count_by_manga.get(mid, 0) + len(raw_pages)

        items: list[dict] = []
        for r in rows:
            row = dict(r)
            mid = int(row["id"])
            authors = self._decode_json_field(row.get("authors"), [])
            tags = self._decode_json_field(row.get("tags"), [])
            latest_task = None
            if row.get("latest_task_id"):
                latest_task = {
                    "id": row["latest_task_id"],
                    "status": row["latest_task_status"],
                    "phase": row["latest_task_phase"],
                    "progress": row["latest_task_progress"] or "",
                    "error_code": row["latest_task_error_code"],
                    "error": row["latest_task_error"],
                    "channel_message_id": row["latest_task_channel_message_id"],
                    "updated_at": row["latest_task_updated_at"],
                }
            items.append({
                "id": mid,
                "source": row["source"],
                "source_id": row["source_id"],
                "display_id": manga_display_id(row["source"], str(row["source_id"])),
                "title": row["title"],
                "authors": authors if isinstance(authors, list) else [],
                "tags": tags if isinstance(tags, list) else [],
                "cover_url": row.get("cover_url"),
                "index_url": row.get("index_url"),
                "telegraph_preview_url": row.get("index_url") or row.get("first_telegraph_url"),
                "created_at": row["created_at"],
                "chapter_count": int(row["chapter_count"]),
                "uploaded_chapter_count": int(row["uploaded_chapter_count"]),
                "total_pages": pages_count_by_manga.get(mid, 0),
                "channel_message_id": row.get("latest_task_channel_message_id") or row.get("latest_channel_message_id"),
                "latest_task": latest_task,
            })

        total_pages = max(1, (total + page_size - 1) // page_size) if total else 1
        return {
            "items": items,
            "total": total,
            "page": page,
            "page_size": page_size,
            "total_pages": total_pages,
        }
