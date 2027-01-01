use rusqlite::Connection;
use std::collections::HashSet;

pub(crate) struct RollbackGuard<'a> {
    conn: &'a Connection,
    committed: bool,
}

impl<'a> RollbackGuard<'a> {
    pub(crate) fn new(conn: &'a Connection) -> Self {
        Self {
            conn,
            committed: false,
        }
    }

    pub(crate) fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for RollbackGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.conn.execute_batch("ROLLBACK;");
        }
    }
}

fn table_columns(conn: &Connection, table: &str) -> rusqlite::Result<HashSet<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let cols = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    Ok(cols)
}

pub fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version < 20 {
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let mut tx = RollbackGuard::new(conn);
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS manga (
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
             );
             CREATE TABLE IF NOT EXISTS chapters (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 manga_id INTEGER NOT NULL REFERENCES manga(id),
                 source_id TEXT NOT NULL,
                 ordinal INTEGER NOT NULL,
                 title TEXT NOT NULL,
                 pages TEXT,
                 image_urls TEXT,
                 telegraph_url TEXT,
                 telegraph_urls TEXT,
                 status TEXT NOT NULL DEFAULT 'PENDING',
                 UNIQUE(manga_id, source_id)
             );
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
             );
             CREATE TABLE IF NOT EXISTS settings (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );",
        )?;
        let cols_ch = table_columns(conn, "chapters")?;
        if !cols_ch.contains("telegraph_url") {
            conn.execute("ALTER TABLE chapters ADD COLUMN telegraph_url TEXT", [])?;
        }
        let cols_t = table_columns(conn, "tasks")?;
        if !cols_t.contains("channel_message_id") {
            conn.execute(
                "ALTER TABLE tasks ADD COLUMN channel_message_id INTEGER",
                [],
            )?;
        }
        let cols_m = table_columns(conn, "manga")?;
        if !cols_m.contains("index_url") {
            conn.execute("ALTER TABLE manga ADD COLUMN index_url TEXT", [])?;
        }
        conn.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS one_active_manga ON tasks(manga_id)
                 WHERE status NOT IN ('COMPLETED','FAILED','CANCELLED');
             CREATE INDEX IF NOT EXISTS ready_tasks ON tasks(status, next_at);
             PRAGMA user_version = 20;
             COMMIT;",
        )?;
        tx.commit();
    }

    if version < 21 {
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let mut tx = RollbackGuard::new(conn);
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS batches (
                 id TEXT PRIMARY KEY,
                 user_id INTEGER NOT NULL,
                 chat_id INTEGER NOT NULL,
                 message_id INTEGER,
                 items TEXT NOT NULL,
                 completed INTEGER NOT NULL DEFAULT 0,
                 created_at REAL NOT NULL,
                 updated_at REAL NOT NULL
             );
             CREATE INDEX IF NOT EXISTS active_batches_idx ON batches(completed, created_at);
             PRAGMA user_version = 21;
             COMMIT;",
        )?;
        tx.commit();
    }

    if version < 22 {
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let mut tx = RollbackGuard::new(conn);
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS nodes (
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
             );",
        )?;
        let cols_t = table_columns(conn, "tasks")?;
        if !cols_t.contains("assigned_node_id") {
            conn.execute("ALTER TABLE tasks ADD COLUMN assigned_node_id TEXT", [])?;
        }
        if !cols_t.contains("lease_expires_at") {
            conn.execute("ALTER TABLE tasks ADD COLUMN lease_expires_at REAL", [])?;
        }
        let cols_b = table_columns(conn, "batches")?;
        if !cols_b.contains("submit_state") {
            conn.execute(
                "ALTER TABLE batches ADD COLUMN submit_state TEXT NOT NULL DEFAULT 'READY'",
                [],
            )?;
        }
        if !cols_b.contains("submit_progress") {
            conn.execute(
                "ALTER TABLE batches ADD COLUMN submit_progress TEXT NOT NULL DEFAULT ''",
                [],
            )?;
        }
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS tasks_node_lease ON tasks(assigned_node_id, lease_expires_at);
             PRAGMA user_version = 22;
             COMMIT;",
        )?;
        tx.commit();
    }

    if version < 23 {
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let mut tx = RollbackGuard::new(conn);
        let cols_t = table_columns(conn, "tasks")?;
        if !cols_t.contains("lease_token") {
            conn.execute("ALTER TABLE tasks ADD COLUMN lease_token TEXT", [])?;
        }
        if !cols_t.contains("started_at") {
            conn.execute("ALTER TABLE tasks ADD COLUMN started_at REAL", [])?;
        }
        if !cols_t.contains("uploaded_at") {
            conn.execute("ALTER TABLE tasks ADD COLUMN uploaded_at REAL", [])?;
        }
        let cols_ch = table_columns(conn, "chapters")?;
        if !cols_ch.contains("image_urls") {
            conn.execute("ALTER TABLE chapters ADD COLUMN image_urls TEXT", [])?;
        }
        let cols_n = table_columns(conn, "nodes")?;
        if !cols_n.contains("token_prefix") {
            conn.execute("ALTER TABLE nodes ADD COLUMN token_prefix TEXT", [])?;
        }
        if !cols_n.contains("drain_requested") {
            conn.execute(
                "ALTER TABLE nodes ADD COLUMN drain_requested INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        if !cols_n.contains("enabled") {
            conn.execute(
                "ALTER TABLE nodes ADD COLUMN enabled INTEGER NOT NULL DEFAULT 1",
                [],
            )?;
        }
        if !cols_n.contains("last_error") {
            conn.execute("ALTER TABLE nodes ADD COLUMN last_error TEXT", [])?;
        }
        if !cols_n.contains("affinity_mode") {
            conn.execute(
                "ALTER TABLE nodes ADD COLUMN affinity_mode TEXT NOT NULL DEFAULT 'any'",
                [],
            )?;
        }
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS tasks_assigned_status ON tasks(assigned_node_id, status);
             PRAGMA user_version = 23;
             COMMIT;",
        )?;
        tx.commit();
    }

    if version < 24 {
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let mut tx = RollbackGuard::new(conn);
        let cols_n = table_columns(conn, "nodes")?;
        if !cols_n.contains("priority") {
            conn.execute(
                "ALTER TABLE nodes ADD COLUMN priority INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        conn.execute_batch("PRAGMA user_version = 24; COMMIT;")?;
        tx.commit();
    }

    if version < 25 {
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let mut tx = RollbackGuard::new(conn);
        let cols_ch = table_columns(conn, "chapters")?;
        if !cols_ch.contains("telegraph_urls") {
            conn.execute("ALTER TABLE chapters ADD COLUMN telegraph_urls TEXT", [])?;
        }
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS tasks_manga_created ON tasks(manga_id, created_at DESC);
             CREATE INDEX IF NOT EXISTS tasks_manga_channel_msg ON tasks(manga_id, channel_message_id);
             CREATE INDEX IF NOT EXISTS tasks_status_updated ON tasks(status, updated_at);
             PRAGMA user_version = 25;
             COMMIT;",
        )?;
        tx.commit();
    }

    if version < 26 {
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let mut tx = RollbackGuard::new(conn);
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS tasks_created_desc ON tasks(created_at DESC);
             CREATE INDEX IF NOT EXISTS tasks_active_created_desc ON tasks(created_at DESC)
                 WHERE status NOT IN ('COMPLETED','FAILED','CANCELLED');
             CREATE INDEX IF NOT EXISTS batches_created_desc ON batches(created_at DESC);
             CREATE INDEX IF NOT EXISTS nodes_token_hash_idx ON nodes(token_hash)
                 WHERE role='worker' AND token_hash IS NOT NULL;
             PRAGMA user_version = 26;
             COMMIT;",
        )?;
        tx.commit();
    }

    if version < 27 {
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let mut tx = RollbackGuard::new(conn);
        let cols_t = table_columns(conn, "tasks")?;
        if !cols_t.contains("is_sharded") {
            conn.execute(
                "ALTER TABLE tasks ADD COLUMN is_sharded INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS task_shards (
                 id TEXT PRIMARY KEY,
                 task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
                 manga_id INTEGER NOT NULL REFERENCES manga(id) ON DELETE CASCADE,
                 chapter_id INTEGER NOT NULL REFERENCES chapters(id) ON DELETE CASCADE,
                 chapter_ordinal INTEGER NOT NULL,
                 shard_index INTEGER NOT NULL,
                 start_page INTEGER NOT NULL,
                 end_page INTEGER NOT NULL,
                 pages TEXT NOT NULL,
                 result_urls TEXT,
                 status TEXT NOT NULL DEFAULT 'PENDING',
                 assigned_node_id TEXT,
                 lease_token TEXT,
                 lease_expires_at REAL,
                 attempts INTEGER NOT NULL DEFAULT 0,
                 next_at REAL NOT NULL DEFAULT 0,
                 error_code TEXT,
                 error TEXT,
                 created_at REAL NOT NULL,
                 updated_at REAL NOT NULL,
                 UNIQUE(task_id, chapter_id, shard_index)
             );
             CREATE INDEX IF NOT EXISTS task_shards_ready ON task_shards(status, next_at, created_at);
             CREATE INDEX IF NOT EXISTS task_shards_task ON task_shards(task_id, status);
             CREATE INDEX IF NOT EXISTS task_shards_node_lease ON task_shards(assigned_node_id, lease_expires_at);
             PRAGMA user_version = 27;
             COMMIT;",
        )?;
        tx.commit();
    }

    if version < 28 {
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let mut tx = RollbackGuard::new(conn);
        let cols_n = table_columns(conn, "nodes")?;
        if !cols_n.contains("compress_enabled") {
            conn.execute("ALTER TABLE nodes ADD COLUMN compress_enabled INTEGER", [])?;
        }
        if !cols_n.contains("compress_threads") {
            conn.execute("ALTER TABLE nodes ADD COLUMN compress_threads INTEGER", [])?;
        }
        conn.execute_batch(
            "PRAGMA user_version = 28;
             COMMIT;",
        )?;
        tx.commit();
    }

    if version < 29 {
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let mut tx = RollbackGuard::new(conn);
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS task_shards_manga ON task_shards(manga_id);
             CREATE INDEX IF NOT EXISTS task_shards_chapter ON task_shards(chapter_id);
             CREATE INDEX IF NOT EXISTS tasks_lease_reclaim ON tasks(lease_expires_at)
                 WHERE status IN ('DOWNLOADING','UPLOADING','CANCEL_REQUESTED') AND lease_expires_at IS NOT NULL;
             CREATE INDEX IF NOT EXISTS task_shards_running_lease ON task_shards(lease_expires_at)
                 WHERE status='RUNNING' AND lease_expires_at IS NOT NULL;
             CREATE INDEX IF NOT EXISTS tasks_queued_claim ON tasks(created_at)
                 WHERE status='QUEUED' AND assigned_node_id IS NULL AND cancel_requested=0;
             CREATE INDEX IF NOT EXISTS manga_created_desc ON manga(created_at DESC, id DESC);
             PRAGMA user_version = 29;
             COMMIT;",
        )?;
        tx.commit();
    }
    Ok(())
}
