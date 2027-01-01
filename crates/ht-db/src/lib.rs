pub mod dispatch;
pub mod library;
pub mod nodes;
pub mod schema;
pub mod shards;
pub mod tasks;
pub mod types;

pub use types::*;

use ht_core::JobError;
use rusqlite::backup::Backup;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone)]
pub struct Db {
    path: PathBuf,
    conn: Arc<Mutex<Connection>>,
}

impl Db {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("无法创建数据库目录 {}: {e}", parent.display()))?;
        }
        let conn = Connection::open(&path).map_err(|e| format!("打开数据库失败: {e}"))?;
        conn.busy_timeout(Duration::from_secs(10))
            .map_err(|e| format!("设置 SQLite busy_timeout 失败: {e}"))?;
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -16384;
             PRAGMA mmap_size = 134217728;
             PRAGMA journal_size_limit = 67108864;",
        )
        .map_err(|e| format!("初始化 SQLite PRAGMA 失败: {e}"))?;
        schema::init_schema(&conn).map_err(|e| format!("初始化数据库表结构失败: {e}"))?;
        Ok(Self {
            path,
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(|e| format!("打开内存数据库失败: {e}"))?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .map_err(|e| format!("初始化内存 SQLite PRAGMA 失败: {e}"))?;
        schema::init_schema(&conn).map_err(|e| format!("初始化内存数据库表结构失败: {e}"))?;
        Ok(Self {
            path: PathBuf::from(":memory:"),
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn with_conn<T, F>(&self, f: F) -> Result<T, JobError>
    where
        F: FnOnce(&Connection) -> Result<T, JobError>,
    {
        let guard = self
            .conn
            .lock()
            .map_err(|_| JobError::job("DB_LOCK", "数据库锁已损坏", false))?;
        f(&guard)
    }

    pub(crate) fn with_tx<T, F>(&self, f: F) -> Result<T, JobError>
    where
        F: FnOnce(&Connection) -> Result<T, JobError>,
    {
        let guard = self
            .conn
            .lock()
            .map_err(|_| JobError::job("DB_LOCK", "数据库锁已损坏", false))?;
        guard
            .execute_batch("BEGIN IMMEDIATE;")
            .map_err(|e| JobError::job("DB_ERROR", format!("开启事务失败: {e}"), true))?;
        let mut tx = schema::RollbackGuard::new(&guard);
        let val = f(&guard)?;
        guard
            .execute_batch("COMMIT;")
            .map_err(|e| JobError::job("DB_ERROR", format!("提交事务失败: {e}"), true))?;
        tx.commit();
        Ok(val)
    }

    pub fn backup_to(&self, destination: impl AsRef<Path>) -> Result<(), String> {
        let dest = destination.as_ref();
        if dest.symlink_metadata().is_ok() {
            return Err("Backup destination must not exist".to_string());
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("无法创建备份目录 {}: {e}", parent.display()))?;
        }
        let src = Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| format!("打开源数据库失败: {e}"))?;
        src.busy_timeout(Duration::from_secs(10))
            .map_err(|e| format!("设置源数据库 busy_timeout 失败: {e}"))?;
        let mut dst = Connection::open(dest).map_err(|e| format!("创建目标备份文件失败: {e}"))?;
        dst.busy_timeout(Duration::from_secs(10))
            .map_err(|e| format!("设置目标备份数据库 busy_timeout 失败: {e}"))?;
        let backup = Backup::new(&src, &mut dst).map_err(|e| format!("初始化在线备份失败: {e}"))?;
        backup
            .run_to_completion(64, Duration::from_millis(5), None)
            .map_err(|e| format!("执行在线备份失败: {e}"))?;
        Ok(())
    }

    pub fn get_setting(&self, key: &str) -> Result<String, JobError> {
        self.with_conn(|db| {
            let mut stmt = db
                .prepare("SELECT value FROM settings WHERE key=?")
                .map_err(db_err)?;
            let val = stmt
                .query_row([key], |r| r.get::<_, String>(0))
                .optional()
                .map_err(db_err)?
                .unwrap_or_default();
            Ok(val)
        })
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<(), JobError> {
        self.with_tx(|db| {
            db.execute(
                "INSERT INTO settings(key, value) VALUES (?, ?) \
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                [key, value],
            )
            .map_err(db_err)?;
            Ok(())
        })
    }

    pub const CHANNEL_DEFAULT_TAGS_DB_KEY: &'static str = "channel_default_tags";

    /// Returns runtime default tags attached when publishing to the Telegram channel.
    /// Falls back to `default` (typically from `CHANNEL_DEFAULT_TAGS` env) when unset.
    /// An explicitly saved empty array (`[]`) clears default tags.
    pub fn get_channel_default_tags(&self, default: &[String]) -> Vec<String> {
        let raw = self
            .get_setting(Self::CHANNEL_DEFAULT_TAGS_DB_KEY)
            .unwrap_or_default();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return ht_core::normalize_tags(default.iter().map(|s| s.trim_start_matches('#')));
        }
        match serde_json::from_str::<Vec<String>>(trimmed) {
            Ok(list) => ht_core::normalize_tags(list.iter().map(|s| s.trim_start_matches('#'))),
            Err(_) => ht_core::parse_default_tags(trimmed),
        }
    }

    pub fn set_channel_default_tags(&self, tags: &[String]) -> Result<Vec<String>, JobError> {
        let clean = ht_core::normalize_tags(tags.iter().map(|s| s.trim_start_matches('#')));
        let json = serde_json::to_string(&clean)
            .map_err(|e| JobError::job("DB_ERROR", format!("序列化默认标签失败: {e}"), false))?;
        self.set_setting(Self::CHANNEL_DEFAULT_TAGS_DB_KEY, &json)?;
        Ok(clean)
    }

    pub fn task_status_counts(&self) -> Result<Vec<(String, i64)>, JobError> {
        self.with_conn(|db| {
            let mut stmt = db
                .prepare("SELECT status, COUNT(*) FROM tasks GROUP BY status")
                .map_err(db_err)?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            Ok(rows)
        })
    }
}

pub(crate) fn db_err(e: rusqlite::Error) -> JobError {
    JobError::job("DB_ERROR", format!("数据库错误: {e}"), true)
}

pub(crate) fn decode_json_value(
    raw: Option<String>,
    default: serde_json::Value,
) -> serde_json::Value {
    match raw {
        Some(s) if !s.trim().is_empty() => serde_json::from_str(&s).unwrap_or(default),
        _ => default,
    }
}

pub fn sha256_hex(input: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(input.as_bytes());
    hex::encode(digest)
}

#[cfg(test)]
mod tests {
    use super::Db;

    #[test]
    fn channel_default_tags_setting_roundtrip() {
        let db = Db::open_in_memory().unwrap();
        let env_default = vec!["原创".to_string(), "#汉化".to_string()];

        // Unset falls back to env default
        assert_eq!(
            db.get_channel_default_tags(&env_default),
            vec!["原创", "汉化"]
        );

        // Save custom tags
        let saved = db
            .set_channel_default_tags(&[
                "#全彩".to_string(),
                "纯爱".to_string(),
                "全彩".to_string(),
            ])
            .unwrap();
        assert_eq!(saved, vec!["全彩", "纯爱"]);
        assert_eq!(
            db.get_channel_default_tags(&env_default),
            vec!["全彩", "纯爱"]
        );

        // Explicitly clearing overrides env default
        assert!(db.set_channel_default_tags(&[]).unwrap().is_empty());
        assert!(db.get_channel_default_tags(&env_default).is_empty());
    }
}
