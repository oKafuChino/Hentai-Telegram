use crate::client::MasterClient;
use crate::error::AgentError;
use ht_storage::PresignedPut;
use reqwest::Client;
use std::path::Path;

#[allow(clippy::too_many_arguments)]
pub async fn upload_presigned_s3(
    client: &MasterClient,
    http: &Client,
    task_id: &str,
    lease_token: &str,
    shard_id: Option<&str>,
    file_path: &Path,
    chapter_ordinal: i64,
    page_token: &str,
) -> Result<String, AgentError> {
    let ext = file_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_else(|| ".jpg".to_string());

    let signed = client
        .presign_upload(
            task_id,
            lease_token,
            shard_id,
            chapter_ordinal,
            page_token,
            &ext,
        )
        .await?;
    let put = PresignedPut {
        upload_url: signed.upload_url,
        public_url: signed.public_url,
        headers: signed.headers,
    };

    match ht_storage::upload_presigned_s3(http, &put, file_path).await {
        Ok(url) => Ok(url),
        Err(first_err) => {
            // Re-presign once on failure in case the URL expired.
            if first_err.retryable() {
                let refreshed = client
                    .presign_upload(
                        task_id,
                        lease_token,
                        shard_id,
                        chapter_ordinal,
                        page_token,
                        &ext,
                    )
                    .await?;
                let put2 = PresignedPut {
                    upload_url: refreshed.upload_url,
                    public_url: refreshed.public_url,
                    headers: refreshed.headers,
                };
                ht_storage::upload_presigned_s3(http, &put2, file_path).await
            } else {
                Err(first_err)
            }
        }
    }
}

pub async fn upload_catbox(
    http: &Client,
    upload_url: &str,
    userhash: &str,
    file_path: &Path,
) -> Result<String, AgentError> {
    ht_storage::upload_catbox(http, upload_url, userhash, file_path).await
}
