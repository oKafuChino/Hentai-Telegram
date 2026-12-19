import json
import re
import sqlite3
import time
import uuid
from contextlib import contextmanager
from dataclasses import asdict
from pathlib import Path

from hentai_telegram.domain.errors import SubmissionSkippedError
from hentai_telegram.domain.models import GALLERY_SOURCES, Chapter, Manga, Page, normalize_tags

TERMINAL = ("COMPLETED", "FAILED", "CANCELLED")
_TASK_COLUMNS = frozenset({
    "status", "phase", "attempts", "next_at", "cancel_requested",
    "error_code", "error", "progress", "channel_message_id", "message_id", "updated_at",
})
_CHAPTER_COLUMNS = frozenset({"ordinal", "title", "pages", "telegraph_url", "telegraph_urls", "status"})
_MANGA_COLUMNS = frozenset({"title", "authors", "tags", "cover_url", "index_url"})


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
                        "UPDATE chapters SET telegraph_url=NULL, telegraph_urls=NULL, pages=NULL, status='PENDING' "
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
        self.update(task_id, status=status, error_code=error_code, error=error)

    def request_cancel(self, task_id: str, user_id: int):
        task = self.resolve_task(task_id)
        if not task:
            raise ValueError("任务不存在")
        if task["status"] in TERMINAL:
            raise ValueError("任务已经结束，无法取消")
        if task["status"] in ("QUEUED", "RETRY_WAIT", "PAUSED_DISK"):
            self.update(task["id"], cancel_requested=1, status="CANCELLED", error_code="CANCELLED", error="任务已取消")
        else:
            self.update(task["id"], cancel_requested=1, status="CANCEL_REQUESTED")

    def cancel_tasks(self, task_ids: list[str] | tuple[str, ...]) -> int:
        clean_ids = [tid for tid in dict.fromkeys(task_ids) if tid]
        if not clean_ids:
            return 0
        now = time.time()
        placeholders = ",".join("?" for _ in clean_ids)
        with self.transaction() as db:
            cur1 = db.execute(
                f"UPDATE tasks SET cancel_requested=1, status='CANCELLED', error_code='CANCELLED', "
                f"error='任务已取消', updated_at=? "
                f"WHERE id IN ({placeholders}) AND status IN ('QUEUED', 'RETRY_WAIT', 'PAUSED_DISK')",
                [now, *clean_ids],
            )
            cur2 = db.execute(
                f"UPDATE tasks SET cancel_requested=1, status='CANCEL_REQUESTED', updated_at=? "
                f"WHERE id IN ({placeholders}) AND status NOT IN ('COMPLETED', 'FAILED', 'CANCELLED', 'CANCEL_REQUESTED')",
                [now, *clean_ids],
            )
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

    def recover(self):
        """Finalize cancelled tasks and reset in-flight tasks back to QUEUED on worker restart."""
        now = time.time()
        with self.transaction() as db:
            db.execute(
                "UPDATE tasks SET status='CANCELLED', error_code='CANCELLED', "
                "error='任务已取消；已发布的文件保留', updated_at=? "
                "WHERE cancel_requested=1 AND status NOT IN ('COMPLETED', 'FAILED', 'CANCELLED')",
                (now,),
            )
            db.execute(
                "UPDATE tasks SET status='QUEUED', progress='正在准备重新处理', updated_at=? "
                "WHERE status IN ('DOWNLOADING', 'UPLOADING', 'PUBLISHING', 'CANCEL_REQUESTED')",
                (now,),
            )

    def tasks(self, limit: int = 20, active_only: bool = False) -> list[dict]:
        where = "WHERE status NOT IN ('COMPLETED', 'FAILED', 'CANCELLED')" if active_only else ""
        rows = self.connection.execute(
            f"""SELECT t.*, m.title, m.source, m.source_id as jm_id FROM tasks t
                JOIN manga m ON m.id = t.manga_id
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

        tasks_rows = self.connection.execute("SELECT * FROM tasks WHERE manga_id=?", (manga_id,)).fetchall()
        manga_data["tasks"] = [dict(r) for r in tasks_rows]

        chapters_rows = self.connection.execute("SELECT * FROM chapters WHERE manga_id=?", (manga_id,)).fetchall()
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
                    tg_urls_val = ch.get("telegraph_urls")
                    tg_urls_str = (
                        json.dumps(tg_urls_val, ensure_ascii=False)
                        if isinstance(tg_urls_val, list)
                        else tg_urls_val
                    )
                    db.execute(
                        "INSERT INTO chapters(manga_id, source_id, ordinal, title, pages, telegraph_url, telegraph_urls, status) "
                        "VALUES (?, ?, ?, ?, ?, ?, ?, ?) "
                        "ON CONFLICT(manga_id, source_id) DO UPDATE SET "
                        "ordinal=excluded.ordinal, title=excluded.title, pages=excluded.pages, "
                        "telegraph_url=excluded.telegraph_url, telegraph_urls=excluded.telegraph_urls, status=excluded.status",
                        (
                            manga_id,
                            str(ch["source_id"]),
                            int(ch.get("ordinal") or 1),
                            str(ch.get("title") or ""),
                            pages_str,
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
    ) -> dict:
        batch_id = uuid.uuid4().hex
        now = time.time()
        payload = json.dumps(items, ensure_ascii=False)
        with self.transaction() as db:
            db.execute(
                "INSERT INTO batches(id, user_id, chat_id, message_id, items, completed, created_at, updated_at) "
                "VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                (batch_id, user_id, chat_id, message_id, payload, int(completed), now, now),
            )
            return dict(db.execute("SELECT * FROM batches WHERE id=?", (batch_id,)).fetchone())

    def get_batch(self, batch_id: str) -> dict | None:
        row = self.connection.execute("SELECT * FROM batches WHERE id=?", (batch_id,)).fetchone()
        return dict(row) if row else None

    def active_batches(self, limit: int = 20) -> list[dict]:
        rows = self.connection.execute(
            "SELECT * FROM batches WHERE completed=0 ORDER BY created_at ASC, rowid ASC LIMIT ?",
            (limit,),
        ).fetchall()
        return [dict(r) for r in rows]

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
            f"""SELECT t.*, m.title, m.source, m.source_id as jm_id FROM tasks t
                LEFT JOIN manga m ON m.id = t.manga_id
                WHERE t.id IN ({placeholders})""",
            clean_ids,
        ).fetchall()
        return {row["id"]: dict(row) for row in rows}
