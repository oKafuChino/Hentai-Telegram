//! Optional subprocess bridge for external providers (e.g. JMComic) using docs/PROVIDER_PROTOCOL.md.

use crate::error::AgentError;
use crate::models::Page;
use serde::Deserialize;
use serde_json::json;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

#[derive(Debug, Deserialize)]
struct ProtocolPage {
    number: u32,
    url: String,
    #[serde(default)]
    expected_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ProtocolError {
    code: String,
    message: String,
    #[serde(default)]
    retryable: bool,
    #[serde(default)]
    delay: f64,
}

#[derive(Debug, Deserialize)]
struct ProtocolResponse {
    #[serde(default)]
    pages: Vec<ProtocolPage>,
    #[serde(default)]
    error: Option<ProtocolError>,
}

pub struct CommandProvider {
    argv: Vec<String>,
    timeout: Duration,
}

impl CommandProvider {
    pub fn from_command_str(raw: &str, timeout_secs: u64) -> Result<Self, String> {
        let argv: Vec<String> = if raw.trim_start().starts_with('[') {
            serde_json::from_str(raw).map_err(|e| format!("PROVIDER_COMMAND JSON 无效: {e}"))?
        } else {
            raw.split_whitespace().map(|s| s.to_string()).collect()
        };
        if argv.is_empty() {
            return Err("PROVIDER_COMMAND 不能为空".to_string());
        }
        Ok(Self {
            argv,
            timeout: Duration::from_secs(timeout_secs),
        })
    }

    async fn invoke(&self, payload: serde_json::Value) -> Result<ProtocolResponse, AgentError> {
        let mut cmd = Command::new(&self.argv[0]);
        cmd.args(&self.argv[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| {
            AgentError::job("PROVIDER_SPAWN", format!("启动外部图源命令失败: {e}"), false)
        })?;

        if let Some(mut stdin) = child.stdin.take() {
            let line = format!("{}\n", serde_json::to_string(&payload).unwrap_or_default());
            let _ = stdin.write_all(line.as_bytes()).await;
            drop(stdin);
        }

        let output = tokio::time::timeout(self.timeout, child.wait_with_output())
            .await
            .map_err(|_| AgentError::job("TIMEOUT", "外部图源命令执行超时", true))?
            .map_err(|e| AgentError::job("PROVIDER_EXIT", format!("等待外部图源失败: {e}"), true))?;

        let parsed: ProtocolResponse = serde_json::from_slice(&output.stdout).map_err(|_| {
            AgentError::job(
                "PROVIDER_PROTOCOL",
                format!("外部图源返回了无效响应 (exit={})", output.status.code().unwrap_or(-1)),
                false,
            )
        })?;
        if let Some(err) = parsed.error {
            return Err(AgentError::job_delay(err.code, err.message, err.retryable, err.delay));
        }
        if !output.status.success() {
            return Err(AgentError::job(
                "PROVIDER_EXIT",
                format!("外部图源异常退出 (code={})", output.status.code().unwrap_or(-1)),
                true,
            ));
        }
        Ok(parsed)
    }

    pub async fn get_pages(&self, chapter_id: &str) -> Result<Vec<Page>, AgentError> {
        let resp = self
            .invoke(json!({
                "action": "get_pages",
                "chapter_id": chapter_id,
            }))
            .await?;
        Ok(resp
            .pages
            .into_iter()
            .map(|p| Page {
                number: p.number,
                url: p.url,
                expected_name: p.expected_name,
            })
            .collect())
    }

    pub async fn download(&self, page: &Page, destination: &Path, max_bytes: u64) -> Result<(), AgentError> {
        let _ = self
            .invoke(json!({
                "action": "download",
                "page": {
                    "number": page.number,
                    "url": page.url,
                    "expected_name": page.expected_name,
                },
                "destination": destination.to_string_lossy(),
                "max_bytes": max_bytes,
            }))
            .await?;
        Ok(())
    }
}
