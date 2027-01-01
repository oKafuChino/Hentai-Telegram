pub mod command;
pub mod ehentai;
pub mod jmcomic;
pub mod nhentai;

pub use ht_media::detect_image_ext;

use futures_util::StreamExt;
use ht_core::{JobError, Manga, Page};
use reqwest::Response;
use std::path::Path;
use tokio::fs::File;
use tokio::io::AsyncWriteExt;

/// DNS resolver that rejects any non-public IP address at connect time (defeats DNS rebinding SSRF).
#[derive(Debug, Default, Clone, Copy)]
pub struct PublicIpResolver;

impl reqwest::dns::Resolve for PublicIpResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?;
            let mut out = Vec::new();
            for addr in addrs {
                if !ht_core::security::is_public_ip(addr.ip()) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("拒绝连接到非公网地址: {}", addr.ip()),
                    )) as Box<dyn std::error::Error + Send + Sync>);
                }
                out.push(addr);
            }
            if out.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("域名无可用解析结果: {host}"),
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            let iter: reqwest::dns::Addrs = Box::new(out.into_iter());
            Ok(iter)
        })
    }
}

/// Stream an HTTP image response directly to disk with bounded size (minimal RAM).
pub async fn stream_response_to_file(
    resp: Response,
    destination: &Path,
    max_bytes: u64,
    label: &str,
) -> Result<u64, JobError> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes {
            return Err(JobError::job(
                "SIZE_LIMIT",
                format!("{label} 图片超出大小限制"),
                false,
            ));
        }
    }

    let raw_file = File::create(destination)
        .await
        .map_err(|e| JobError::job("FILESYSTEM", format!("创建临时图片文件失败: {e}"), false))?;
    let mut file = tokio::io::BufWriter::with_capacity(64 * 1024, raw_file);

    let mut stream = resp.bytes_stream();
    let mut written: u64 = 0;

    while let Some(chunk_res) = stream.next().await {
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(e) => {
                drop(file);
                let _ = tokio::fs::remove_file(destination).await;
                return Err(JobError::job(
                    "NETWORK",
                    format!("{label} 图片流读取失败: {e}"),
                    true,
                ));
            }
        };
        written = written.saturating_add(chunk.len() as u64);
        if written > max_bytes {
            drop(file);
            let _ = tokio::fs::remove_file(destination).await;
            return Err(JobError::job(
                "SIZE_LIMIT",
                format!("{label} 图片超出大小限制"),
                false,
            ));
        }
        if let Err(e) = file.write_all(&chunk).await {
            drop(file);
            let _ = tokio::fs::remove_file(destination).await;
            return Err(JobError::job(
                "FILESYSTEM",
                format!("写入临时图片失败: {e}"),
                false,
            ));
        }
    }

    if let Err(e) = file.flush().await {
        drop(file);
        let _ = tokio::fs::remove_file(destination).await;
        return Err(JobError::job(
            "FILESYSTEM",
            format!("刷新临时图片失败: {e}"),
            false,
        ));
    }
    Ok(written)
}

pub enum SourceProvider {
    JmComic(jmcomic::JmProvider),
    NHentai(nhentai::NHentaiProvider),
    EHentai(ehentai::EHentaiProvider),
    Command(command::CommandProvider),
}

impl SourceProvider {
    pub fn source(&self) -> &'static str {
        match self {
            Self::JmComic(_) => "jmcomic",
            Self::NHentai(_) => "nhentai",
            Self::EHentai(p) => p.source_name(),
            Self::Command(_) => "jmcomic",
        }
    }

    pub async fn get_manga(&self, reference: &str) -> Result<Manga, JobError> {
        match self {
            Self::JmComic(p) => p.get_manga(reference).await,
            Self::NHentai(p) => p.get_manga(reference).await,
            Self::EHentai(p) => p.get_manga(reference).await,
            Self::Command(p) => p.get_manga(reference).await,
        }
    }

    pub async fn get_pages(&self, chapter_id: &str) -> Result<Vec<Page>, JobError> {
        match self {
            Self::JmComic(p) => p.get_pages(chapter_id).await,
            Self::NHentai(p) => p.get_pages(chapter_id).await,
            Self::EHentai(p) => p.get_pages(chapter_id).await,
            Self::Command(p) => p.get_pages(chapter_id).await,
        }
    }

    pub async fn download_page(
        &self,
        page: &Page,
        destination: &Path,
        max_bytes: u64,
    ) -> Result<usize, JobError> {
        match self {
            Self::JmComic(p) => p.download(page, destination, max_bytes).await,
            Self::NHentai(p) => p.download(page, destination, max_bytes).await.map(|()| 0),
            Self::EHentai(p) => p.download(page, destination, max_bytes).await.map(|()| 0),
            Self::Command(p) => p.download(page, destination, max_bytes).await.map(|()| 0),
        }
    }
}
