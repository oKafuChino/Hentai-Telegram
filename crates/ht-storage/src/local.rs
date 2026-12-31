use ht_core::JobError;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;
use uuid::Uuid;

const MAX_BACKUP_BYTES: usize = 64 * 1024 * 1024;
const MAX_MEDIA_BYTES: u64 = 64 * 1024 * 1024;
const ALLOWED_MEDIA_EXTS: &[&str] = &["jpg", "jpeg", "png", "webp", "gif"];

fn page_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9]{1,6}(?:_[0-9]{1,4})?$").unwrap())
}

fn version_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_-]{1,32}$").unwrap())
}

pub fn validate_storage_id(source_id: &str) -> Result<String, JobError> {
    let clean_id = source_id.trim();
    if clean_id.is_empty()
        || clean_id == "."
        || clean_id == ".."
        || clean_id.starts_with('.')
        || clean_id.ends_with('.')
        || clean_id.ends_with(' ')
        || clean_id.contains('/')
        || clean_id.contains('\\')
        || clean_id.contains(':')
        || clean_id.contains('*')
        || clean_id.contains('?')
        || clean_id.contains('<')
        || clean_id.contains('>')
        || clean_id.contains('"')
        || clean_id.contains('|')
        || clean_id.contains("..")
        || clean_id.chars().any(char::is_control)
    {
        return Err(JobError::validation("Invalid source_id for storage key"));
    }
    let upper = clean_id.to_ascii_uppercase();
    let stem = upper.split('.').next().unwrap_or("");
    let reserved = matches!(stem, "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        return Err(JobError::validation(
            "Invalid reserved source_id for storage key",
        ));
    }
    Ok(clean_id.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalStorageInfo {
    pub root: String,
    pub library_dir: String,
    pub backup_path: String,
    pub public_url: String,
    pub backup_exists: bool,
    pub backup_size_bytes: Option<u64>,
    pub backup_updated_at: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalObjectEntry {
    pub rel_key: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LocalInventoryStats {
    pub file_count: usize,
    pub total_bytes: u64,
    pub manga_dir_count: usize,
    pub staging_file_count: usize,
    pub staging_bytes: u64,
}

#[derive(Clone)]
pub struct LocalStore {
    root: PathBuf,
    public_url: String,
}

impl LocalStore {
    pub fn new(root: impl Into<PathBuf>, public_url: &str) -> Self {
        let mut pub_url = public_url.trim().trim_end_matches('/').to_string();
        if !pub_url.is_empty() && !pub_url.contains("://") {
            pub_url = format!("https://{pub_url}");
        }
        Self {
            root: root.into(),
            public_url: pub_url,
        }
    }

    pub fn from_settings(s: &ht_core::Settings) -> Self {
        Self::new(&s.storage_root, &s.effective_local_public_url())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn library_dir(&self) -> PathBuf {
        self.root.join("library")
    }

    pub fn backup_dir(&self) -> PathBuf {
        self.root.join("_backup")
    }

    pub fn backup_path(&self) -> PathBuf {
        self.backup_dir().join("library.json")
    }

    pub fn library_backup_key(&self) -> String {
        "_backup/library.json".to_string()
    }

    pub fn public_url(&self) -> &str {
        &self.public_url
    }

    pub fn has_public_url(&self) -> bool {
        !self.public_url.is_empty()
    }

    pub fn public_url_for_key(&self, rel_key: &str) -> Option<String> {
        if self.public_url.is_empty() {
            return None;
        }
        let clean = rel_key.trim_start_matches('/');
        if clean.is_empty() {
            return None;
        }
        let encoded = clean
            .split('/')
            .filter(|seg| !seg.is_empty())
            .map(|seg| {
                let mut out = String::with_capacity(seg.len());
                for b in seg.bytes() {
                    if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                        out.push(b as char);
                    } else {
                        out.push_str(&format!("%{b:02X}"));
                    }
                }
                out
            })
            .collect::<Vec<_>>()
            .join("/");
        Some(format!("{}/{}", self.public_url, encoded))
    }

    pub fn build_key(
        &self,
        source_id: &str,
        chapter_ordinal: i64,
        page_token: &str,
        ext: &str,
        version: &str,
    ) -> Result<String, JobError> {
        let clean_id = validate_storage_id(source_id)?;
        let token = page_token.trim();
        if !page_token_re().is_match(token) {
            return Err(JobError::validation("Invalid page_number for local key"));
        }
        let ver = version.trim();
        let object_name = if !ver.is_empty() {
            if !version_re().is_match(ver) {
                return Err(JobError::validation("Invalid version for local key"));
            }
            format!("{ver}_{token}")
        } else {
            token.to_string()
        };
        if chapter_ordinal < 0 {
            return Err(JobError::validation(
                "Invalid chapter_ordinal for local key",
            ));
        }
        let normalized_ext = if ext.starts_with('.') {
            ext.to_ascii_lowercase()
        } else {
            format!(".{}", ext.to_ascii_lowercase())
        };
        if !ALLOWED_MEDIA_EXTS.contains(&normalized_ext.trim_start_matches('.')) {
            return Err(JobError::validation("Invalid extension for local key"));
        }
        Ok(format!(
            "{clean_id}/{chapter_ordinal:04}/{object_name}{normalized_ext}"
        ))
    }

    fn normalize_rel_key(rel_key: &str) -> Result<PathBuf, JobError> {
        let trimmed = rel_key.trim().trim_start_matches('/');
        if trimmed.is_empty() || trimmed.contains('\\') || trimmed.contains('\0') {
            return Err(JobError::validation("无效的本地存储键"));
        }
        let mut out = PathBuf::new();
        for comp in Path::new(trimmed).components() {
            match comp {
                Component::Normal(seg) => {
                    let s = seg.to_string_lossy();
                    let upper = s.to_ascii_uppercase();
                    let stem = upper.split('.').next().unwrap_or("");
                    let reserved = matches!(stem, "CON" | "PRN" | "AUX" | "NUL")
                        || (stem.len() == 4
                            && (stem.starts_with("COM") || stem.starts_with("LPT"))
                            && stem.as_bytes()[3].is_ascii_digit());
                    if s.is_empty()
                        || s.starts_with('.')
                        || s.ends_with('.')
                        || s.ends_with(' ')
                        || s.contains(':')
                        || reserved
                    {
                        return Err(JobError::validation("本地存储键包含非法路径片段"));
                    }
                    out.push(seg);
                }
                _ => return Err(JobError::validation("本地存储键禁止包含相对或绝对路径")),
            }
        }
        if out.as_os_str().is_empty() {
            return Err(JobError::validation("本地存储键为空"));
        }
        Ok(out)
    }

    fn ensure_no_symlinks_under(base: &Path, rel: &Path) -> Result<(), JobError> {
        let mut cur = base.to_path_buf();
        for comp in rel.components() {
            cur.push(comp);
            if let Ok(meta) = fs::symlink_metadata(&cur) {
                if meta.file_type().is_symlink() {
                    return Err(JobError::job(
                        "LOCAL_STORAGE",
                        format!("拒绝访问符号链接路径: {}", cur.display()),
                        false,
                    ));
                }
            }
        }
        Ok(())
    }

    async fn ensure_no_symlinks_under_async(base: &Path, rel: &Path) -> Result<(), JobError> {
        let mut cur = base.to_path_buf();
        for comp in rel.components() {
            cur.push(comp);
            if let Ok(meta) = tokio::fs::symlink_metadata(&cur).await {
                if meta.file_type().is_symlink() {
                    return Err(JobError::job(
                        "LOCAL_STORAGE",
                        format!("拒绝访问符号链接路径: {}", cur.display()),
                        false,
                    ));
                }
            }
        }
        Ok(())
    }

    async fn ensure_dir_not_symlink(path: &Path, label: &str) -> Result<(), JobError> {
        if let Ok(meta) = tokio::fs::symlink_metadata(path).await {
            if meta.file_type().is_symlink() {
                return Err(JobError::job(
                    "LOCAL_STORAGE",
                    format!("{label}不能是符号链接"),
                    false,
                ));
            }
        }
        Ok(())
    }

    pub async fn save_file(
        &self,
        local_path: &Path,
        rel_key: &str,
    ) -> Result<(PathBuf, Option<String>), JobError> {
        let src_meta = tokio::fs::symlink_metadata(local_path).await.map_err(|_| {
            JobError::job(
                "LOCAL_STORAGE",
                format!("待保存文件不存在: {}", local_path.display()),
                false,
            )
        })?;
        if src_meta.file_type().is_symlink() || !src_meta.is_file() {
            return Err(JobError::job(
                "LOCAL_STORAGE",
                format!("拒绝保存非法文件: {}", local_path.display()),
                false,
            ));
        }
        if src_meta.len() > MAX_MEDIA_BYTES {
            return Err(JobError::job(
                "SIZE_LIMIT",
                "待保存图片体积超出上限 (64 MiB)",
                false,
            ));
        }

        let clean_rel = Self::normalize_rel_key(rel_key)?;
        Self::ensure_dir_not_symlink(&self.root, "本地存储根目录").await?;
        let lib_dir = self.library_dir();
        tokio::fs::create_dir_all(&lib_dir).await.map_err(|e| {
            JobError::job(
                "LOCAL_STORAGE",
                format!("创建本地漫画库目录失败: {e}"),
                true,
            )
        })?;
        Self::ensure_dir_not_symlink(&lib_dir, "本地漫画库目录").await?;
        Self::ensure_no_symlinks_under_async(&lib_dir, &clean_rel).await?;
        let dest = lib_dir.join(&clean_rel);
        let parent = dest
            .parent()
            .ok_or_else(|| JobError::job("LOCAL_STORAGE", "无法解析目标文件父目录", false))?;
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| JobError::job("LOCAL_STORAGE", format!("创建目标目录失败: {e}"), true))?;
        Self::ensure_no_symlinks_under_async(&lib_dir, &clean_rel).await?;

        let tmp = parent.join(format!(".tmp-{}", Uuid::new_v4().simple()));
        if tokio::fs::hard_link(local_path, &tmp).await.is_err() {
            if let Err(e) = tokio::fs::copy(local_path, &tmp).await {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(JobError::job(
                    "LOCAL_STORAGE",
                    format!("写入本地存储临时文件失败: {e}"),
                    true,
                ));
            }
        }
        if let Err(e) = tokio::fs::rename(&tmp, &dest).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(JobError::job(
                "LOCAL_STORAGE",
                format!("提交本地存储文件失败: {e}"),
                true,
            ));
        }

        let normalized_str = clean_rel
            .iter()
            .map(|c| c.to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let pub_url = self.public_url_for_key(&normalized_str);
        Ok((dest, pub_url))
    }

    pub async fn save_bytes(
        &self,
        rel_key: &str,
        bytes: &[u8],
    ) -> Result<(PathBuf, Option<String>), JobError> {
        if bytes.len() as u64 > MAX_MEDIA_BYTES {
            return Err(JobError::job(
                "SIZE_LIMIT",
                "待保存图片体积超出上限 (64 MiB)",
                false,
            ));
        }
        let clean_rel = Self::normalize_rel_key(rel_key)?;
        Self::ensure_dir_not_symlink(&self.root, "本地存储根目录").await?;
        let lib_dir = self.library_dir();
        tokio::fs::create_dir_all(&lib_dir).await.map_err(|e| {
            JobError::job(
                "LOCAL_STORAGE",
                format!("创建本地漫画库目录失败: {e}"),
                true,
            )
        })?;
        Self::ensure_dir_not_symlink(&lib_dir, "本地漫画库目录").await?;
        Self::ensure_no_symlinks_under_async(&lib_dir, &clean_rel).await?;
        let dest = lib_dir.join(&clean_rel);
        let parent = dest
            .parent()
            .ok_or_else(|| JobError::job("LOCAL_STORAGE", "无法解析目标文件父目录", false))?;
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| JobError::job("LOCAL_STORAGE", format!("创建目标目录失败: {e}"), true))?;
        Self::ensure_no_symlinks_under_async(&lib_dir, &clean_rel).await?;

        let tmp = parent.join(format!(".tmp-{}", Uuid::new_v4().simple()));
        if let Err(e) = tokio::fs::write(&tmp, bytes).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(JobError::job(
                "LOCAL_STORAGE",
                format!("写入本地存储临时文件失败: {e}"),
                true,
            ));
        }
        if let Err(e) = tokio::fs::rename(&tmp, &dest).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(JobError::job(
                "LOCAL_STORAGE",
                format!("提交本地存储文件失败: {e}"),
                true,
            ));
        }

        let normalized_str = clean_rel
            .iter()
            .map(|c| c.to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let pub_url = self.public_url_for_key(&normalized_str);
        Ok((dest, pub_url))
    }

    pub fn list_library_objects(&self, max_objects: usize) -> Vec<LocalObjectEntry> {
        let lib_dir = self.library_dir();
        if !lib_dir.is_dir() {
            return vec![];
        }
        let mut out = Vec::new();
        collect_library_objects(&lib_dir, &lib_dir, max_objects, &mut out);
        out
    }

    pub fn inventory_stats(&self) -> LocalInventoryStats {
        let mut stats = LocalInventoryStats::default();
        let lib_dir = self.library_dir();
        if lib_dir.is_dir() {
            if let Ok(entries) = fs::read_dir(&lib_dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if let Ok(m) = fs::symlink_metadata(&p) {
                        if m.file_type().is_symlink() {
                            continue;
                        }
                        if m.is_dir() {
                            stats.manga_dir_count += 1;
                            let (c, b) = walk_file_count_and_bytes(&p);
                            stats.file_count += c;
                            stats.total_bytes += b;
                        } else if m.is_file() {
                            let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                            if !name.starts_with(".tmp-") {
                                stats.file_count += 1;
                                stats.total_bytes += m.len();
                            }
                        }
                    }
                }
            }
        }
        let staging_dir = self.root.join("staging");
        if staging_dir.is_dir() {
            let (cnt, bytes) = walk_file_count_and_bytes(&staging_dir);
            stats.staging_file_count = cnt;
            stats.staging_bytes = bytes;
        }
        stats
    }

    pub fn cleanup_staging_except(&self, active_task_ids: &[String]) -> (usize, u64) {
        let staging_dir = self.root.join("staging");
        if !staging_dir.is_dir() {
            return (0, 0);
        }
        let Ok(entries) = fs::read_dir(&staging_dir) else {
            return (0, 0);
        };
        let mut removed_entries = 0usize;
        let mut freed_bytes = 0u64;
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if matches!(name, "worker_raw" | "worker_compressed") {
                if meta.is_dir() {
                    if let Ok(raw_entries) = fs::read_dir(&p) {
                        let now = std::time::SystemTime::now();
                        for sub in raw_entries.flatten() {
                            let sp = sub.path();
                            let Ok(sm) = fs::symlink_metadata(&sp) else {
                                continue;
                            };
                            if sm.file_type().is_symlink() {
                                continue;
                            }
                            let stale = sm
                                .modified()
                                .ok()
                                .and_then(|m| now.duration_since(m).ok())
                                .is_some_and(|age| age.as_secs() > 3600);
                            if !stale {
                                continue;
                            }
                            let bytes = if sm.is_dir() {
                                walk_file_count_and_bytes(&sp).1
                            } else {
                                sm.len()
                            };
                            let ok = if sm.is_dir() {
                                fs::remove_dir_all(&sp).is_ok()
                            } else if sm.is_file() {
                                fs::remove_file(&sp).is_ok()
                            } else {
                                false
                            };
                            if ok {
                                removed_entries += 1;
                                freed_bytes += bytes;
                            }
                        }
                    }
                }
                continue;
            }
            if active_task_ids.iter().any(|id| id == name) {
                continue;
            }
            let bytes = if meta.is_dir() {
                walk_file_count_and_bytes(&p).1
            } else {
                meta.len()
            };
            let ok = if meta.is_dir() {
                fs::remove_dir_all(&p).is_ok()
            } else if meta.is_file() {
                fs::remove_file(&p).is_ok()
            } else {
                false
            };
            if ok {
                removed_entries += 1;
                freed_bytes += bytes;
            }
        }
        (removed_entries, freed_bytes)
    }

    pub fn resolve_safe_media_path(&self, rel_key: &str) -> Option<PathBuf> {
        let clean_rel = Self::normalize_rel_key(rel_key).ok()?;
        let ext = clean_rel
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())?;
        if !ALLOWED_MEDIA_EXTS.contains(&ext.as_str()) {
            return None;
        }
        let root_meta = fs::symlink_metadata(&self.root).ok()?;
        if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
            return None;
        }
        let lib_raw = self.library_dir();
        let lib_meta = fs::symlink_metadata(&lib_raw).ok()?;
        if lib_meta.file_type().is_symlink() || !lib_meta.is_dir() {
            return None;
        }
        let lib_dir = fs::canonicalize(&lib_raw).ok()?;
        let candidate = lib_dir.join(&clean_rel);
        Self::ensure_no_symlinks_under(&lib_dir, &clean_rel).ok()?;
        let meta = fs::symlink_metadata(&candidate).ok()?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return None;
        }
        let canon = fs::canonicalize(&candidate).ok()?;
        if !canon.starts_with(&lib_dir) {
            return None;
        }
        Some(canon)
    }

    pub async fn upload_json(&self, data: &Value) -> Result<String, JobError> {
        let payload = serde_json::to_vec(data).map_err(|e| {
            JobError::job(
                "LOCAL_STORAGE",
                format!("序列化本地备份 JSON 失败: {e}"),
                false,
            )
        })?;
        self.upload_json_bytes(&payload).await
    }

    pub async fn upload_json_bytes(&self, payload: &[u8]) -> Result<String, JobError> {
        if payload.len() > MAX_BACKUP_BYTES {
            return Err(JobError::job(
                "SIZE_LIMIT",
                "本地备份文件体积超出上限 (64 MiB)",
                false,
            ));
        }
        Self::ensure_dir_not_symlink(&self.root, "本地存储根目录").await?;
        let dir = self.backup_dir();
        Self::ensure_dir_not_symlink(&dir, "本地备份目录").await?;
        tokio::fs::create_dir_all(&dir).await.map_err(|e| {
            JobError::job("LOCAL_STORAGE", format!("创建本地备份目录失败: {e}"), true)
        })?;
        Self::ensure_dir_not_symlink(&dir, "本地备份目录").await?;
        let dest = self.backup_path();
        if let Ok(meta) = tokio::fs::symlink_metadata(&dest).await {
            if meta.file_type().is_symlink() {
                return Err(JobError::job(
                    "LOCAL_STORAGE",
                    "本地备份文件不能是符号链接",
                    false,
                ));
            }
        }
        let tmp = dir.join(format!(".library-backup-{}.tmp", Uuid::new_v4().simple()));
        if let Err(e) = tokio::fs::write(&tmp, payload).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(JobError::job(
                "LOCAL_STORAGE",
                format!("写入本地备份临时文件失败: {e}"),
                true,
            ));
        }
        if let Err(e) = tokio::fs::rename(&tmp, &dest).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(JobError::job(
                "LOCAL_STORAGE",
                format!("提交本地备份文件失败: {e}"),
                true,
            ));
        }
        Ok(dest.display().to_string())
    }

    pub async fn download_json(&self) -> Result<Option<Value>, JobError> {
        Self::ensure_dir_not_symlink(&self.root, "本地存储根目录").await?;
        Self::ensure_dir_not_symlink(&self.backup_dir(), "本地备份目录").await?;
        let dest = self.backup_path();
        let meta = match tokio::fs::symlink_metadata(&dest).await {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(JobError::job(
                    "LOCAL_STORAGE",
                    format!("读取本地备份元数据失败: {e}"),
                    true,
                ))
            }
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(JobError::job(
                "LOCAL_STORAGE",
                "本地备份文件非法（符号链接或非普通文件）",
                false,
            ));
        }
        if meta.len() > MAX_BACKUP_BYTES as u64 {
            return Err(JobError::job(
                "LOCAL_STORAGE",
                "本地备份文件体积超出上限 (64 MiB)",
                false,
            ));
        }
        let bytes = tokio::fs::read(&dest).await.map_err(|e| {
            JobError::job("LOCAL_STORAGE", format!("读取本地备份文件失败: {e}"), true)
        })?;
        let parsed: Value = serde_json::from_slice(&bytes).map_err(|e| {
            JobError::job(
                "LOCAL_STORAGE",
                format!("本地备份文件 JSON 格式无效: {e}"),
                false,
            )
        })?;
        if !parsed.is_object() {
            return Err(JobError::job(
                "LOCAL_STORAGE",
                "本地备份文件根节点必须是 JSON 对象",
                false,
            ));
        }
        Ok(Some(parsed))
    }

    pub async fn delete_manga_objects(&self, source_id: &str) -> Result<usize, JobError> {
        let Ok(clean_id) = validate_storage_id(source_id) else {
            return Ok(0);
        };
        let Ok(clean_rel) = Self::normalize_rel_key(&clean_id) else {
            return Ok(0);
        };
        if clean_rel.components().count() != 1 {
            return Ok(0);
        }
        let lib_dir = self.library_dir();
        tokio::task::spawn_blocking(move || {
            let Ok(lib_meta) = fs::symlink_metadata(&lib_dir) else {
                return Ok(0);
            };
            if lib_meta.file_type().is_symlink() || !lib_meta.is_dir() {
                return Ok(0);
            }
            let Ok(lib_canon) = fs::canonicalize(&lib_dir) else {
                return Ok(0);
            };
            let target = lib_canon.join(&clean_rel);
            let Ok(meta) = fs::symlink_metadata(&target) else {
                return Ok(0);
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Ok(0);
            }
            let Ok(target_canon) = fs::canonicalize(&target) else {
                return Ok(0);
            };
            if !target_canon.starts_with(&lib_canon) || target_canon == lib_canon {
                return Err(JobError::job(
                    "LOCAL_STORAGE",
                    "拒绝删除漫画库目录之外的路径",
                    false,
                ));
            }
            let count = count_files_recursive(&target_canon);
            fs::remove_dir_all(&target_canon).map_err(|e| {
                JobError::job("LOCAL_STORAGE", format!("清理本地漫画文件失败: {e}"), true)
            })?;
            Ok(count)
        })
        .await
        .map_err(|e| JobError::job("LOCAL_STORAGE", format!("清理本地漫画任务异常: {e}"), true))?
    }

    pub fn info(&self) -> LocalStorageInfo {
        let backup = self.backup_path();
        let (exists, size, updated) = match fs::symlink_metadata(&backup) {
            Ok(m) if m.is_file() && !m.file_type().is_symlink() => {
                let mtime = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs_f64());
                (true, Some(m.len()), mtime)
            }
            _ => (false, None, None),
        };
        LocalStorageInfo {
            root: self.root.display().to_string(),
            library_dir: self.library_dir().display().to_string(),
            backup_path: backup.display().to_string(),
            public_url: self.public_url.clone(),
            backup_exists: exists,
            backup_size_bytes: size,
            backup_updated_at: updated,
        }
    }

    pub async fn verify(&self) -> Result<LocalStorageInfo, JobError> {
        Self::ensure_dir_not_symlink(&self.root, "本地存储根目录").await?;
        let lib_dir = self.library_dir();
        let bak_dir = self.backup_dir();
        Self::ensure_dir_not_symlink(&lib_dir, "本地漫画库目录").await?;
        Self::ensure_dir_not_symlink(&bak_dir, "本地备份目录").await?;
        tokio::fs::create_dir_all(&lib_dir).await.map_err(|e| {
            JobError::job("LOCAL_STORAGE", format!("创建本地库目录失败: {e}"), true)
        })?;
        tokio::fs::create_dir_all(&bak_dir).await.map_err(|e| {
            JobError::job("LOCAL_STORAGE", format!("创建本地备份目录失败: {e}"), true)
        })?;
        Self::ensure_dir_not_symlink(&lib_dir, "本地漫画库目录").await?;
        Self::ensure_dir_not_symlink(&bak_dir, "本地备份目录").await?;
        let probe = bak_dir.join(format!(".probe-{}", Uuid::new_v4().simple()));
        tokio::fs::write(&probe, b"ok")
            .await
            .map_err(|e| JobError::job("LOCAL_STORAGE", format!("本地存储不可写: {e}"), true))?;
        let _ = tokio::fs::remove_file(&probe).await;
        Ok(self.info())
    }
}

fn count_files_recursive(dir: &Path) -> usize {
    walk_file_count_and_bytes(dir).0
}

const MAX_WALK_DEPTH: usize = 32;

fn walk_file_count_and_bytes(dir: &Path) -> (usize, u64) {
    walk_file_count_and_bytes_depth(dir, 0)
}

fn walk_file_count_and_bytes_depth(dir: &Path, depth: usize) -> (usize, u64) {
    if depth >= MAX_WALK_DEPTH {
        return (0, 0);
    }
    let mut count = 0usize;
    let mut bytes = 0u64;
    let Ok(entries) = fs::read_dir(dir) else {
        return (0, 0);
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(m) = fs::symlink_metadata(&p) {
            if m.file_type().is_symlink() {
                continue;
            }
            if m.is_dir() {
                let (c, b) = walk_file_count_and_bytes_depth(&p, depth + 1);
                count += c;
                bytes += b;
            } else if m.is_file() {
                let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if name.starts_with(".tmp-") {
                    continue;
                }
                count += 1;
                bytes += m.len();
            }
        }
    }
    (count, bytes)
}

fn collect_library_objects(
    root: &Path,
    dir: &Path,
    max_objects: usize,
    out: &mut Vec<LocalObjectEntry>,
) {
    if out.len() >= max_objects {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<(std::ffi::OsString, PathBuf)> = entries
        .flatten()
        .map(|e| (e.file_name(), e.path()))
        .collect();
    paths.sort_by(|a, b| a.0.cmp(&b.0));
    for (_, p) in paths {
        if out.len() >= max_objects {
            return;
        }
        let Ok(m) = fs::symlink_metadata(&p) else {
            continue;
        };
        if m.file_type().is_symlink() {
            continue;
        }
        let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if name.starts_with('.') {
            continue;
        }
        if m.is_dir() {
            collect_library_objects(root, &p, max_objects, out);
        } else if m.is_file() {
            let Ok(rel) = p.strip_prefix(root) else {
                continue;
            };
            let rel_key = rel
                .iter()
                .map(|c| c.to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if ALLOWED_MEDIA_EXTS.contains(&ext.as_str()) {
                out.push(LocalObjectEntry {
                    rel_key,
                    size: m.len(),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn local_backup_json_roundtrip() {
        let dir = std::env::temp_dir().join(format!("ht-local-test-{}", Uuid::new_v4().simple()));
        let store = LocalStore::new(&dir, "https://example.com/media");
        let payload = json!({ "version": 1, "manga_count": 1, "mangas": [{ "source": "jmcomic", "source_id": "123", "title": "Test" }] });
        store.upload_json(&payload).await.unwrap();
        let loaded = store.download_json().await.unwrap().unwrap();
        assert_eq!(loaded["manga_count"], 1);
        assert_eq!(loaded["mangas"][0]["source_id"], "123");
        let info = store.info();
        assert!(info.backup_exists);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn local_media_path_blocks_traversal() {
        let dir = std::env::temp_dir().join(format!("ht-local-sec-{}", Uuid::new_v4().simple()));
        let store = LocalStore::new(&dir, "https://example.com/media");
        let key = store.build_key("jm_123", 1, "0001", ".jpg", "v1").unwrap();
        assert_eq!(key, "jm_123/0001/v1_0001.jpg");
        assert!(store.build_key("../evil", 1, "0001", ".jpg", "v1").is_err());
        for bad in ["C:", "foo:bar", "CON", "COM1", "foo."] {
            assert!(validate_storage_id(bad).is_err(), "expected err for {bad}");
        }

        let tmp = dir.join("sample.jpg");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&tmp, b"fakeimg").unwrap();
        let (saved, pub_url) = store.save_file(&tmp, &key).await.unwrap();
        assert!(saved.is_file());
        assert_eq!(
            pub_url.as_deref(),
            Some("https://example.com/media/jm_123/0001/v1_0001.jpg")
        );
        assert!(store.resolve_safe_media_path(&key).is_some());
        assert!(store
            .resolve_safe_media_path("../_backup/library.json")
            .is_none());
        assert!(store
            .resolve_safe_media_path("jm_123/0001/shell.sh")
            .is_none());
        assert_eq!(store.delete_manga_objects("jm_123").await.unwrap(), 1);
        assert!(store.resolve_safe_media_path(&key).is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
