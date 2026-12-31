use crate::errors::JobError;
use fs2::FileExt;
use regex::Regex;
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::path::{Component, Path, PathBuf};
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
    if raw.trim().is_empty() || raw.contains('?') || raw.contains('#') || raw.contains('\0') {
        return Err("Invalid SQLite database path".to_string());
    }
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
    let rel = Path::new(relative);
    if rel.is_absolute() || rel.as_os_str().is_empty() {
        return Err(JobError::job("INVALID_PATH", "文件路径超出漫画库", false));
    }
    let mut clean_rel = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(c) => clean_rel.push(c),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(JobError::job("INVALID_PATH", "文件路径超出漫画库", false));
            }
        }
    }
    if clean_rel.as_os_str().is_empty() {
        return Err(JobError::job("INVALID_PATH", "文件路径超出漫画库", false));
    }

    let root_canon = fs::canonicalize(root)
        .map_err(|_| JobError::job("INVALID_PATH", "无法解析漫画库根目录", false))?;
    let mut cur = root_canon.clone();
    let mut existing_prefix = root_canon.clone();
    let mut saw_missing = false;
    for comp in clean_rel.components() {
        cur.push(comp);
        if !saw_missing {
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(JobError::job("INVALID_PATH", "拒绝访问符号链接", false));
                    }
                    existing_prefix = fs::canonicalize(&cur)
                        .map_err(|_| JobError::job("INVALID_PATH", "无法解析文件路径", false))?;
                    if !existing_prefix.starts_with(&root_canon) {
                        return Err(JobError::job("INVALID_PATH", "文件路径超出漫画库", false));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    saw_missing = true;
                }
                Err(_) => {
                    return Err(JobError::job("INVALID_PATH", "无法检查文件路径", false));
                }
            }
        }
    }

    let candidate = root_canon.join(&clean_rel);
    if !existing_prefix.starts_with(&root_canon)
        || !candidate.starts_with(&root_canon)
        || candidate == root_canon
    {
        return Err(JobError::job("INVALID_PATH", "文件路径超出漫画库", false));
    }
    Ok(candidate)
}

pub fn staged_pages(staging: &Path, number: u32) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for ext in [".jpg", ".jpeg", ".png", ".webp", ".gif"] {
        let p = staging.join(format!("{number:06}{ext}"));
        if p.symlink_metadata()
            .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
        {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contained_blocks_parent_dir_and_absolute_paths() {
        let root = std::env::temp_dir().join(format!("ht-fs-safe-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        assert!(contained(&root, "a/b.jpg").is_ok());
        assert!(contained(&root, "sub/../../outside").is_err());
        assert!(contained(&root, "../outside").is_err());
        assert!(contained(&root, "").is_err());
        let _ = fs::remove_dir_all(&root);
    }
}
