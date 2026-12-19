use crate::client::MasterClient;
use crate::error::AgentError;
use reqwest::multipart::{Form, Part};
use reqwest::Client;
use std::path::Path;
use std::time::Duration;

fn content_type_for_ext(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        ".jpg" | ".jpeg" => "image/jpeg",
        ".png" => "image/png",
        ".webp" => "image/webp",
        ".gif" => "image/gif",
        _ => "image/jpeg",
    }
}

pub async fn upload_presigned_s3(
    client: &MasterClient,
    http: &Client,
    task_id: &str,
    lease_token: &str,
    file_path: &Path,
    chapter_ordinal: i64,
    page_token: &str,
) -> Result<String, AgentError> {
    let ext = file_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_else(|| ".jpg".to_string());

    let bytes = tokio::fs::read(file_path)
        .await
        .map_err(|e| AgentError::job("FILESYSTEM", format!("读取待上传图片失败: {e}"), false))?;

    let mut signed = client
        .presign_upload(task_id, lease_token, chapter_ordinal, page_token, &ext)
        .await?;

    for attempt in 0..3 {
        let mut req = http
            .put(&signed.upload_url)
            .body(bytes.clone());
        for (k, v) in &signed.headers {
            req = req.header(k.as_str(), v.as_str());
        }

        match req.send().await {
            Ok(resp) => {
                let code = resp.status().as_u16();
                if matches!(code, 200 | 201 | 204) {
                    return Ok(signed.public_url);
                }
                if code == 403 && attempt == 0 {
                    signed = client
                        .presign_upload(task_id, lease_token, chapter_ordinal, page_token, &ext)
                        .await?;
                    continue;
                }
                if (code == 429 || code >= 500) && attempt < 2 {
                    tokio::time::sleep(Duration::from_secs(1 + attempt)).await;
                    continue;
                }
                let text = resp.text().await.unwrap_or_default();
                let snippet: String = text.chars().take(180).collect();
                return Err(AgentError::job(
                    "UPLOAD_ERROR",
                    format!("预签名直传失败 HTTP {code}: {snippet}"),
                    true,
                ));
            }
            Err(e) => {
                if attempt == 2 {
                    return Err(AgentError::job(
                        "UPLOAD_ERROR",
                        format!("预签名直传连接失败: {e}"),
                        true,
                    ));
                }
                tokio::time::sleep(Duration::from_secs(1 + attempt)).await;
            }
        }
    }
    Err(AgentError::job("UPLOAD_ERROR", "预签名直传重试耗尽", true))
}

pub async fn upload_catbox(
    http: &Client,
    upload_url: &str,
    userhash: &str,
    file_path: &Path,
) -> Result<String, AgentError> {
    let bytes = tokio::fs::read(file_path)
        .await
        .map_err(|e| AgentError::job("FILESYSTEM", format!("读取待上传图片失败: {e}"), false))?;
    let file_name = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("image.jpg")
        .to_string();
    let ext = file_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_else(|| ".jpg".to_string());
    let mime = content_type_for_ext(&ext);

    for attempt in 0..3 {
        let part = Part::bytes(bytes.clone())
            .file_name(file_name.clone())
            .mime_str(mime)
            .map_err(|_| AgentError::job("UPLOAD_ERROR", "无效的图片 MIME 类型", false))?;
        let mut form = Form::new()
            .text("reqtype", "fileupload")
            .part("fileToUpload", part);
        if !userhash.is_empty() {
            form = form.text("userhash", userhash.to_string());
        }

        match http
            .post(upload_url)
            .header(
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36",
            )
            .multipart(form)
            .send()
            .await
        {
            Ok(resp) => {
                let code = resp.status().as_u16();
                let text = resp.text().await.unwrap_or_default();
                let url = text.trim();
                if code == 200
                    && (url.starts_with("https://") || url.starts_with("http://"))
                    && !url.chars().any(char::is_whitespace)
                {
                    return Ok(url.to_string());
                }
                if (code == 429 || code >= 500) && attempt < 2 {
                    tokio::time::sleep(Duration::from_secs(1 + attempt)).await;
                    continue;
                }
                let snippet: String = text.chars().take(180).collect();
                return Err(AgentError::job(
                    "UPLOAD_ERROR",
                    format!("Catbox 上传失败 HTTP {code}: {snippet}"),
                    true,
                ));
            }
            Err(e) => {
                if attempt == 2 {
                    return Err(AgentError::job(
                        "UPLOAD_ERROR",
                        format!("Catbox 连接失败: {e}"),
                        true,
                    ));
                }
                tokio::time::sleep(Duration::from_secs(1 + attempt)).await;
            }
        }
    }
    Err(AgentError::job("UPLOAD_ERROR", "Catbox 上传重试耗尽", true))
}
