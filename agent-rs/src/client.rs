use crate::error::AgentError;
use crate::models::{
    ApiEnvelope, ClaimResponse, CompleteChapterPayload, HeartbeatRequest, HeartbeatResponse, Page,
    PresignResponse, ProgressResponse,
};
use reqwest::Client;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};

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

        let text = resp
            .text()
            .await
            .map_err(|e| AgentError::job("NETWORK", format!("读取 Master 响应失败: {e}"), true))?;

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
        });
        self.post_json("/api/worker/v1/tasks/claim", &payload, true)
            .await
    }

    pub async fn report_progress(
        &self,
        task_id: &str,
        lease_token: &str,
        status: Option<&str>,
        phase: Option<&str>,
        progress: Option<&str>,
    ) -> Result<ProgressResponse, AgentError> {
        let mut payload = serde_json::Map::new();
        payload.insert("lease_token".to_string(), json!(lease_token));
        if let Some(s) = status {
            payload.insert("status".to_string(), json!(s));
        }
        if let Some(p) = phase {
            payload.insert("phase".to_string(), json!(p));
        }
        if let Some(msg) = progress {
            payload.insert("progress".to_string(), json!(msg));
        }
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
        let path = format!("/api/worker/v1/tasks/{task_id}/complete");
        let _: Option<Value> = self.post_json(&path, &payload, false).await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn fail_task(
        &self,
        task_id: &str,
        lease_token: &str,
        error_code: &str,
        error: &str,
        retryable: bool,
        delay: f64,
        cancelled: bool,
    ) -> Result<(), AgentError> {
        let payload = json!({
            "lease_token": lease_token,
            "error_code": error_code,
            "error": error,
            "retryable": retryable,
            "delay": delay,
            "cancelled": cancelled,
        });
        let path = format!("/api/worker/v1/tasks/{task_id}/fail");
        let _: Option<Value> = self.post_json(&path, &payload, false).await?;
        Ok(())
    }

    pub async fn presign_upload(
        &self,
        task_id: &str,
        lease_token: &str,
        chapter_ordinal: i64,
        page_token: &str,
        ext: &str,
    ) -> Result<PresignResponse, AgentError> {
        let payload = json!({
            "task_id": task_id,
            "lease_token": lease_token,
            "chapter_ordinal": chapter_ordinal,
            "page_token": page_token,
            "ext": ext,
        });
        let data = self
            .post_json("/api/worker/v1/storage/presign", &payload, false)
            .await?;
        data.ok_or_else(|| AgentError::job("MASTER_API_ERROR", "预签名响应缺少 data", true))
    }
}
