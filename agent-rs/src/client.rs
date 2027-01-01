use crate::error::AgentError;
use crate::models::{
    ApiEnvelope, ClaimResponse, CompleteChapterPayload, HeartbeatRequest, HeartbeatResponse, Page,
    PresignResponse, ProgressResponse, RawUploadResponse,
};
use futures_util::StreamExt;
use reqwest::Client;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const MAX_API_RESP_BYTES: usize = 2 * 1024 * 1024;

async fn read_text_bounded(resp: reqwest::Response, max_bytes: usize) -> Result<String, AgentError> {
    let mut buf = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk
            .map_err(|e| AgentError::job("NETWORK", format!("读取 Master 响应失败: {e}"), true))?;
        if buf.len().saturating_add(bytes.len()) > max_bytes {
            return Err(AgentError::job(
                "MASTER_API_ERROR",
                "Master 响应体积超出限制",
                true,
            ));
        }
        buf.extend_from_slice(&bytes);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[derive(Clone)]
pub struct MasterClient {
    base_url: String,
    token: String,
    http: Client,
}

impl MasterClient {
    pub fn new(base_url: impl Into<String>, token: impl Into<String>, http: Client) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            token: token.into(),
            http,
        }
    }

    async fn post_json<T: DeserializeOwned, B: Serialize>(
        &self,
        path: &str,
        body: &B,
        allow_no_content: bool,
    ) -> Result<Option<T>, AgentError> {
        let url = format!("{}{}", self.base_url, path);
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.token)
            .json(body)
            .send()
            .await
            .map_err(|e| AgentError::job("NETWORK", format!("连接 Master 失败: {e}"), true))?;

        let status = resp.status();
        if allow_no_content && status.as_u16() == 204 {
            return Ok(None);
        }

        let text = read_text_bounded(resp, MAX_API_RESP_BYTES).await?;

        let envelope: Option<ApiEnvelope<T>> = serde_json::from_str(&text).ok();
        if status.as_u16() == 409 {
            let msg = envelope
                .and_then(|e| e.error)
                .unwrap_or_else(|| "任务租约冲突或已过期".to_string());
            return Err(AgentError::LeaseLost(msg));
        }

        if !status.is_success() {
            let msg = envelope
                .and_then(|e| e.error)
                .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
            let retryable = status.is_server_error() || status.as_u16() == 429;
            return Err(AgentError::job(
                "MASTER_API_ERROR",
                format!("Master 接口请求失败 ({}): {}", status.as_u16(), msg),
                retryable,
            ));
        }

        let env = envelope.ok_or_else(|| {
            AgentError::job("MASTER_API_ERROR", "Master 响应 JSON 格式无效", true)
        })?;
        if !env.ok {
            return Err(AgentError::job(
                "MASTER_API_ERROR",
                env.error.unwrap_or_else(|| "Master 返回错误".to_string()),
                false,
            ));
        }
        Ok(env.data)
    }

    pub async fn heartbeat(&self, req: &HeartbeatRequest) -> Result<HeartbeatResponse, AgentError> {
        let data = self
            .post_json("/api/worker/v1/heartbeat", req, false)
            .await?;
        data.ok_or_else(|| AgentError::job("MASTER_API_ERROR", "心跳响应缺少 data", true))
    }

    pub async fn claim_task(
        &self,
        capabilities: &[String],
        meta: &Value,
    ) -> Result<Option<ClaimResponse>, AgentError> {
        let payload = json!({
            "capabilities": capabilities,
            "meta": meta,
            "supports_sharding": true,
        });
        self.post_json("/api/worker/v1/tasks/claim", &payload, true)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn report_progress(
        &self,
        task_id: &str,
        lease_token: &str,
        shard_id: Option<&str>,
        status: Option<&str>,
        phase: Option<&str>,
        progress: Option<&str>,
    ) -> Result<ProgressResponse, AgentError> {
        let mut payload = serde_json::Map::new();
        payload.insert("lease_token".to_string(), json!(lease_token));
        if let Some(sid) = shard_id {
            payload.insert("shard_id".to_string(), json!(sid));
        }
        if let Some(s) = status {
            payload.insert("status".to_string(), json!(s));
        }
        if let Some(p) = phase {
            payload.insert("phase".to_string(), json!(p));
        }
        if let Some(msg) = progress {
            payload.insert("progress".to_string(), json!(msg));
        }
        Self::validate_task_id(task_id)?;
        let path = format!("/api/worker/v1/tasks/{task_id}/progress");
        let data = self.post_json(&path, &payload, false).await?;
        data.ok_or_else(|| AgentError::job("MASTER_API_ERROR", "进度响应缺少 data", true))
    }

    pub async fn checkpoint_chapter(
        &self,
        task_id: &str,
        chapter_id: i64,
        lease_token: &str,
        pages: Option<&[Page]>,
        image_urls: Option<&[String]>,
    ) -> Result<ProgressResponse, AgentError> {
        let mut payload = serde_json::Map::new();
        payload.insert("lease_token".to_string(), json!(lease_token));
        if let Some(p) = pages {
            payload.insert("pages".to_string(), json!(p));
        }
        if let Some(u) = image_urls {
            payload.insert("image_urls".to_string(), json!(u));
        }
        Self::validate_task_id(task_id)?;
        let path = format!("/api/worker/v1/tasks/{task_id}/chapters/{chapter_id}/checkpoint");
        let data = self.post_json(&path, &payload, false).await?;
        data.ok_or_else(|| AgentError::job("MASTER_API_ERROR", "章节检查点响应缺少 data", true))
    }

    pub async fn complete_task(
        &self,
        task_id: &str,
        lease_token: &str,
        chapters: &[CompleteChapterPayload],
    ) -> Result<(), AgentError> {
        let payload = json!({
            "lease_token": lease_token,
            "chapters": chapters,
        });
        Self::validate_task_id(task_id)?;
        let path = format!("/api/worker/v1/tasks/{task_id}/complete");
        let _: Option<Value> = self.post_json(&path, &payload, false).await?;
        Ok(())
    }

    pub async fn complete_shard(
        &self,
        task_id: &str,
        shard_id: &str,
        lease_token: &str,
        page_urls: &BTreeMap<u32, Vec<String>>,
    ) -> Result<(), AgentError> {
        let payload = json!({
            "lease_token": lease_token,
            "shard_id": shard_id,
            "page_urls": page_urls,
        });
        Self::validate_task_id(task_id)?;
        Self::validate_task_id(shard_id)?;
        let path = format!("/api/worker/v1/tasks/{task_id}/complete");
        let _: Option<Value> = self.post_json(&path, &payload, false).await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn fail_task(
        &self,
        task_id: &str,
        lease_token: &str,
        shard_id: Option<&str>,
        error_code: &str,
        error: &str,
        retryable: bool,
        delay: f64,
        cancelled: bool,
    ) -> Result<(), AgentError> {
        let mut payload = serde_json::Map::new();
        payload.insert("lease_token".to_string(), json!(lease_token));
        if let Some(sid) = shard_id {
            payload.insert("shard_id".to_string(), json!(sid));
        }
        payload.insert("error_code".to_string(), json!(error_code));
        payload.insert("error".to_string(), json!(error));
        payload.insert("retryable".to_string(), json!(retryable));
        payload.insert("delay".to_string(), json!(delay));
        payload.insert("cancelled".to_string(), json!(cancelled));
        Self::validate_task_id(task_id)?;
        let path = format!("/api/worker/v1/tasks/{task_id}/fail");
        let _: Option<Value> = self.post_json(&path, &payload, false).await?;
        Ok(())
    }

    fn validate_task_id(task_id: &str) -> Result<(), AgentError> {
        if task_id.is_empty()
            || task_id.len() > 128
            || !task_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(AgentError::job("INVALID_TASK_ID", "无效的任务 ID 格式", false));
        }
        Ok(())
    }

    pub async fn presign_upload(
        &self,
        task_id: &str,
        lease_token: &str,
        shard_id: Option<&str>,
        chapter_ordinal: i64,
        page_token: &str,
        ext: &str,
    ) -> Result<PresignResponse, AgentError> {
        let mut payload = serde_json::Map::new();
        payload.insert("task_id".to_string(), json!(task_id));
        payload.insert("lease_token".to_string(), json!(lease_token));
        if let Some(sid) = shard_id {
            payload.insert("shard_id".to_string(), json!(sid));
        }
        payload.insert("chapter_ordinal".to_string(), json!(chapter_ordinal));
        payload.insert("page_token".to_string(), json!(page_token));
        payload.insert("ext".to_string(), json!(ext));
        let data = self
            .post_json("/api/worker/v1/storage/presign", &payload, false)
            .await?;
        data.ok_or_else(|| AgentError::job("MASTER_API_ERROR", "预签名响应缺少 data", true))
    }

    /// Stream an already-compressed page (or slice) back to Master so Master handles
    /// storage (local disk, R2/S3, or dual-storage backup) with zero worker credentials.
    #[allow(clippy::too_many_arguments)]
    pub async fn upload_compressed_page(
        &self,
        upload_http: &Client,
        task_id: &str,
        chapter_id: i64,
        page_number: u32,
        lease_token: &str,
        shard_id: Option<&str>,
        slice_index: u32,
        slice_total: u32,
        file_path: &Path,
        cancel: &AtomicBool,
        lost: &AtomicBool,
    ) -> Result<Vec<String>, AgentError> {
        let extra = vec![
            ("X-Slice-Index", slice_index.to_string()),
            ("X-Slice-Total", slice_total.to_string()),
        ];
        self.upload_page_stream(
            upload_http,
            task_id,
            chapter_id,
            page_number,
            "upload",
            lease_token,
            shard_id,
            &extra,
            file_path,
            cancel,
            lost,
        )
        .await
    }

    /// Stream a raw downloaded image file directly from disk to Master so Master
    /// handles descrambling, resizing, compression (libwebp), and storage upload.
    #[allow(clippy::too_many_arguments)]
    pub async fn upload_raw_page(
        &self,
        upload_http: &Client,
        task_id: &str,
        chapter_id: i64,
        page_number: u32,
        lease_token: &str,
        shard_id: Option<&str>,
        chapter_ordinal: i64,
        is_first_image: bool,
        descramble_segments: usize,
        file_path: &Path,
        cancel: &AtomicBool,
        lost: &AtomicBool,
    ) -> Result<Vec<String>, AgentError> {
        let extra = vec![
            ("X-Chapter-Ordinal", chapter_ordinal.to_string()),
            (
                "X-Is-First-Image",
                if is_first_image {
                    "true".to_string()
                } else {
                    "false".to_string()
                },
            ),
            ("X-Descramble-Segments", descramble_segments.to_string()),
        ];
        self.upload_page_stream(
            upload_http,
            task_id,
            chapter_id,
            page_number,
            "raw",
            lease_token,
            shard_id,
            &extra,
            file_path,
            cancel,
            lost,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn upload_page_stream(
        &self,
        upload_http: &Client,
        task_id: &str,
        chapter_id: i64,
        page_number: u32,
        endpoint_suffix: &str,
        lease_token: &str,
        shard_id: Option<&str>,
        extra_headers: &[(&'static str, String)],
        file_path: &Path,
        cancel: &AtomicBool,
        lost: &AtomicBool,
    ) -> Result<Vec<String>, AgentError> {
        Self::validate_task_id(task_id)?;
        let meta = tokio::fs::metadata(file_path)
            .await
            .map_err(|e| AgentError::job("FILESYSTEM", format!("读取图片失败: {e}"), false))?;
        let file_len = meta.len();
        if file_len == 0 {
            return Err(AgentError::job("BAD_IMAGE", "图片为空", false));
        }

        let url = format!(
            "{}/api/worker/v1/tasks/{task_id}/chapters/{chapter_id}/pages/{page_number}/{endpoint_suffix}",
            self.base_url
        );

        let mut attempt: u32 = 0;
        let mut busy_retries: u32 = 0;
        loop {
            if cancel.load(Ordering::SeqCst) {
                return Err(AgentError::Cancelled);
            }
            if lost.load(Ordering::SeqCst) {
                return Err(AgentError::LeaseLost("任务租约已失效".to_string()));
            }
            let file = tokio::fs::File::open(file_path).await.map_err(|e| {
                AgentError::job("FILESYSTEM", format!("打开图片失败: {e}"), false)
            })?;
            let mut req = upload_http
                .post(&url)
                .timeout(Duration::from_secs(90))
                .bearer_auth(&self.token)
                .header("X-Lease-Token", lease_token)
                .header("Content-Type", "application/octet-stream")
                .header("Content-Length", file_len.to_string());
            for (k, v) in extra_headers {
                req = req.header(*k, v.as_str());
            }
            if let Some(sid) = shard_id {
                req = req.header("X-Shard-Id", sid);
            }
            let resp = req.body(reqwest::Body::from(file)).send().await;

            match resp {
                Ok(r) => {
                    let status = r.status();
                    let retry_after_secs = r
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok());
                    let text = match read_text_bounded(r, MAX_API_RESP_BYTES).await {
                        Ok(t) => t,
                        Err(e) => {
                            if attempt < 4 {
                                attempt += 1;
                                tokio::time::sleep(Duration::from_secs(1 + attempt as u64)).await;
                                continue;
                            }
                            return Err(e);
                        }
                    };
                    let envelope: Option<ApiEnvelope<RawUploadResponse>> =
                        serde_json::from_str(&text).ok();

                    if status.as_u16() == 409 {
                        let msg = envelope
                            .and_then(|e| e.error)
                            .unwrap_or_else(|| "任务租约冲突或已过期".to_string());
                        return Err(AgentError::LeaseLost(msg));
                    }

                    if status.is_success() {
                        if let Some(env) = envelope {
                            if env.ok {
                                if let Some(data) = env.data {
                                    if !data.image_urls.is_empty() {
                                        return Ok(data.image_urls);
                                    }
                                }
                            } else {
                                return Err(AgentError::job(
                                    "MASTER_API_ERROR",
                                    env.error.unwrap_or_else(|| "宿主机处理图片失败".to_string()),
                                    false,
                                ));
                            }
                        }
                        return Err(AgentError::job(
                            "MASTER_API_ERROR",
                            "宿主机图片上传响应无效",
                            true,
                        ));
                    }

                    let msg = envelope
                        .as_ref()
                        .and_then(|e| e.error.clone())
                        .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
                    let err_code = envelope
                        .as_ref()
                        .and_then(|e| e.code.as_deref())
                        .unwrap_or("");
                    let is_busy = status.as_u16() == 429;
                    let is_offload_toggle = err_code == "OFFLOAD_DISABLED";
                    let retryable = status.is_server_error() || is_busy || is_offload_toggle;
                    if is_busy && busy_retries < 12 {
                        busy_retries += 1;
                        let base_ms = retry_after_secs
                            .unwrap_or((1 + busy_retries.min(6)) as u64)
                            .clamp(1, 30)
                            * 1000;
                        let jitter_seed = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.subsec_millis() as u64)
                            .unwrap_or(0)
                            .wrapping_add(page_number as u64 * 137);
                        let jitter_ms = jitter_seed % 1000;
                        tokio::time::sleep(Duration::from_millis(base_ms + jitter_ms)).await;
                        continue;
                    }
                    if is_offload_toggle {
                        return Err(AgentError::job(
                            "OFFLOAD_DISABLED",
                            format!("主控已关闭远程压缩/直传策略 ({}): {msg}", status.as_u16()),
                            true,
                        ));
                    }
                    if retryable && !is_busy && attempt < 4 {
                        attempt += 1;
                        let wait = retry_after_secs
                            .unwrap_or(1 + attempt as u64)
                            .clamp(1, 30);
                        tokio::time::sleep(Duration::from_secs(wait)).await;
                        continue;
                    }
                    let action = if endpoint_suffix == "upload" {
                        "上传压缩图片至主控失败"
                    } else {
                        "传回宿主机压缩失败"
                    };
                    return Err(AgentError::job(
                        "UPLOAD_ERROR",
                        format!("{action} ({}): {msg}", status.as_u16()),
                        retryable,
                    ));
                }
                Err(e) => {
                    if attempt < 4 {
                        attempt += 1;
                        tokio::time::sleep(Duration::from_secs(1 + attempt as u64)).await;
                        continue;
                    }
                    return Err(AgentError::job(
                        "NETWORK",
                        format!("传回宿主机连接失败: {e}"),
                        true,
                    ));
                }
            }
        }
    }
}
