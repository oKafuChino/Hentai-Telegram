use crate::errors::JobError;
use fs2::FileExt;
use regex::Regex;
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

fn invalid_path_chars_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"[<>:"/\\|?*\x00-\x1f]"#).unwrap())
}

pub fn database_path(url: &str) -> Result<PathBuf, String> {
    let raw = if let Some(rest) = url.strip_prefix("sqlite+aiosqlite:///") {
        rest
    } else if let Some(rest) = url.strip_prefix("sqlite:///") {
        rest
    } else {
        return Err("Only SQLite file databases are supported".to_string());
    };
    let path = PathBuf::from(raw);
    Ok(std::env::current_dir()
        .map(|cwd| cwd.join(&path))
        .unwrap_or(path))
}

pub fn safe_component(value: &str, fallback: &str, limit_bytes: usize) -> String {
    let replaced = invalid_path_chars_re().replace_all(value, "_");
    let collapsed = replaced
        .trim()
        .trim_end_matches('.')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut end = collapsed.len().min(limit_bytes);
    while end > 0 && !collapsed.is_char_boundary(end) {
        end -= 1;
    }
    let mut cleaned = collapsed[..end].trim().trim_end_matches('.').to_string();
    let stem = cleaned.split('.').next().unwrap_or("").to_ascii_uppercase();
    let is_reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit());
    if is_reserved {
        cleaned = format!("_{cleaned}");
    }
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        fallback.to_string()
    } else {
        cleaned
    }
}

pub fn id_component(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    let hex_prefix: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
    format!("{}-{hex_prefix}", safe_component(value, "untitled", 24))
}

pub fn contained(root: &Path, relative: &str) -> Result<PathBuf, JobError> {
    let root_canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let candidate = root_canon.join(relative);
    if candidate == root_canon {
        return Err(JobError::job("INVALID_PATH", "文件路径超出漫画库", false));
    }
    let resolved = if candidate.exists() {
        fs::canonicalize(&candidate).unwrap_or(candidate)
    } else {
        candidate
    };
    if !resolved.starts_with(&root_canon) || resolved == root_canon {
        return Err(JobError::job("INVALID_PATH", "文件路径超出漫画库", false));
    }
    Ok(resolved)
}

pub fn staged_pages(staging: &Path, number: u32) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for ext in [".jpg", ".jpeg", ".png", ".webp", ".gif"] {
        let p = staging.join(format!("{number:06}{ext}"));
        if p.exists() || p.symlink_metadata().is_ok() {
            out.push(p);
        }
    }
    out
}

pub struct InstanceLock {
    file: File,
}

impl InstanceLock {
    pub fn acquire(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("无法创建运行目录 {}: {e}", parent.display()))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| format!("无法访问锁文件 {}（权限不足？）: {e}", path.display()))?;
        file.try_lock_exclusive()
            .map_err(|_| "Another Hentai-Telegram instance is running".to_string())?;
        Ok(Self { file })
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}
