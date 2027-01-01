use aws_credential_types::Credentials;
use aws_sigv4::http_request::{
    sign, SignableBody, SignableRequest, SignatureLocation, SigningSettings,
};
use aws_sigv4::sign::v4;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use futures_util::StreamExt;
use ht_core::JobError;
use md5::{Digest, Md5};
use quick_xml::events::Event;
use quick_xml::Reader;
use regex::Regex;
use reqwest::{Client, Method};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};
use tracing::warn;
use uuid::Uuid;

const MAX_BACKUP_BYTES: usize = 64 * 1024 * 1024;
const MAX_MEDIA_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const MAX_XML_BODY_BYTES: usize = 8 * 1024 * 1024;

async fn read_text_bounded(
    resp: reqwest::Response,
    max_bytes: usize,
    truncate: bool,
) -> Result<String, JobError> {
    let mut buf = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes =
            chunk.map_err(|e| JobError::job("S3_ERROR", format!("读取响应体失败: {e}"), true))?;
        let remaining = max_bytes.saturating_sub(buf.len());
        if remaining == 0 {
            if truncate {
                break;
            }
            return Err(JobError::job(
                "SIZE_LIMIT",
                format!("S3 响应体超出上限 ({max_bytes} 字节)"),
                false,
            ));
        }
        let take = bytes.len().min(remaining);
        buf.extend_from_slice(&bytes[..take]);
        if take < bytes.len() {
            if truncate {
                break;
            }
            return Err(JobError::job(
                "SIZE_LIMIT",
                format!("S3 响应体超出上限 ({max_bytes} 字节)"),
                false,
            ));
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn validate_object_key(key: &str) -> Result<String, JobError> {
    let trimmed = key.trim().trim_start_matches('/');
    if trimmed.is_empty()
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_control)
        || trimmed
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(JobError::validation("Invalid S3 object key"));
    }
    Ok(trimmed.to_string())
}

fn encode_s3_key(key: &str) -> String {
    key.trim_start_matches('/')
        .split('/')
        .map(encode_s3_segment)
        .collect::<Vec<_>>()
        .join("/")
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

fn page_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9]{1,6}(?:_[0-9]{1,4})?$").unwrap())
}

fn version_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_-]{1,32}$").unwrap())
}

fn ext_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\.[a-z0-9]{1,8}$").unwrap())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BucketInfo {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub public_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct S3ObjectEntry {
    pub key: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresignedPutOutput {
    pub upload_url: String,
    pub public_url: String,
    pub object_key: String,
    pub headers: HashMap<String, String>,
    pub expires_in: u64,
}

#[derive(Clone)]
pub struct S3Client {
    http: Client,
    endpoint_url: String,
    bucket_name: String,
    access_key_id: String,
    secret_access_key: String,
    public_url: String,
    region_name: String,
    key_prefix: String,
}

impl S3Client {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        endpoint_url: &str,
        bucket_name: &str,
        access_key_id: &str,
        secret_access_key: &str,
        public_url: &str,
        region_name: &str,
        key_prefix: &str,
    ) -> Self {
        let endpoint = endpoint_url.trim().trim_end_matches('/').to_string();
        let mut pub_url = public_url.trim().trim_end_matches('/').to_string();
        if !pub_url.is_empty() && !pub_url.contains("://") {
            pub_url = format!("https://{pub_url}");
        }
        let mut prefix = key_prefix.trim().trim_start_matches('/').to_string();
        if prefix.contains('\\')
            || prefix.chars().any(char::is_control)
            || prefix
                .split('/')
                .any(|seg| !seg.is_empty() && (seg == "." || seg == ".."))
        {
            warn!(prefix = %prefix, "invalid_s3_key_prefix_sanitized");
            prefix = prefix
                .split('/')
                .filter(|seg| !seg.is_empty() && *seg != "." && *seg != "..")
                .map(|seg| seg.replace('\\', "_"))
                .collect::<Vec<_>>()
                .join("/");
        }
        if !prefix.is_empty() && !prefix.ends_with('/') {
            prefix.push('/');
        }
        let region = {
            let r = region_name.trim();
            if r.is_empty() {
                "auto".to_string()
            } else {
                r.to_string()
            }
        };
        let http = Client::builder()
            .timeout(Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| Client::new());

        Self {
            http,
            endpoint_url: endpoint,
            bucket_name: bucket_name.trim().to_string(),
            access_key_id: access_key_id.trim().to_string(),
            secret_access_key: secret_access_key.trim().to_string(),
            public_url: pub_url,
            region_name: region,
            key_prefix: prefix,
        }
    }

    pub fn from_settings(s: &ht_core::Settings) -> Option<Self> {
        if s.s3_endpoint_url.is_empty() || s.s3_bucket_name.is_empty() {
            return None;
        }
        Some(Self::new(
            &s.s3_endpoint_url,
            &s.s3_bucket_name,
            &s.s3_access_key_id,
            &s.s3_secret_access_key,
            &s.s3_public_url,
            &s.s3_region_name,
            &s.s3_key_prefix,
        ))
    }

    pub fn is_configured(&self) -> bool {
        !self.endpoint_url.is_empty()
            && !self.bucket_name.is_empty()
            && !self.access_key_id.is_empty()
            && !self.secret_access_key.is_empty()
    }

    pub fn endpoint_url(&self) -> &str {
        &self.endpoint_url
    }

    pub fn bucket_name(&self) -> &str {
        &self.bucket_name
    }

    pub fn region_name(&self) -> &str {
        &self.region_name
    }

    pub fn key_prefix(&self) -> &str {
        &self.key_prefix
    }

    pub fn public_base_url(&self) -> String {
        if !self.public_url.is_empty() {
            self.public_url.clone()
        } else {
            format!("{}/{}", self.endpoint_url, self.bucket_name)
        }
    }

    pub fn library_backup_key(&self) -> String {
        format!("{}_backup/library.json", self.key_prefix)
    }

    pub fn build_key(
        &self,
        source_id: &str,
        chapter_ordinal: i64,
        page_token: &str,
        ext: &str,
        version: &str,
    ) -> Result<String, JobError> {
        let clean_id = crate::local::validate_storage_id(source_id)?;
        let token = page_token.trim();
        if !page_token_re().is_match(token) {
            return Err(JobError::validation("Invalid page_number for S3 key"));
        }
        let ver = version.trim();
        let object_name = if !ver.is_empty() {
            if !version_re().is_match(ver) {
                return Err(JobError::validation("Invalid version for S3 key"));
            }
            format!("{ver}_{token}")
        } else {
            token.to_string()
        };
        if chapter_ordinal < 0 {
            return Err(JobError::validation("Invalid chapter_ordinal for S3 key"));
        }
        let normalized_ext = if ext.starts_with('.') {
            ext.to_ascii_lowercase()
        } else {
            format!(".{}", ext.to_ascii_lowercase())
        };
        if !ext_re().is_match(&normalized_ext) {
            return Err(JobError::validation("Invalid extension for S3 key"));
        }
        Ok(format!(
            "{}{clean_id}/{chapter_ordinal:04}/{object_name}{normalized_ext}",
            self.key_prefix
        ))
    }

    fn object_url(&self, key: &str) -> String {
        format!(
            "{}/{}/{}",
            self.endpoint_url,
            self.bucket_name,
            encode_s3_key(key)
        )
    }

    fn public_object_url(&self, key: &str) -> String {
        format!("{}/{}", self.public_base_url(), encode_s3_key(key))
    }

    fn credentials(&self) -> Credentials {
        Credentials::new(
            self.access_key_id.clone(),
            self.secret_access_key.clone(),
            None,
            None,
            "ht-storage",
        )
    }

    fn sign_request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<http::HeaderMap, JobError> {
        if !self.is_configured() {
            return Err(JobError::job(
                "S3_CONFIG",
                "S3/R2/B2 对象存储未配置完整",
                false,
            ));
        }
        let identity = self.credentials().into();
        let mut settings = SigningSettings::default();
        settings.percent_encoding_mode = aws_sigv4::http_request::PercentEncodingMode::Single;
        settings.payload_checksum_kind = aws_sigv4::http_request::PayloadChecksumKind::XAmzSha256;
        let params = v4::SigningParams::builder()
            .identity(&identity)
            .region(&self.region_name)
            .name("s3")
            .time(SystemTime::now())
            .settings(settings)
            .build()
            .map_err(|e| JobError::job("S3_SIGN", format!("构建 SigV4 参数失败: {e}"), false))?
            .into();

        let signable = SignableRequest::new(
            method,
            url,
            headers.iter().copied(),
            SignableBody::Bytes(body),
        )
        .map_err(|e| JobError::job("S3_SIGN", format!("构建待签名请求失败: {e}"), false))?;

        let (instructions, _) = sign(signable, &params)
            .map_err(|e| JobError::job("S3_SIGN", format!("SigV4 签名失败: {e}"), false))?
            .into_parts();

        let mut req = http::Request::builder()
            .method(method)
            .uri(url)
            .body(())
            .map_err(|e| JobError::job("S3_SIGN", format!("构建 HTTP 头失败: {e}"), false))?;
        for (k, v) in headers {
            let name = http::header::HeaderName::from_bytes(k.as_bytes())
                .map_err(|e| JobError::job("S3_SIGN", format!("无效请求头名称 {k}: {e}"), false))?;
            let val = http::HeaderValue::from_str(v)
                .map_err(|e| JobError::job("S3_SIGN", format!("无效请求头值 {k}: {e}"), false))?;
            req.headers_mut().insert(name, val);
        }
        instructions.apply_to_request_http1x(&mut req);
        Ok(req.into_parts().0.headers)
    }

    pub async fn verify_bucket(&self) -> Result<BucketInfo, JobError> {
        let url = format!("{}/{}", self.endpoint_url, self.bucket_name);
        let headers = self.sign_request("HEAD", &url, &[], &[])?;
        let resp = self
            .http
            .request(Method::HEAD, &url)
            .headers(headers)
            .send()
            .await
            .map_err(|e| {
                JobError::job(
                    "S3_ERROR",
                    format!("连接存储桶失败: {}", e.without_url()),
                    true,
                )
            })?;
        if !resp.status().is_success() {
            return Err(JobError::job(
                "S3_ERROR",
                format!("存储桶验证失败 [{}]", resp.status()),
                false,
            ));
        }
        Ok(BucketInfo {
            endpoint: self.endpoint_url.clone(),
            bucket: self.bucket_name.clone(),
            region: self.region_name.clone(),
            public_url: self.public_base_url(),
        })
    }

    pub async fn upload_bytes(
        &self,
        object_key: &str,
        body: Vec<u8>,
        content_type: &str,
        cache_control: &str,
    ) -> Result<String, JobError> {
        let clean_key = validate_object_key(object_key)?;
        let url = self.object_url(&clean_key);
        let hdrs = [
            ("Content-Type", content_type),
            ("Cache-Control", cache_control),
        ];
        let signed = self.sign_request("PUT", &url, &hdrs, &body)?;
        let resp = self
            .http
            .put(&url)
            .headers(signed)
            .body(body)
            .send()
            .await
            .map_err(|e| JobError::job("S3_ERROR", format!("上传数据至存储桶失败: {e}"), true))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = read_text_bounded(resp, MAX_ERROR_BODY_BYTES, true)
                .await
                .unwrap_or_default();
            return Err(JobError::job(
                "S3_ERROR",
                format!(
                    "上传数据至存储桶失败 HTTP {status}: {}",
                    text.chars().take(200).collect::<String>()
                ),
                true,
            ));
        }
        Ok(self.public_object_url(&clean_key))
    }

    pub async fn upload_file(
        &self,
        local_path: &Path,
        object_key: Option<&str>,
    ) -> Result<String, JobError> {
        use tokio::io::AsyncReadExt;

        let pre_meta = tokio::fs::symlink_metadata(local_path).await.map_err(|_| {
            JobError::job(
                "S3_ERROR",
                format!("文件不存在: {}", local_path.display()),
                false,
            )
        })?;
        if pre_meta.file_type().is_symlink() || !pre_meta.is_file() {
            return Err(JobError::job(
                "S3_ERROR",
                format!("拒绝上传非法文件: {}", local_path.display()),
                false,
            ));
        }
        let file = tokio::fs::File::open(local_path).await.map_err(|e| {
            JobError::job("FILESYSTEM", format!("打开待上传文件失败: {e}"), false)
        })?;
        let meta = file.metadata().await.map_err(|e| {
            JobError::job("FILESYSTEM", format!("读取待上传文件元数据失败: {e}"), false)
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if pre_meta.dev() != meta.dev() || pre_meta.ino() != meta.ino() {
                return Err(JobError::job(
                    "S3_ERROR",
                    "待上传文件在打开期间发生变化",
                    false,
                ));
            }
        }
        if !meta.is_file() {
            return Err(JobError::job(
                "S3_ERROR",
                format!("拒绝上传非法文件: {}", local_path.display()),
                false,
            ));
        }
        if meta.len() > MAX_MEDIA_BYTES {
            return Err(JobError::job(
                "SIZE_LIMIT",
                "待上传文件体积超出上限 (64 MiB)",
                false,
            ));
        }
        let ext = local_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{e}"))
            .unwrap_or_default();
        let content_type = content_type_for_ext(&ext);
        let key = match object_key {
            Some(k) if !k.trim().is_empty() => validate_object_key(k)?,
            _ => {
                let name = local_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("file.jpg");
                let safe_name: String = name
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                            c
                        } else {
                            '_'
                        }
                    })
                    .collect();
                let safe_name = safe_name.trim_matches('.').to_string();
                let safe_name = if safe_name.is_empty() {
                    "file.jpg".to_string()
                } else {
                    safe_name
                };
                format!(
                    "{}{}_{}",
                    self.key_prefix,
                    &Uuid::new_v4().simple().to_string()[..16],
                    safe_name
                )
            }
        };
        let mut bytes = Vec::with_capacity((meta.len() as usize).min(MAX_MEDIA_BYTES as usize));
        file.take(MAX_MEDIA_BYTES + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|e| JobError::job("FILESYSTEM", format!("读取待上传文件失败: {e}"), false))?;
        if bytes.len() as u64 > MAX_MEDIA_BYTES {
            return Err(JobError::job(
                "SIZE_LIMIT",
                "待上传文件体积超出上限 (64 MiB)",
                false,
            ));
        }
        self.upload_bytes(
            &key,
            bytes,
            content_type,
            "public, max-age=31536000, immutable",
        )
        .await
    }

    pub async fn upload_json(&self, object_key: &str, data: &Value) -> Result<String, JobError> {
        let payload = serde_json::to_vec(data)
            .map_err(|e| JobError::job("S3_ERROR", format!("序列化备份 JSON 失败: {e}"), false))?;
        self.upload_bytes(
            object_key,
            payload,
            "application/json; charset=utf-8",
            "no-store",
        )
        .await
    }

    pub async fn download_bytes(
        &self,
        object_key: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, JobError> {
        let clean_key = validate_object_key(object_key)?;
        let url = self.object_url(&clean_key);
        let signed = self.sign_request("GET", &url, &[], &[])?;
        let resp = self
            .http
            .get(&url)
            .headers(signed)
            .send()
            .await
            .map_err(|e| JobError::job("S3_ERROR", format!("从存储桶读取对象失败: {e}"), true))?;
        if resp.status().as_u16() == 404 {
            return Ok(None);
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let _ = read_text_bounded(resp, MAX_ERROR_BODY_BYTES, true).await;
            return Err(JobError::job(
                "S3_ERROR",
                format!("从存储桶读取对象失败 HTTP {status}"),
                true,
            ));
        }

        let mut buf = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk
                .map_err(|e| JobError::job("S3_ERROR", format!("读取对象流失败: {e}"), true))?;
            if buf.len() + bytes.len() > max_bytes {
                return Err(JobError::job(
                    "S3_ERROR",
                    format!("对象体积超出上限 ({} MiB)", max_bytes / (1024 * 1024)),
                    false,
                ));
            }
            buf.extend_from_slice(&bytes);
        }
        Ok(Some(buf))
    }

    pub async fn head_object_size(&self, object_key: &str) -> Result<Option<u64>, JobError> {
        let clean_key = validate_object_key(object_key)?;
        let url = self.object_url(&clean_key);
        let signed = self.sign_request("HEAD", &url, &[], &[])?;
        let resp = self
            .http
            .request(Method::HEAD, &url)
            .headers(signed)
            .send()
            .await
            .map_err(|e| JobError::job("S3_ERROR", format!("检查对象元数据失败: {e}"), true))?;
        if resp.status().as_u16() == 404 {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(JobError::job(
                "S3_ERROR",
                format!("检查对象元数据失败 HTTP {}", resp.status()),
                true,
            ));
        }
        let len = resp
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        Ok(Some(len))
    }

    pub async fn list_objects(
        &self,
        prefix: &str,
        max_objects: usize,
    ) -> Result<(Vec<S3ObjectEntry>, bool), JobError> {
        if !self.is_configured() {
            return Err(JobError::job(
                "S3_CONFIG",
                "S3/R2/B2 对象存储未配置完整",
                false,
            ));
        }
        let mut all = Vec::new();
        let mut continuation: Option<String> = None;
        let mut seen_tokens = std::collections::HashSet::new();
        let mut truncated = false;
        loop {
            let mut query = format!("list-type=2&prefix={}", encode_s3_segment(prefix));
            if let Some(ref token) = continuation {
                query.push_str(&format!("&continuation-token={}", encode_s3_segment(token)));
            }
            let url = format!("{}/{}?{query}", self.endpoint_url, self.bucket_name);
            let signed = self.sign_request("GET", &url, &[], &[])?;
            let resp = self
                .http
                .get(&url)
                .headers(signed)
                .send()
                .await
                .map_err(|e| JobError::job("S3_ERROR", format!("列出对象失败: {e}"), true))?;
            if !resp.status().is_success() {
                let status = resp.status();
                let _ = read_text_bounded(resp, MAX_ERROR_BODY_BYTES, true).await;
                return Err(JobError::job(
                    "S3_ERROR",
                    format!("列出对象失败 HTTP {status}"),
                    true,
                ));
            }
            let xml = read_text_bounded(resp, MAX_XML_BODY_BYTES, false).await?;
            let (entries, next_token, page_truncated) = parse_list_objects_with_size_xml(&xml)?;
            for entry in entries {
                if all.len() >= max_objects {
                    truncated = true;
                    return Ok((all, truncated));
                }
                all.push(entry);
            }
            if !page_truncated {
                break;
            }
            match next_token {
                Some(t) if !t.is_empty() && seen_tokens.insert(t.clone()) => {
                    continuation = Some(t);
                }
                _ => {
                    truncated = true;
                    break;
                }
            }
        }
        Ok((all, truncated))
    }

    pub async fn download_json(&self, object_key: &str) -> Result<Option<Value>, JobError> {
        let Some(buf) = self.download_bytes(object_key, MAX_BACKUP_BYTES).await? else {
            return Ok(None);
        };
        let parsed: Value = serde_json::from_slice(&buf).map_err(|e| {
            JobError::job("S3_ERROR", format!("R2 备份文件 JSON 格式无效: {e}"), false)
        })?;
        if !parsed.is_object() {
            return Err(JobError::job(
                "S3_ERROR",
                "R2 备份文件根节点必须是 JSON 对象",
                false,
            ));
        }
        Ok(Some(parsed))
    }

    pub fn generate_presigned_put(
        &self,
        object_key: &str,
        ext: &str,
        expires_in: u64,
    ) -> Result<PresignedPutOutput, JobError> {
        if !self.is_configured() {
            return Err(JobError::job(
                "S3_CONFIG",
                "S3/R2/B2 对象存储未配置完整",
                false,
            ));
        }
        let clean_key = validate_object_key(object_key)?;
        let normalized_ext = if ext.starts_with('.') {
            ext.to_ascii_lowercase()
        } else {
            format!(".{}", ext.to_ascii_lowercase())
        };
        let content_type = content_type_for_ext(&normalized_ext);
        let ttl = expires_in.clamp(60, 3600);
        let url = self.object_url(&clean_key);

        let identity = self.credentials().into();
        let mut settings = SigningSettings::default();
        settings.percent_encoding_mode = aws_sigv4::http_request::PercentEncodingMode::Single;
        settings.signature_location = SignatureLocation::QueryParams;
        settings.expires_in = Some(Duration::from_secs(ttl));
        settings.payload_checksum_kind = aws_sigv4::http_request::PayloadChecksumKind::NoHeader;

        let params = v4::SigningParams::builder()
            .identity(&identity)
            .region(&self.region_name)
            .name("s3")
            .time(SystemTime::now())
            .settings(settings)
            .build()
            .map_err(|e| JobError::job("S3_SIGN", format!("构建预签名参数失败: {e}"), false))?
            .into();

        let signable = SignableRequest::new(
            "PUT",
            &url,
            [("content-type", content_type)].into_iter(),
            SignableBody::UnsignedPayload,
        )
        .map_err(|e| JobError::job("S3_SIGN", format!("构建预签名请求失败: {e}"), false))?;

        let (instructions, _) = sign(signable, &params)
            .map_err(|e| JobError::job("S3_SIGN", format!("预签名失败: {e}"), false))?
            .into_parts();

        let mut req = http::Request::builder()
            .method("PUT")
            .uri(&url)
            .body(())
            .map_err(|e| JobError::job("S3_SIGN", format!("构建预签名 URI 失败: {e}"), false))?;
        instructions.apply_to_request_http1x(&mut req);
        let upload_url = req.uri().to_string();
        let mut headers = HashMap::new();
        headers.insert("Content-Type".to_string(), content_type.to_string());
        Ok(PresignedPutOutput {
            upload_url,
            public_url: self.public_object_url(&clean_key),
            object_key: clean_key,
            headers,
            expires_in: ttl,
        })
    }

    pub async fn delete_manga_objects(&self, source_id: &str) -> Result<usize, JobError> {
        if !self.is_configured() {
            return Ok(0);
        }
        let Ok(clean_id) = crate::local::validate_storage_id(source_id) else {
            return Ok(0);
        };

        let prefixes = [format!("{}{clean_id}/", self.key_prefix)];
        let mut deleted_total = 0usize;

        for prefix in prefixes {
            let mut continuation: Option<String> = None;
            let mut seen_tokens: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            loop {
                let mut query = format!("list-type=2&prefix={}", encode_s3_segment(&prefix));
                if let Some(ref token) = continuation {
                    query.push_str(&format!("&continuation-token={}", encode_s3_segment(token)));
                }
                let url = format!("{}/{}?{query}", self.endpoint_url, self.bucket_name);
                let signed = self.sign_request("GET", &url, &[], &[])?;
                let resp = self.http.get(&url).headers(signed).send().await.map_err(|e| {
                    warn!(prefix = %prefix, error = %e, "delete_manga_objects_list_failed");
                    JobError::job("S3_ERROR", format!("列出待删除对象失败: {e}"), true)
                })?;
                if !resp.status().is_success() {
                    let status = resp.status();
                    warn!(prefix = %prefix, status = %status, "delete_manga_objects_list_status");
                    return Err(JobError::job(
                        "S3_ERROR",
                        format!("列出待删除对象失败 HTTP {status}"),
                        true,
                    ));
                }
                let xml = read_text_bounded(resp, MAX_XML_BODY_BYTES, false)
                    .await
                    .inspect_err(|e| {
                        warn!(prefix = %prefix, error = %e, "delete_manga_objects_list_body_failed");
                    })?;
                let (keys, next_token, page_truncated) =
                    parse_list_objects_xml(&xml).inspect_err(|e| {
                        warn!(prefix = %prefix, error = %e, "delete_manga_objects_xml_failed");
                    })?;
                for chunk in keys.chunks(1000) {
                    let n = self.delete_batch(chunk).await.inspect_err(|e| {
                        warn!(prefix = %prefix, error = %e, "delete_manga_objects_batch_failed");
                    })?;
                    deleted_total += n;
                }
                if !page_truncated {
                    break;
                }
                match next_token {
                    Some(t) if !t.is_empty() && seen_tokens.insert(t.clone()) => {
                        continuation = Some(t);
                    }
                    _ => {
                        return Err(JobError::job(
                            "S3_ERROR",
                            "列出待删除对象分页中断，可能存在残留对象",
                            true,
                        ));
                    }
                }
            }
        }
        Ok(deleted_total)
    }

    async fn delete_batch(&self, keys: &[String]) -> Result<usize, JobError> {
        if keys.is_empty() {
            return Ok(0);
        }
        let mut xml = String::from("<Delete><Quiet>false</Quiet>");
        for k in keys {
            xml.push_str("<Object><Key>");
            xml.push_str(&xml_escape(k));
            xml.push_str("</Key></Object>");
        }
        xml.push_str("</Delete>");
        let body = xml.into_bytes();
        let md5_b64 = BASE64.encode(Md5::digest(&body));
        let url = format!("{}/{}?delete", self.endpoint_url, self.bucket_name);
        let hdrs = [
            ("Content-Type", "application/xml"),
            ("Content-MD5", md5_b64.as_str()),
        ];
        let signed = self.sign_request("POST", &url, &hdrs, &body)?;
        let resp = self
            .http
            .post(&url)
            .headers(signed)
            .body(body)
            .send()
            .await
            .map_err(|e| JobError::job("S3_ERROR", format!("批量删除对象失败: {e}"), true))?;
        if !resp.status().is_success() {
            return Err(JobError::job(
                "S3_ERROR",
                format!("批量删除对象失败 HTTP {}", resp.status()),
                true,
            ));
        }
        let resp_xml = read_text_bounded(resp, MAX_XML_BODY_BYTES, false).await?;
        let (deleted, errors) = count_delete_result_tags(&resp_xml);
        if errors > 0 {
            warn!(
                bucket = %self.bucket_name,
                requested = keys.len(),
                deleted = deleted,
                errors = errors,
                "s3_delete_batch_partial_errors"
            );
            return Err(JobError::job(
                "S3_ERROR",
                format!("批量删除对象部分失败：已删除 {deleted}/{}，失败 {errors}", keys.len()),
                true,
            ));
        }
        Ok(deleted)
    }
}

fn encode_s3_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

pub(crate) fn parse_list_objects_xml(
    xml: &str,
) -> Result<(Vec<String>, Option<String>, bool), JobError> {
    let (entries, next, truncated) = parse_list_objects_with_size_xml(xml)?;
    Ok((entries.into_iter().map(|e| e.key).collect(), next, truncated))
}

pub(crate) fn parse_list_objects_with_size_xml(
    xml: &str,
) -> Result<(Vec<S3ObjectEntry>, Option<String>, bool), JobError> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut entries = Vec::new();
    let mut next_token = None;
    let mut is_truncated: Option<bool> = None;
    let mut in_contents = false;
    let mut cur_key = String::new();
    let mut cur_size = 0u64;
    let mut text_buf = String::new();
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if e.local_name().as_ref() == b"Contents" {
                    in_contents = true;
                    cur_key.clear();
                    cur_size = 0;
                }
                text_buf.clear();
            }
            Ok(Event::Text(e)) => {
                let text = e.unescape().map_err(|err| {
                    JobError::job("S3_ERROR", format!("解析 S3 XML 转义失败: {err}"), true)
                })?;
                text_buf.push_str(&text);
            }
            Ok(Event::CData(e)) => {
                text_buf.push_str(&String::from_utf8_lossy(e.as_ref()));
            }
            Ok(Event::End(e)) => {
                let local_name = e.local_name();
                let name = local_name.as_ref();
                if in_contents && name == b"Key" {
                    let trimmed = text_buf.trim();
                    if !trimmed.is_empty() {
                        cur_key = trimmed.to_string();
                    }
                } else if in_contents && name == b"Size" {
                    cur_size = text_buf.trim().parse::<u64>().unwrap_or(0);
                } else if name == b"NextContinuationToken" {
                    let trimmed = text_buf.trim();
                    if !trimmed.is_empty() {
                        next_token = Some(trimmed.to_string());
                    }
                } else if name == b"IsTruncated" {
                    let trimmed = text_buf.trim();
                    is_truncated = Some(trimmed.eq_ignore_ascii_case("true"));
                } else if name == b"Contents" {
                    if !cur_key.is_empty() {
                        entries.push(S3ObjectEntry {
                            key: std::mem::take(&mut cur_key),
                            size: cur_size,
                        });
                    }
                    in_contents = false;
                }
                text_buf.clear();
            }
            Ok(Event::Eof) => break,
            Err(err) => {
                return Err(JobError::job(
                    "S3_ERROR",
                    format!("解析 S3 ListObjectsV2 XML 失败: {err}"),
                    true,
                ));
            }
            _ => {}
        }
        buf.clear();
    }
    let truncated = is_truncated == Some(true);
    let next = if truncated { next_token } else { None };
    Ok((entries, next, truncated))
}

fn count_delete_result_tags(xml: &str) -> (usize, usize) {
    let mut reader = Reader::from_str(xml);
    let mut deleted = 0usize;
    let mut errors = 0usize;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                b"Deleted" => deleted += 1,
                b"Error" => errors += 1,
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    (deleted, errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_list_objects_v2_xml() {
        let xml = r#"<ListBucketResult><IsTruncated>true</IsTruncated><Contents><Key>manga/123/0001/0001.jpg</Key><Size>1234</Size></Contents><Contents><Key>manga/123/0001/0002.jpg</Key><Size>5678</Size></Contents><NextContinuationToken>tok-2</NextContinuationToken></ListBucketResult>"#;
        let (keys, next, truncated) = parse_list_objects_xml(xml).unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(next.as_deref(), Some("tok-2"));
        assert!(truncated);
        let (entries, _, _) = parse_list_objects_with_size_xml(xml).unwrap();
        assert_eq!(entries[0].size, 1234);
        assert_eq!(entries[1].size, 5678);
        let xml_done = r#"<ListBucketResult><IsTruncated>false</IsTruncated><Contents><Key><![CDATA[manga/123/a&b.jpg]]></Key></Contents><NextContinuationToken>ignored</NextContinuationToken></ListBucketResult>"#;
        let (keys_done, next_done, truncated_done) = parse_list_objects_xml(xml_done).unwrap();
        assert_eq!(keys_done, vec!["manga/123/a&b.jpg"]);
        assert!(next_done.is_none());
        assert!(!truncated_done);
    }

    #[test]
    fn builds_and_validates_s3_keys() {
        let c = S3Client::new(
            "https://r2.example",
            "b",
            "k",
            "s",
            "https://cdn.example",
            "auto",
            "manga/",
        );
        assert_eq!(
            c.build_key("12345", 1, "0001", ".jpg", "abcd").unwrap(),
            "manga/12345/0001/abcd_0001.jpg"
        );
        assert!(c.build_key("../evil", 1, "0001", ".jpg", "").is_err());
    }
}
