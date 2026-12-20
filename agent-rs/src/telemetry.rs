use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::time::Instant;

pub fn collect_telemetry(
    started: Instant,
    storage_root: &Path,
    download_concurrency: usize,
) -> Value {
    let disk = read_disk_metrics(storage_root);
    let memory = read_process_memory_mb();
    json!({
        "uptime_seconds": started.elapsed().as_secs(),
        "disk": disk,
        "memory": memory,
        "python_version": "rust-agent",
        "platform": std::env::consts::OS,
        "git_revision": env!("CARGO_PKG_VERSION"),
        "download_concurrency": download_concurrency,
        "pid": std::process::id(),
        "runtime": "rust",
    })
}

pub fn disk_free_bytes(path: &Path) -> Option<u64> {
    read_disk_raw(path).map(|(free, _)| free)
}

fn read_disk_metrics(path: &Path) -> Value {
    match read_disk_raw(path) {
        Some((free, total)) if total > 0 => {
            let used = total.saturating_sub(free);
            let used_pct = ((used as f64 / total as f64) * 1000.0).round() / 10.0;
            json!({
                "free_bytes": free,
                "total_bytes": total,
                "used_bytes": used,
                "free_gb": ((free as f64 / 1073741824.0) * 100.0).round() / 100.0,
                "total_gb": ((total as f64 / 1073741824.0) * 100.0).round() / 100.0,
                "used_percent": used_pct,
            })
        }
        _ => json!({
            "free_bytes": Value::Null,
            "total_bytes": Value::Null,
            "used_bytes": Value::Null,
            "free_gb": Value::Null,
            "total_gb": Value::Null,
            "used_percent": Value::Null,
        }),
    }
}

#[cfg(unix)]
fn read_disk_raw(path: &Path) -> Option<(u64, u64)> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return None;
    }
    let frsize = stat.f_frsize as u64;
    let free = (stat.f_bavail as u64).saturating_mul(frsize);
    let total = (stat.f_blocks as u64).saturating_mul(frsize);
    Some((free, total))
}

#[cfg(not(unix))]
fn read_disk_raw(_path: &Path) -> Option<(u64, u64)> {
    None
}

fn read_process_memory_mb() -> Value {
    let mut rss_mb: Option<f64> = None;
    let mut limit_mb: Option<f64> = None;

    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                if let Some(kb) = rest
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    rss_mb = Some(((kb as f64 / 1024.0) * 10.0).round() / 10.0);
                    break;
                }
            }
        }
    }

    for cgroup_path in [
        "/sys/fs/cgroup/memory.max",
        "/sys/fs/cgroup/memory/memory.limit_in_bytes",
    ] {
        if let Ok(raw) = fs::read_to_string(cgroup_path) {
            if let Ok(val) = raw.trim().parse::<u64>() {
                if val > 0 && val < (1u64 << 50) {
                    limit_mb = Some(((val as f64 / (1024.0 * 1024.0)) * 10.0).round() / 10.0);
                    break;
                }
            }
        }
    }

    json!({
        "rss_mb": rss_mb,
        "limit_mb": limit_mb,
    })
}
