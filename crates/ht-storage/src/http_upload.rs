use ht_core::JobError;
use reqwest::multipart::{Form, Part};
use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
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

#[derive(Debug, Clone, Deserialize)]
pub struct PresignedPut {
    pub upload_url: String,
    pub public_url: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

pub async fn upload_presigned_s3(
    http: &Client,
    signed: &PresignedPut,
    file_path: &Path,
) -> Result<String, JobError> {
    let bytes = tokio::fs::read(file_path)
        .await
        .map_err(|e| JobError::job("FILESYSTEM", format!("读取待上传图片失败: {e}"), false))?;

    for attempt in 0..3 {
        let mut req = http
            .put(&signed.upload_url)
            .timeout(Duration::from_secs(60))
            .body(bytes.clone());
        for (k, v) in &signed.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        match req.send().await {
            Ok(resp) => {
                let code = resp.status().as_u16();
                if matches!(code, 200 | 201 | 204) {
                    return Ok(signed.public_url.clone());
                }
                if (code == 429 || code >= 500) && attempt < 2 {
                    tokio::time::sleep(Duration::from_secs(1 + attempt)).await;
                    continue;
                }
                let text = resp.text().await.unwrap_or_default();
                let snippet: String = text.chars().take(180).collect();
                return Err(JobError::job(
                    "UPLOAD_ERROR",
                    format!("预签名直传失败 HTTP {code}: {snippet}"),
                    true,
                ));
            }
            Err(e) => {
                if attempt == 2 {
                    return Err(JobError::job(
                        "UPLOAD_ERROR",
                        format!("预签名直传连接失败: {e}"),
                        true,
                    ));
                }
                tokio::time::sleep(Duration::from_secs(1 + attempt)).await;
            }
        }
    }
    Err(JobError::job("UPLOAD_ERROR", "预签名直传重试耗尽", true))
}

pub async fn upload_catbox(
    http: &Client,
    upload_url: &str,
    userhash: &str,
    file_path: &Path,
) -> Result<String, JobError> {
    let endpoint = {
        let u = upload_url.trim();
        if u.is_empty() || u.trim_end_matches('/') == "https://telegra.ph/upload" {
            "https://catbox.moe/user/api.php"
        } else {
            u
        }
    };
    let ext = file_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_else(|| ".jpg".to_string());
    let filename = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("page.jpg")
        .to_string();
    let bytes = tokio::fs::read(file_path)
        .await
        .map_err(|e| JobError::job("FILESYSTEM", format!("读取待上传图片失败: {e}"), false))?;

    for attempt in 0..3 {
        let part = Part::bytes(bytes.clone())
            .file_name(filename.clone())
            .mime_str(content_type_for_ext(&ext))
            .map_err(|e| JobError::job("UPLOAD_ERROR", format!("构建上传表单失败: {e}"), false))?;
        let mut form = Form::new()
            .text("reqtype", "fileupload")
            .part("fileToUpload", part);
        if !userhash.trim().is_empty() {
            form = form.text("userhash", userhash.trim().to_string());
        }
        match http
            .post(endpoint)
            .header(
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36",
            )
            .multipart(form)
            .timeout(Duration::from_secs(60))
            .send()
            .await
        {
            Ok(resp) => {
                let code = resp.status().as_u16();
                let text = resp.text().await.unwrap_or_default().trim().to_string();
                if code == 200
                    && (text.starts_with("https://") || text.starts_with("http://"))
                    && !text.chars().any(char::is_whitespace)
                {
                    return Ok(text);
                }
                if (code == 429 || code >= 500) && attempt < 2 {
                    tokio::time::sleep(Duration::from_secs(1 + attempt)).await;
                    continue;
                }
                let snippet: String = text.chars().take(180).collect();
                return Err(JobError::job(
                    "TELEGRAPH_ERROR",
                    format!("Catbox 上传失败 HTTP {code}: {snippet}"),
                    true,
                ));
            }
            Err(e) => {
                if attempt == 2 {
                    return Err(JobError::job(
                        "TELEGRAPH_ERROR",
                        format!("Catbox 连接失败: {e}"),
                        true,
                    ));
                }
                tokio::time::sleep(Duration::from_secs(1 + attempt)).await;
            }
        }
    }
    Err(JobError::job(
        "TELEGRAPH_ERROR",
        "Catbox 上传重试耗尽",
        true,
    ))
}

pub async fn upload_telegraph_proxy(
    http: &Client,
    url: &str,
    file_path: &Path,
) -> Result<String, JobError> {
    let ext = file_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_else(|| ".jpg".to_string());
    let filename = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("page.jpg")
        .to_string();
    let bytes = tokio::fs::read(file_path)
        .await
        .map_err(|e| JobError::job("FILESYSTEM", format!("读取待上传图片失败: {e}"), false))?;

    for attempt in 0..3 {
        let part = Part::bytes(bytes.clone())
            .file_name(filename.clone())
            .mime_str(content_type_for_ext(&ext))
            .map_err(|e| JobError::job("UPLOAD_ERROR", format!("构建上传表单失败: {e}"), false))?;
        let form = Form::new().part("file", part);
        match http
            .post(url)
            .header(
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36",
            )
            .multipart(form)
            .timeout(Duration::from_secs(60))
            .send()
            .await
        {
            Ok(resp) => {
                let code = resp.status().as_u16();
                let text = resp.text().await.unwrap_or_default();
                if code != 200 {
                    if (code == 429 || code >= 500) && attempt < 2 {
                        tokio::time::sleep(Duration::from_secs(1 + attempt)).await;
                        continue;
                    }
                    return Err(JobError::job(
                        "TELEGRAPH_ERROR",
                        format!(
                            "HTTP {code}: {}",
                            text.chars().take(180).collect::<String>()
                        ),
                        true,
                    ));
                }
                if let Ok(val) = serde_json::from_str::<Value>(&text) {
                    if let Some(src) = val
                        .as_array()
                        .and_then(|a| a.first())
                        .and_then(|v| v.get("src"))
                        .and_then(|v| v.as_str())
                    {
                        if src.starts_with("http://") || src.starts_with("https://") {
                            return Ok(src.to_string());
                        }
                        if !src.starts_with('/') {
                            return Err(JobError::job(
                                "UPLOAD_ERROR",
                                "代理上传返回的相对路径无效",
                                true,
                            ));
                        }
                        let base = if let Some((scheme, rest)) = url.split_once("://") {
                            let host = rest.split('/').next().unwrap_or("telegra.ph");
                            format!("{scheme}://{host}")
                        } else {
                            "https://telegra.ph".to_string()
                        };
                        return Ok(format!("{base}{src}"));
                    }
                    if let Some(u) = val
                        .get("url")
                        .or_else(|| val.get("src"))
                        .and_then(|v| v.as_str())
                    {
                        if !u.starts_with("http://") && !u.starts_with("https://") {
                            return Err(JobError::job(
                                "UPLOAD_ERROR",
                                "代理上传返回了非 HTTP(S) 链接",
                                true,
                            ));
                        }
                        return Ok(u.to_string());
                    }
                    if let Some(err) = val.get("error") {
                        return Err(JobError::job(
                            "TELEGRAPH_ERROR",
                            format!("代理上传响应错误: {err}"),
                            true,
                        ));
                    }
                }
                let trimmed = text.trim();
                if (trimmed.starts_with("https://") || trimmed.starts_with("http://"))
                    && !trimmed.chars().any(char::is_whitespace)
                {
                    return Ok(trimmed.to_string());
                }
                return Err(JobError::job(
                    "TELEGRAPH_ERROR",
                    format!(
                        "代理上传返回未知数据: {}",
                        trimmed.chars().take(180).collect::<String>()
                    ),
                    true,
                ));
            }
            Err(e) => {
                if attempt == 2 {
                    return Err(JobError::job(
                        "TELEGRAPH_ERROR",
                        format!("代理上传连接失败: {e}"),
                        true,
                    ));
                }
                tokio::time::sleep(Duration::from_secs(1 + attempt)).await;
            }
        }
    }
    Err(JobError::job("TELEGRAPH_ERROR", "代理上传重试耗尽", true))
}
