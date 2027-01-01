use futures_util::StreamExt;
use ht_core::JobError;
use reqwest::multipart::{Form, Part};
use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

const MAX_MEDIA_BYTES: u64 = 64 * 1024 * 1024;
const MAX_UPLOAD_RESP_BYTES: usize = 64 * 1024;

async fn read_bounded_file(file_path: &Path) -> Result<Vec<u8>, JobError> {
    use tokio::io::AsyncReadExt;

    let pre_meta = tokio::fs::symlink_metadata(file_path).await.map_err(|e| {
        JobError::job(
            "FILESYSTEM",
            format!("读取待上传图片元数据失败: {e}"),
            false,
        )
    })?;
    if pre_meta.file_type().is_symlink() || !pre_meta.is_file() {
        return Err(JobError::job(
            "FILESYSTEM",
            "拒绝上传符号链接或非普通文件",
            false,
        ));
    }
    let file = tokio::fs::File::open(file_path).await.map_err(|e| {
        JobError::job("FILESYSTEM", format!("打开待上传图片失败: {e}"), false)
    })?;
    let meta = file.metadata().await.map_err(|e| {
        JobError::job(
            "FILESYSTEM",
            format!("读取待上传图片元数据失败: {e}"),
            false,
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if pre_meta.dev() != meta.dev() || pre_meta.ino() != meta.ino() {
            return Err(JobError::job(
                "FILESYSTEM",
                "待上传图片在打开期间发生变化",
                false,
            ));
        }
    }
    if !meta.is_file() {
        return Err(JobError::job(
            "FILESYSTEM",
            "拒绝上传符号链接或非普通文件",
            false,
        ));
    }
    if meta.len() > MAX_MEDIA_BYTES {
        return Err(JobError::job(
            "SIZE_LIMIT",
            "待上传图片体积超出上限 (64 MiB)",
            false,
        ));
    }
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(MAX_MEDIA_BYTES as usize));
    file.take(MAX_MEDIA_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| JobError::job("FILESYSTEM", format!("读取待上传图片失败: {e}"), false))?;
    if bytes.len() as u64 > MAX_MEDIA_BYTES {
        return Err(JobError::job(
            "SIZE_LIMIT",
            "待上传图片体积超出上限 (64 MiB)",
            false,
        ));
    }
    Ok(bytes)
}

fn is_valid_http_media_url(raw: &str) -> bool {
    !raw.chars().any(|c| c.is_whitespace() || c.is_control())
        && reqwest::Url::parse(raw)
            .is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some())
}

async fn read_text_bounded(resp: reqwest::Response, max_bytes: usize) -> String {
    let mut buf = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let Ok(bytes) = chunk else {
            break;
        };
        let remaining = max_bytes.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        let take = bytes.len().min(remaining);
        buf.extend_from_slice(&bytes[..take]);
        if take < bytes.len() {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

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
    let bytes = read_bounded_file(file_path).await?;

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
                let text = read_text_bounded(resp, MAX_UPLOAD_RESP_BYTES).await;
                let snippet: String = text.chars().take(180).collect();
                let retryable = !matches!(code, 400 | 401 | 404 | 405 | 413);
                return Err(JobError::job(
                    "UPLOAD_ERROR",
                    format!("预签名直传失败 HTTP {code}: {snippet}"),
                    retryable,
                ));
            }
            Err(e) => {
                if attempt == 2 {
                    return Err(JobError::job(
                        "UPLOAD_ERROR",
                        format!("预签名直传连接失败: {}", e.without_url()),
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
    let bytes = read_bounded_file(file_path).await?;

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
                let text = read_text_bounded(resp, MAX_UPLOAD_RESP_BYTES)
                    .await
                    .trim()
                    .to_string();
                if code == 200 && is_valid_http_media_url(&text) {
                    return Ok(text);
                }
                if (code == 429 || code >= 500) && attempt < 2 {
                    tokio::time::sleep(Duration::from_secs(1 + attempt)).await;
                    continue;
                }
                let snippet: String = text.chars().take(180).collect();
                let retryable = !matches!(code, 400 | 401 | 404 | 405 | 413);
                return Err(JobError::job(
                    "TELEGRAPH_ERROR",
                    format!("Catbox 上传失败 HTTP {code}: {snippet}"),
                    retryable,
                ));
            }
            Err(e) => {
                if attempt == 2 {
                    return Err(JobError::job(
                        "TELEGRAPH_ERROR",
                        format!("Catbox 连接失败: {}", e.without_url()),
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
    let bytes = read_bounded_file(file_path).await?;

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
                let text = read_text_bounded(resp, MAX_UPLOAD_RESP_BYTES).await;
                if code != 200 {
                    if (code == 429 || code >= 500) && attempt < 2 {
                        tokio::time::sleep(Duration::from_secs(1 + attempt)).await;
                        continue;
                    }
                    let retryable = !matches!(code, 400 | 401 | 404 | 405 | 413);
                    return Err(JobError::job(
                        "TELEGRAPH_ERROR",
                        format!(
                            "HTTP {code}: {}",
                            text.chars().take(180).collect::<String>()
                        ),
                        retryable,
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
                            if !is_valid_http_media_url(src) {
                                return Err(JobError::job(
                                    "UPLOAD_ERROR",
                                    "代理上传返回的链接格式无效",
                                    true,
                                ));
                            }
                            return Ok(src.to_string());
                        }
                        if !src.starts_with('/')
                            || src.starts_with("//")
                            || src.chars().any(|c| c.is_whitespace() || c.is_control())
                        {
                            return Err(JobError::job(
                                "UPLOAD_ERROR",
                                "代理上传返回的相对路径无效",
                                true,
                            ));
                        }
                        let base = match reqwest::Url::parse(url) {
                            Ok(u)
                                if matches!(u.scheme(), "http" | "https")
                                    && u.host_str().is_some() =>
                            {
                                let mut origin = format!("{}://{}", u.scheme(), u.host_str().unwrap());
                                if let Some(p) = u.port() {
                                    origin.push_str(&format!(":{p}"));
                                }
                                origin
                            }
                            _ => {
                                return Err(JobError::job(
                                    "UPLOAD_ERROR",
                                    "代理上传地址无效",
                                    false,
                                ));
                            }
                        };
                        let joined = format!("{base}{src}");
                        if !is_valid_http_media_url(&joined) {
                            return Err(JobError::job(
                                "UPLOAD_ERROR",
                                "代理上传返回的拼接链接无效",
                                true,
                            ));
                        }
                        return Ok(joined);
                    }
                    if let Some(u) = val
                        .get("url")
                        .or_else(|| val.get("src"))
                        .and_then(|v| v.as_str())
                    {
                        if !is_valid_http_media_url(u) {
                            return Err(JobError::job(
                                "UPLOAD_ERROR",
                                "代理上传返回了无效的 HTTP(S) 链接",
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
                if is_valid_http_media_url(trimmed) {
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
                        format!("代理上传连接失败: {}", e.without_url()),
                        true,
                    ));
                }
                tokio::time::sleep(Duration::from_secs(1 + attempt)).await;
            }
        }
    }
    Err(JobError::job("TELEGRAPH_ERROR", "代理上传重试耗尽", true))
}
