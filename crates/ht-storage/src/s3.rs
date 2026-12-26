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

    pub fn bucket_name(&self) -> &str {
        &self.bucket_name
    }

    pub fn region_name(&self) -> &str {
        &self.region_name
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
        let clean_id = source_id.trim();
        if clean_id.is_empty()
            || clean_id.contains('/')
            || clean_id.contains('\\')
            || clean_id.contains('*')
            || clean_id.contains('?')
            || clean_id.contains("..")
        {
            return Err(JobError::validation("Invalid source_id for S3 key"));
        }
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
        let encoded_key: String = key
            .split('/')
            .map(encode_s3_segment)
            .collect::<Vec<_>>()
            .join("/");
        format!("{}/{}/{}", self.endpoint_url, self.bucket_name, encoded_key)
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
            req.headers_mut().insert(
                http::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                http::HeaderValue::from_str(v).unwrap(),
            );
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
            .map_err(|e| JobError::job("S3_ERROR", format!("连接存储桶失败: {e}"), true))?;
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
        let url = self.object_url(object_key);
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
            let text = resp.text().await.unwrap_or_default();
            return Err(JobError::job(
                "S3_ERROR",
                format!(
                    "上传数据至存储桶失败 HTTP {status}: {}",
                    text.chars().take(200).collect::<String>()
                ),
                true,
            ));
        }
        Ok(format!(
            "{}/{}",
            self.public_base_url(),
            object_key.trim_start_matches('/')
        ))
    }

    pub async fn upload_file(
        &self,
        local_path: &Path,
        object_key: Option<&str>,
    ) -> Result<String, JobError> {
        let meta = tokio::fs::symlink_metadata(local_path).await.map_err(|_| {
            JobError::job(
                "S3_ERROR",
                format!("文件不存在: {}", local_path.display()),
                false,
            )
        })?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(JobError::job(
                "S3_ERROR",
                format!("拒绝上传非法文件: {}", local_path.display()),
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
            Some(k) if !k.trim().is_empty() => k.to_string(),
            _ => {
                let name = local_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("file.jpg");
                format!(
                    "{}{}_{}",
                    self.key_prefix,
                    &Uuid::new_v4().simple().to_string()[..16],
                    name
                )
            }
        };
        let bytes = tokio::fs::read(local_path)
            .await
            .map_err(|e| JobError::job("FILESYSTEM", format!("读取待上传文件失败: {e}"), false))?;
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

    pub async fn download_json(&self, object_key: &str) -> Result<Option<Value>, JobError> {
        let url = self.object_url(object_key);
        let signed = self.sign_request("GET", &url, &[], &[])?;
        let resp = self
            .http
            .get(&url)
            .headers(signed)
            .send()
            .await
            .map_err(|e| JobError::job("S3_ERROR", format!("从存储桶读取备份失败: {e}"), true))?;
        if resp.status().as_u16() == 404 {
            return Ok(None);
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            if text.contains("NoSuchKey") || text.contains("NotFound") {
                return Ok(None);
            }
            return Err(JobError::job(
                "S3_ERROR",
                format!("从存储桶读取备份失败 HTTP {status}"),
                true,
            ));
        }

        let mut buf = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk
                .map_err(|e| JobError::job("S3_ERROR", format!("读取备份流失败: {e}"), true))?;
            if buf.len() + bytes.len() > MAX_BACKUP_BYTES {
                return Err(JobError::job(
                    "S3_ERROR",
                    "R2 备份文件体积超出上限 (64 MiB)",
                    false,
                ));
            }
            buf.extend_from_slice(&bytes);
        }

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
        let normalized_ext = if ext.starts_with('.') {
            ext.to_ascii_lowercase()
        } else {
            format!(".{}", ext.to_ascii_lowercase())
        };
        let content_type = content_type_for_ext(&normalized_ext);
        let ttl = expires_in.clamp(60, 3600);
        let url = self.object_url(object_key);

        let identity = self.credentials().into();
        let mut settings = SigningSettings::default();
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
            public_url: format!(
                "{}/{}",
                self.public_base_url(),
                object_key.trim_start_matches('/')
            ),
            object_key: object_key.to_string(),
            headers,
            expires_in: ttl,
        })
    }

    pub async fn delete_manga_objects(&self, source_id: &str) -> Result<usize, JobError> {
        if !self.is_configured() {
            return Ok(0);
        }
        let clean_id = source_id.trim();
        if clean_id.is_empty()
            || clean_id.contains('/')
            || clean_id.contains('\\')
            || clean_id.contains('*')
            || clean_id.contains('?')
            || clean_id.contains("..")
        {
            return Ok(0);
        }

        let prefixes = [
            format!("{}{clean_id}/", self.key_prefix),
            format!("manga_{clean_id}/"),
        ];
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
                let resp = match self.http.get(&url).headers(signed).send().await {
                    Ok(r) => r,
                    Err(e) => {
                        warn!(prefix = %prefix, error = %e, "delete_manga_objects_list_failed");
                        break;
                    }
                };
                if !resp.status().is_success() {
                    warn!(prefix = %prefix, status = %resp.status(), "delete_manga_objects_list_status");
                    break;
                }
                let xml = resp.text().await.unwrap_or_default();
                let (keys, next_token) = parse_list_objects_xml(&xml);
                for chunk in keys.chunks(1000) {
                    match self.delete_batch(chunk).await {
                        Ok(n) => deleted_total += n,
                        Err(e) => {
                            warn!(prefix = %prefix, error = %e, "delete_manga_objects_batch_failed");
                        }
                    }
                }
                match next_token {
                    Some(t) if !t.is_empty() && seen_tokens.insert(t.clone()) => {
                        continuation = Some(t);
                    }
                    _ => break,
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
        let resp_xml = resp.text().await.unwrap_or_default();
        if resp_xml.contains("<Error>") {
            warn!(
                bucket = %self.bucket_name,
                requested = keys.len(),
                "s3_delete_batch_partial_errors"
            );
        }
        Ok(count_deleted_tags(&resp_xml))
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

pub(crate) fn parse_list_objects_xml(xml: &str) -> (Vec<String>, Option<String>) {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut keys = Vec::new();
    let mut next_token = None;
    let mut in_contents = false;
    let mut current_tag = String::new();
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_string();
                if name == "Contents" {
                    in_contents = true;
                }
                current_tag = name;
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_string();
                if name == "Contents" {
                    in_contents = false;
                }
                current_tag.clear();
            }
            Ok(Event::Text(e)) => {
                let text = e.unescape().unwrap_or_default().to_string();
                if in_contents && current_tag == "Key" && !text.is_empty() {
                    keys.push(text);
                } else if current_tag == "NextContinuationToken" && !text.is_empty() {
                    next_token = Some(text);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    (keys, next_token)
}

fn count_deleted_tags(xml: &str) -> usize {
    let mut reader = Reader::from_str(xml);
    let mut count = 0usize;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.local_name().as_ref() == b"Deleted" => count += 1,
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_list_objects_v2_xml() {
        let xml = r#"<ListBucketResult><Contents><Key>manga/123/0001/0001.jpg</Key></Contents><Contents><Key>manga/123/0001/0002.jpg</Key></Contents><NextContinuationToken>tok-2</NextContinuationToken></ListBucketResult>"#;
        let (keys, next) = parse_list_objects_xml(xml);
        assert_eq!(keys.len(), 2);
        assert_eq!(next.as_deref(), Some("tok-2"));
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
