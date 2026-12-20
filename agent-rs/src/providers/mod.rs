pub mod command;
pub mod ehentai;
pub mod jmcomic;
pub mod nhentai;

use crate::error::AgentError;
use crate::models::Page;
use futures_util::StreamExt;
use reqwest::Response;
use std::path::Path;
use tokio::fs::File;
use tokio::io::AsyncWriteExt;

/// Stream an HTTP image response directly to disk with bounded size (minimal RAM).
pub async fn stream_response_to_file(
    resp: Response,
    destination: &Path,
    max_bytes: u64,
    label: &str,
) -> Result<u64, AgentError> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes {
            return Err(AgentError::job(
                "SIZE_LIMIT",
                format!("{label} 图片超出大小限制"),
                false,
            ));
        }
    }

    let mut file = File::create(destination)
        .await
        .map_err(|e| AgentError::job("FILESYSTEM", format!("创建临时图片文件失败: {e}"), false))?;

    let mut stream = resp.bytes_stream();
    let mut written: u64 = 0;

    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|e| {
            AgentError::job("NETWORK", format!("{label} 图片流读取失败: {e}"), true)
        })?;
        written = written.saturating_add(chunk.len() as u64);
        if written > max_bytes {
            let _ = tokio::fs::remove_file(destination).await;
            return Err(AgentError::job(
                "SIZE_LIMIT",
                format!("{label} 图片超出大小限制"),
                false,
            ));
        }
        file.write_all(&chunk).await.map_err(|e| {
            AgentError::job("FILESYSTEM", format!("写入临时图片失败: {e}"), false)
        })?;
    }

    file.flush()
        .await
        .map_err(|e| AgentError::job("FILESYSTEM", format!("刷新临时图片失败: {e}"), false))?;
    Ok(written)
}

/// Detect image format from magic header bytes and return canonical extension.
pub fn detect_image_ext(path: &Path, max_bytes: u64, max_pixels: u64) -> Result<&'static str, AgentError> {
    let meta = std::fs::metadata(path)
        .map_err(|_| AgentError::job("BAD_IMAGE", "图片文件不存在", false))?;
    if meta.len() == 0 || meta.len() > max_bytes {
        return Err(AgentError::job("SIZE_LIMIT", "图片大小无效或超出限制", false));
    }

    let mut header = [0u8; 32];
    let n = {
        use std::io::Read;
        let mut f = std::fs::File::open(path)
            .map_err(|_| AgentError::job("BAD_IMAGE", "无法读取图片文件", false))?;
        f.read(&mut header)
            .map_err(|_| AgentError::job("BAD_IMAGE", "无法读取图片头", false))?
    };
    let head = &header[..n];

    let ext = if head.len() >= 3 && head[0] == 0xFF && head[1] == 0xD8 && head[2] == 0xFF {
        ".jpg"
    } else if head.len() >= 8 && &head[..8] == b"\x89PNG\r\n\x1a\n" {
        ".png"
    } else if head.len() >= 6 && (&head[..6] == b"GIF87a" || &head[..6] == b"GIF89a") {
        ".gif"
    } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        ".webp"
    } else {
        return Err(AgentError::job("BAD_IMAGE", "不支持或损坏的图片格式", false));
    };

    if max_pixels > 0 {
        let (w, h) = image::ImageReader::open(path)
            .and_then(|r| r.with_guessed_format())
            .map_err(|_| AgentError::job("BAD_IMAGE", "无法识别图片格式", false))?
            .into_dimensions()
            .map_err(|_| AgentError::job("BAD_IMAGE", "无法解析图片尺寸", false))?;
        if (w as u64).saturating_mul(h as u64) > max_pixels || w == 0 || h == 0 {
            return Err(AgentError::job("IMAGE_LIMIT", "图片分辨率超出限制", false));
        }
    }

    Ok(ext)
}

pub enum SourceProvider {
    JmComic(jmcomic::JmProvider),
    NHentai(nhentai::NHentaiProvider),
    EHentai(ehentai::EHentaiProvider),
    Command(command::CommandProvider),
}

impl SourceProvider {
    pub async fn get_pages(&self, chapter_id: &str) -> Result<Vec<Page>, AgentError> {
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
    ) -> Result<usize, AgentError> {
        match self {
            Self::JmComic(p) => p.download(page, destination, max_bytes).await,
            Self::NHentai(p) => p.download(page, destination, max_bytes).await.map(|()| 0),
            Self::EHentai(p) => p.download(page, destination, max_bytes).await.map(|()| 0),
            Self::Command(p) => p.download(page, destination, max_bytes).await.map(|()| 0),
        }
    }
}
