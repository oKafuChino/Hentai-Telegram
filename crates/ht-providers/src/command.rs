//! Subprocess bridge aligned strictly with docs/PROVIDER_PROTOCOL.md and command.py.

use ht_core::{normalize_tags, Chapter, JobError, Manga, Page};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

const MAX_STDOUT_BYTES: usize = 8 * 1024 * 1024;
const ALLOWED_ENV_EXACT: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "TMP",
    "TEMP",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "PYTHONUTF8",
    "PYTHONIOENCODING",
    "PYTHONPATH",
    "VIRTUAL_ENV",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
];
const PRIVATE_ENV_PREFIXES: &[&str] = &[
    "TELEGRAM_",
    "TG_",
    "TELEGRAPH_",
    "CATBOX_",
    "S3_",
    "R2_",
    "B2_",
    "AWS_",
    "KOMGA_",
    "AGENT_",
    "DOWNLOAD_AGENT_",
    "DISTRIBUTED_",
    "EXHENTAI_",
    "NHENTAI_",
    "DATABASE_",
    "WORKER_",
    "MASTER_",
    "REDIS_",
    "SESSION_",
    "JWT_",
    "MINIAPP_",
    "LOCAL_STORAGE_",
    "UPDATE_",
];
const SECRET_ENV_SUBSTRINGS: &[&str] = &[
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "API_KEY",
    "ACCESS_KEY",
    "KEY_ID",
    "APPLICATION_KEY",
    "PRIVATE_KEY",
    "COOKIE",
    "USERHASH",
    "WEBHOOK",
    "CREDENTIAL",
    "AUTH",
    "SESSION",
];

fn env_allowed(key: &str) -> bool {
    let up = key.to_ascii_uppercase();
    if PRIVATE_ENV_PREFIXES.iter().any(|p| up.starts_with(p))
        || SECRET_ENV_SUBSTRINGS.iter().any(|s| up.contains(s))
    {
        return false;
    }
    ALLOWED_ENV_EXACT.contains(&up.as_str())
        || up.starts_with("JM_")
        || (cfg!(windows)
            && matches!(
                up.as_str(),
                "SYSTEMROOT"
                    | "WINDIR"
                    | "COMSPEC"
                    | "PATHEXT"
                    | "USERPROFILE"
                    | "APPDATA"
                    | "LOCALAPPDATA"
            ))
}

struct ProcessGroupGuard {
    pid: Option<u32>,
}

impl ProcessGroupGuard {
    fn new(pid: Option<u32>) -> Self {
        Self { pid }
    }

    fn disarm(&mut self) {
        self.pid = None;
    }

    fn kill_now(&mut self) {
        #[cfg(unix)]
        if let Some(p) = self.pid.take() {
            if let Ok(pgid) = i32::try_from(p) {
                if pgid > 0 {
                    unsafe {
                        libc::kill(-pgid, libc::SIGKILL);
                    }
                }
            }
        }
        #[cfg(windows)]
        if let Some(p) = self.pid.take() {
            let _ = std::process::Command::new("taskkill")
                .args(["/T", "/F", "/PID", &p.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        #[cfg(not(any(unix, windows)))]
        {
            self.pid = None;
        }
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill_now();
    }
}

fn code_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Z_]{1,64}$").unwrap())
}

fn error_message(code: &str) -> &'static str {
    match code {
        "MEMORY_LIMIT" => "下载进程内存不足，请降低节点并发或增加可用内存。",
        "IMAGE_LIMIT" => "图片尺寸超过节点允许的解码上限，请使用内存更充足的节点。",
        "PROVIDER_KILLED" => "下载子进程被系统强制结束，请检查节点内存限制和系统 OOM 日志。",
        "TIMEOUT" => "禁漫请求超时，请检查 VPS 到数据源的连接。",
        "DISK_FULL" => "磁盘已满，释放空间后可手动重试。",
        "SIZE_LIMIT" => "下载内容超出大小限制。",
        "NETWORK" => "禁漫网络连接失败，请检查 DNS、代理及 TLS 连接。",
        "RATE_LIMIT" => "禁漫请求被限流，请稍后重试。",
        "SERVER_ERROR" => "禁漫服务暂时不可用，请稍后重试。",
        "JM_ACCESS_DENIED" => "禁漫拒绝访问（401/403），请检查数据源访问限制。",
        "JM_NOT_FOUND" => "数据源未找到内容或接口，请核对漫画 ID 和 API 域名。",
        "JM_SDK_INCOMPATIBLE" => "JMComic SDK 接口不兼容或依赖缺失，请查看 provider_error 日志。",
        "JM_CONFIG_ERROR" => "JMComic 客户端初始化失败，请查看 provider_error 日志。",
        "JM_RESPONSE_UNEXPECTED" => "禁漫返回了 SDK 不接受的响应，请稍后重试。",
        "JM_CLIENT_ERROR" => "JMComic 请求失败，请查看 provider_error 日志。",
        _ => "数据源请求失败，请查看 provider_error 日志。",
    }
}

pub struct CommandProvider {
    argv: Vec<String>,
    timeout: Duration,
}

impl CommandProvider {
    pub fn from_command_str(raw: &str, timeout_secs: u64) -> Result<Self, String> {
        let argv: Vec<String> = serde_json::from_str(raw)
            .map_err(|e| format!("PROVIDER_COMMAND must be a nonempty JSON argv list: {e}"))?;
        if argv.is_empty() || argv.iter().any(|s| s.is_empty()) {
            return Err("PROVIDER_COMMAND must be a nonempty JSON argv list".to_string());
        }
        if timeout_secs == 0 {
            return Err("PROVIDER_TIMEOUT must be greater than 0".to_string());
        }
        Ok(Self {
            argv,
            timeout: Duration::from_secs(timeout_secs),
        })
    }

    async fn request(&self, payload: Value) -> Result<Value, JobError> {
        let mut cmd = Command::new(&self.argv[0]);
        cmd.args(&self.argv[1..])
            .env_clear()
            .envs(std::env::vars().filter(|(k, _)| env_allowed(k)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        #[cfg(unix)]
        unsafe {
            cmd.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }

        let mut child = cmd.spawn().map_err(|e| {
            JobError::job(
                "PROVIDER_FAILED",
                format!("启动外部图源命令失败: {e}"),
                false,
            )
        })?;

        let mut pg_guard = ProcessGroupGuard::new(child.id());
        let line = format!("{}\n", serde_json::to_string(&payload).unwrap_or_default());
        let mut stdin = child.stdin.take();
        let mut stdout = child.stdout.take();

        let run_future = async {
            let write_fut = async {
                if let Some(mut s) = stdin.take() {
                    let _ = s.write_all(line.as_bytes()).await;
                    let _ = s.shutdown().await;
                }
            };
            let read_fut = async {
                let mut out = Vec::new();
                if let Some(mut r) = stdout.take() {
                    let mut chunk = [0u8; 65536];
                    loop {
                        let n = r.read(&mut chunk).await.map_err(|_| {
                            JobError::job("PROVIDER_FAILED", "读取数据源输出失败", true)
                        })?;
                        if n == 0 {
                            break;
                        }
                        if out.len() + n > MAX_STDOUT_BYTES {
                            return Err(JobError::job(
                                "PROVIDER_PROTOCOL",
                                "数据源输出超出限制",
                                false,
                            ));
                        }
                        out.extend_from_slice(&chunk[..n]);
                    }
                }
                Ok::<Vec<u8>, JobError>(out)
            };
            let (_, read_res) = tokio::join!(write_fut, read_fut);
            let out = read_res?;
            let status = child
                .wait()
                .await
                .map_err(|_| JobError::job("PROVIDER_FAILED", "等待数据源进程失败", true))?;
            Ok((status, out))
        };

        let result = tokio::time::timeout(self.timeout, run_future).await;
        let (status, out) = match result {
            Ok(Ok(pair)) => {
                pg_guard.disarm();
                pair
            }
            Ok(Err(e)) => {
                pg_guard.kill_now();
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(e);
            }
            Err(_) => {
                pg_guard.kill_now();
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(JobError::job("TIMEOUT", "数据源请求超时", true));
            }
        };

        if !status.success() {
            let code = status.code().unwrap_or(-1);
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                if status.signal() == Some(libc::SIGKILL) || code == 137 {
                    return Err(JobError::job(
                        "PROVIDER_KILLED",
                        error_message("PROVIDER_KILLED"),
                        true,
                    ));
                }
            }
            return Err(JobError::job("PROVIDER_FAILED", "数据源进程执行失败", true));
        }

        let parsed: Value = serde_json::from_slice(&out)
            .map_err(|_| JobError::job("PROVIDER_PROTOCOL", "数据源返回格式不正确", false))?;
        let obj = parsed
            .as_object()
            .ok_or_else(|| JobError::job("PROVIDER_PROTOCOL", "数据源返回格式不正确", false))?;

        if let Some(err_val) = obj.get("error").filter(|v| !v.is_null()) {
            let err_obj = err_val
                .as_object()
                .ok_or_else(|| JobError::job("PROVIDER_PROTOCOL", "数据源返回格式不正确", false))?;
            let raw_code = err_obj
                .get("code")
                .and_then(|v| v.as_str())
                .unwrap_or("PROVIDER_FAILED");
            let code = if code_re().is_match(raw_code) {
                raw_code
            } else {
                "PROVIDER_FAILED"
            };
            let retryable = matches!(
                code,
                "TIMEOUT"
                    | "RATE_LIMIT"
                    | "NETWORK"
                    | "SERVER_ERROR"
                    | "JM_RESPONSE_UNEXPECTED"
                    | "PROVIDER_KILLED"
            );
            let raw_delay = err_obj
                .get("retry_after")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let delay = if raw_delay.is_finite() {
                raw_delay.clamp(0.0, 86400.0)
            } else {
                0.0
            };
            return Err(JobError::job_delay(
                code,
                format!("[{code}] {}", error_message(code)),
                retryable,
                delay,
            ));
        }

        Ok(parsed)
    }

    pub async fn get_manga(&self, source_id: &str) -> Result<Manga, JobError> {
        let res = self
            .request(json!({ "operation": "metadata", "id": source_id }))
            .await?;
        let title = res
            .get("title")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| JobError::job("PROVIDER_PROTOCOL", "数据源章节信息不完整", false))?
            .to_string();
        let ch_arr = res
            .get("chapters")
            .and_then(|v| v.as_array())
            .ok_or_else(|| JobError::job("PROVIDER_PROTOCOL", "数据源章节信息不完整", false))?;

        let mut chapters = Vec::with_capacity(ch_arr.len());
        let mut seen = HashSet::new();
        for (idx, item) in ch_arr.iter().enumerate() {
            let cid = item
                .get("id")
                .and_then(|v| {
                    v.as_str()
                        .map(str::trim)
                        .map(String::from)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                })
                .filter(|s| !s.is_empty())
                .ok_or_else(|| JobError::job("PROVIDER_PROTOCOL", "数据源章节信息不完整", false))?;
            let ctitle = item
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if !seen.insert(cid.clone()) {
                return Err(JobError::job(
                    "PROVIDER_PROTOCOL",
                    "数据源章节信息不完整",
                    false,
                ));
            }
            chapters.push(Chapter {
                source_id: cid,
                ordinal: (idx + 1) as i64,
                title: ctitle,
                pages: vec![],
                telegraph_url: None,
            });
        }
        if chapters.is_empty() {
            return Err(JobError::job(
                "PROVIDER_PROTOCOL",
                "数据源章节信息不完整",
                false,
            ));
        }

        let authors = res
            .get("authors")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let tags = res
            .get("tags")
            .and_then(|v| v.as_array())
            .map(|a| normalize_tags(a.iter().filter_map(|v| v.as_str())))
            .unwrap_or_default();

        Ok(Manga {
            source: "jmcomic".to_string(),
            source_id: source_id.to_string(),
            title,
            authors,
            chapters,
            cover_url: None,
            tags,
            index_url: None,
        })
    }

    pub async fn get_pages(&self, chapter_id: &str) -> Result<Vec<Page>, JobError> {
        let res = self
            .request(json!({ "operation": "pages", "chapter_id": chapter_id }))
            .await?;
        let arr = res
            .get("pages")
            .and_then(|v| v.as_array())
            .ok_or_else(|| JobError::job("PROVIDER_PROTOCOL", "数据源页清单不正确", false))?;
        let mut pages = Vec::with_capacity(arr.len());
        for (idx, item) in arr.iter().enumerate() {
            let url = item
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| JobError::job("PROVIDER_PROTOCOL", "数据源页清单不正确", false))?;
            pages.push(Page {
                number: (idx + 1) as u32,
                url: url.to_string(),
                expected_name: None,
            });
        }
        Ok(pages)
    }

    pub async fn download(
        &self,
        page: &Page,
        destination: &Path,
        max_bytes: u64,
    ) -> Result<(), JobError> {
        let abs = if destination.is_absolute() {
            destination.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(destination))
                .unwrap_or_else(|_| destination.to_path_buf())
        };
        let _ = self
            .request(json!({
                "operation": "download",
                "url": page.url,
                "destination": abs.to_string_lossy(),
                "max_bytes": max_bytes,
            }))
            .await?;
        Ok(())
    }
}
