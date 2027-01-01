//! Pure-Rust single-page image validation, descrambling hook, optimization, and tall-strip slicing.

use ht_core::{ImagePolicy, JobError};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{
    DynamicImage, ExtendedColorType, GenericImageView, ImageBuffer, ImageReader, Rgb, Rgba,
};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Once;
use tracing::{info, warn};

const MAX_TELEGRAPH_IMAGE_BYTES: u64 = 4_500_000;
const MIN_TAIL_SLICE_HEIGHT: u32 = 300;
const GRAYSCALE_SAMPLE_GRID: u32 = 32;

static WEBP_FALLBACK_WARN: Once = Once::new();

pub fn warn_webp_fallback_once() {
    WEBP_FALLBACK_WARN.call_once(|| {
        warn!("IMAGE_FORMAT=WEBP in pure-Rust build falls back to lossy JPEG encoding");
    });
}

/// Lightweight magic-byte header sniff (reads at most 16 bytes, zero decoding).
pub fn sniff_image_magic(path: &Path) -> Result<&'static str, JobError> {
    let mut header = [0u8; 16];
    let n = {
        let mut f =
            File::open(path).map_err(|_| JobError::job("BAD_IMAGE", "无法读取图片文件", false))?;
        f.read(&mut header)
            .map_err(|_| JobError::job("BAD_IMAGE", "无法读取图片头", false))?
    };
    let head = &header[..n];
    if head.len() >= 3 && head[0] == 0xFF && head[1] == 0xD8 && head[2] == 0xFF {
        Ok(".jpg")
    } else if head.len() >= 8 && &head[..8] == b"\x89PNG\r\n\x1a\n" {
        Ok(".png")
    } else if head.len() >= 6 && (&head[..6] == b"GIF87a" || &head[..6] == b"GIF89a") {
        Ok(".gif")
    } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        Ok(".webp")
    } else {
        Err(JobError::job("BAD_IMAGE", "不支持或损坏的图片格式", false))
    }
}

/// Detect image format from magic header bytes and return canonical extension.
pub fn detect_image_ext(
    path: &Path,
    max_bytes: u64,
    max_pixels: u64,
) -> Result<&'static str, JobError> {
    let meta =
        fs::metadata(path).map_err(|_| JobError::job("BAD_IMAGE", "图片文件不存在", false))?;
    if meta.len() == 0 || meta.len() > max_bytes {
        return Err(JobError::job("SIZE_LIMIT", "图片大小无效或超出限制", false));
    }

    let ext = sniff_image_magic(path)?;

    if max_pixels > 0 {
        let (w, h) = read_dimensions_by_content_bounded(path, max_pixels)?;
        if (w as u64).saturating_mul(h as u64) > max_pixels || w == 0 || h == 0 {
            return Err(JobError::job("IMAGE_LIMIT", "图片分辨率超出限制", false));
        }
    }

    Ok(ext)
}

pub fn compute_slice_ranges(total_height: u32, max_slice_height: u32) -> Vec<(u32, u32)> {
    if max_slice_height == 0 || total_height <= max_slice_height {
        return vec![(0, total_height)];
    }
    let mut ranges = Vec::new();
    let mut y = 0u32;
    while y < total_height {
        let remaining = total_height - y;
        if remaining <= max_slice_height {
            if remaining < MIN_TAIL_SLICE_HEIGHT && !ranges.is_empty() {
                if let Some((_, prev_h)) = ranges.last_mut() {
                    *prev_h += remaining;
                }
            } else {
                ranges.push((y, remaining));
            }
            break;
        }
        ranges.push((y, max_slice_height));
        y += max_slice_height;
    }
    ranges
}

pub fn is_grayscale(img: &DynamicImage, threshold: f32) -> bool {
    if matches!(
        img,
        DynamicImage::ImageLuma8(_) | DynamicImage::ImageLuma16(_)
    ) {
        return true;
    }
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return false;
    }
    let step_x = (w / GRAYSCALE_SAMPLE_GRID).max(1);
    let step_y = (h / GRAYSCALE_SAMPLE_GRID).max(1);
    let mut sum_rg = 0u64;
    let mut sum_gb = 0u64;
    let mut samples = 0u64;

    if let Some(rgb) = img.as_rgb8() {
        let raw = rgb.as_raw();
        let stride = w as usize * 3;
        let mut y = 0u32;
        while y < h {
            let row = y as usize * stride;
            let mut x = 0u32;
            while x < w {
                let idx = row + x as usize * 3;
                let (r, g, b) = (raw[idx] as i32, raw[idx + 1] as i32, raw[idx + 2] as i32);
                sum_rg += (r - g).unsigned_abs() as u64;
                sum_gb += (g - b).unsigned_abs() as u64;
                samples += 1;
                x += step_x;
            }
            y += step_y;
        }
    } else if let Some(rgba) = img.as_rgba8() {
        let raw = rgba.as_raw();
        let stride = w as usize * 4;
        let mut y = 0u32;
        while y < h {
            let row = y as usize * stride;
            let mut x = 0u32;
            while x < w {
                let idx = row + x as usize * 4;
                let (r, g, b) = (raw[idx] as i32, raw[idx + 1] as i32, raw[idx + 2] as i32);
                sum_rg += (r - g).unsigned_abs() as u64;
                sum_gb += (g - b).unsigned_abs() as u64;
                samples += 1;
                x += step_x;
            }
            y += step_y;
        }
    } else {
        let mut y = 0u32;
        while y < h {
            let mut x = 0u32;
            while x < w {
                let p = img.get_pixel(x, y);
                let (r, g, b) = (p[0] as i32, p[1] as i32, p[2] as i32);
                sum_rg += (r - g).unsigned_abs() as u64;
                sum_gb += (g - b).unsigned_abs() as u64;
                samples += 1;
                x += step_x;
            }
            y += step_y;
        }
    }

    if samples == 0 {
        return false;
    }
    let avg = ((sum_rg as f64 / samples as f64) + (sum_gb as f64 / samples as f64)) / 2.0;
    (avg as f32) < threshold
}

fn flatten_alpha_if_needed(img: DynamicImage) -> DynamicImage {
    match img {
        DynamicImage::ImageRgba8(rgba) => {
            let w = rgba.width();
            let h = rgba.height();
            let src = rgba.as_raw();
            let (pixels, _) = src.as_chunks::<4>();
            let has_alpha = pixels.iter().any(|p| p[3] < 255);
            let mut dst = Vec::with_capacity((w as usize) * (h as usize) * 3);
            if !has_alpha {
                for p in pixels {
                    dst.extend_from_slice(&[p[0], p[1], p[2]]);
                }
            } else {
                for p in pixels {
                    let alpha = p[3] as u16;
                    let inv = 255 - alpha;
                    dst.push(((p[0] as u16 * alpha + 255 * inv) / 255) as u8);
                    dst.push(((p[1] as u16 * alpha + 255 * inv) / 255) as u8);
                    dst.push(((p[2] as u16 * alpha + 255 * inv) / 255) as u8);
                }
            }
            if let Some(rgb) = ImageBuffer::from_raw(w, h, dst) {
                DynamicImage::ImageRgb8(rgb)
            } else {
                DynamicImage::ImageRgba8(rgba)
            }
        }
        DynamicImage::ImageLumaA8(la) => {
            DynamicImage::ImageLuma8(ImageBuffer::from_fn(la.width(), la.height(), |x, y| {
                let p = la.get_pixel(x, y);
                let alpha = p[1] as u16;
                let inv = 255 - alpha;
                image::Luma([((p[0] as u16 * alpha + 255 * inv) / 255) as u8])
            }))
        }
        DynamicImage::ImageRgba16(rgba) => {
            DynamicImage::ImageRgb8(ImageBuffer::from_fn(rgba.width(), rgba.height(), |x, y| {
                let Rgba([r, g, b, a]) = *rgba.get_pixel(x, y);
                let alpha = a as u64;
                let inv = 65535 - alpha;
                let ch = |c: u16| (((c as u64 * alpha + 65535 * inv) / 65535) >> 8) as u8;
                Rgb([ch(r), ch(g), ch(b)])
            }))
        }
        DynamicImage::ImageLumaA16(la) => {
            DynamicImage::ImageLuma8(ImageBuffer::from_fn(la.width(), la.height(), |x, y| {
                let p = la.get_pixel(x, y);
                let alpha = p[1] as u64;
                let inv = 65535 - alpha;
                image::Luma([(((p[0] as u64 * alpha + 65535 * inv) / 65535) >> 8) as u8])
            }))
        }
        other => other,
    }
}

fn encode_jpeg_to_vec(
    img: &DynamicImage,
    grayscale: bool,
    quality: u8,
    buf: &mut Vec<u8>,
) -> Result<u64, String> {
    buf.clear();
    let mut encoder = JpegEncoder::new_with_quality(&mut *buf, quality);
    if grayscale {
        let gray_owned;
        let gray_ref = match img.as_luma8() {
            Some(g) => g,
            None => {
                gray_owned = img.to_luma8();
                &gray_owned
            }
        };
        encoder
            .encode(
                gray_ref.as_raw(),
                gray_ref.width(),
                gray_ref.height(),
                ExtendedColorType::L8,
            )
            .map_err(|e| format!("jpeg encode failed: {e}"))?;
    } else {
        let rgb_owned;
        let rgb_ref = match img.as_rgb8() {
            Some(r) => r,
            None => {
                rgb_owned = img.to_rgb8();
                &rgb_owned
            }
        };
        encoder
            .encode(
                rgb_ref.as_raw(),
                rgb_ref.width(),
                rgb_ref.height(),
                ExtendedColorType::Rgb8,
            )
            .map_err(|e| format!("jpeg encode failed: {e}"))?;
    }
    Ok(buf.len() as u64)
}

#[cfg(feature = "webp-lossy")]
fn encode_webp_to_mem(img: &DynamicImage, quality: u8) -> Result<webp::WebPMemory, String> {
    if img.width() > 16_383 || img.height() > 16_383 {
        return Err("image dimensions exceed libwebp limit (16383px)".to_string());
    }
    let rgb_owned;
    let rgb_ref = match img.as_rgb8() {
        Some(r) => r,
        None => {
            rgb_owned = img.to_rgb8();
            &rgb_owned
        }
    };
    let encoder = webp::Encoder::from_rgb(rgb_ref.as_raw(), rgb_ref.width(), rgb_ref.height());
    encoder
        .encode_simple(false, quality as f32)
        .map_err(|e| format!("webp encode failed: {e:?}"))
}

#[cfg(not(feature = "webp-lossy"))]
fn encode_webp_to_mem(_img: &DynamicImage, _quality: u8) -> Result<Vec<u8>, String> {
    Err("webp-lossy feature not enabled".to_string())
}

fn encode_bounded_image(
    img: &DynamicImage,
    grayscale: bool,
    base_q: u8,
    want_webp: bool,
    dest: &Path,
) -> Result<u64, String> {
    let mut jpeg_buf = Vec::new();
    #[cfg(feature = "webp-lossy")]
    let mut webp_buf: Option<webp::WebPMemory> = None;
    #[cfg(not(feature = "webp-lossy"))]
    let mut webp_buf: Option<Vec<u8>> = None;

    let mut encode_once = |target: &DynamicImage, q: u8| -> Result<u64, String> {
        if want_webp {
            let mem = encode_webp_to_mem(target, q)?;
            let len = mem.len() as u64;
            webp_buf = Some(mem);
            Ok(len)
        } else {
            encode_jpeg_to_vec(target, grayscale, q, &mut jpeg_buf)
        }
    };

    let mut q = base_q.clamp(40, 95);
    let mut size = encode_once(img, q)?;
    while size > MAX_TELEGRAPH_IMAGE_BYTES && q > 40 {
        q = q.saturating_sub(10).max(40);
        size = encode_once(img, q)?;
    }
    let mut resized_opt: Option<DynamicImage> = None;
    if size > MAX_TELEGRAPH_IMAGE_BYTES {
        let mut cur_w = img.width();
        let mut cur_h = img.height();
        for _ in 0..8 {
            if size <= MAX_TELEGRAPH_IMAGE_BYTES || cur_w.min(cur_h) <= 400 {
                break;
            }
            // Preserve aspect ratio using a single uniform scale factor while keeping Luma8 when grayscale.
            let min_scale = 400.0 / (cur_w.min(cur_h) as f64);
            let scale = 0.85_f64.max(min_scale);
            let nw = ((cur_w as f64) * scale).round().max(1.0) as u32;
            let nh = ((cur_h as f64) * scale).round().max(1.0) as u32;
            if nw >= cur_w && nh >= cur_h {
                break;
            }
            let src = resized_opt.as_ref().unwrap_or(img);
            let next = src.resize_exact(nw, nh, FilterType::Triangle);
            cur_w = next.width();
            cur_h = next.height();
            size = encode_once(&next, q)?;
            resized_opt = Some(next);
        }
    }
    if size > MAX_TELEGRAPH_IMAGE_BYTES {
        warn!(
            bytes = size,
            limit = MAX_TELEGRAPH_IMAGE_BYTES,
            format = if want_webp { "WEBP" } else { "JPEG" },
            "encoded_image_still_exceeds_telegraph_target"
        );
    }
    let mut file = File::create(dest).map_err(|e| format!("create temp failed: {e}"))?;
    if want_webp {
        let mem = webp_buf.ok_or_else(|| "webp buffer missing".to_string())?;
        file.write_all(&mem)
            .map_err(|e| format!("webp write failed: {e}"))?;
    } else {
        file.write_all(&jpeg_buf)
            .map_err(|e| format!("jpeg write failed: {e}"))?;
    }
    file.flush().map_err(|e| format!("flush failed: {e}"))?;
    Ok(size)
}

fn make_image_limits(max_pixels: u64) -> image::Limits {
    let mut limits = image::Limits::default();
    let max_alloc = if max_pixels > 0 {
        max_pixels
            .saturating_mul(8)
            .clamp(64 * 1024 * 1024, 512 * 1024 * 1024)
    } else {
        512 * 1024 * 1024
    };
    limits.max_alloc = Some(max_alloc);
    limits.max_image_width = Some(32_768);
    limits.max_image_height = Some(65_536);
    limits
}

fn open_image_by_content(path: &Path, max_pixels: u64) -> Result<DynamicImage, JobError> {
    let mut reader = ImageReader::open(path)
        .map_err(|e| JobError::job("BAD_IMAGE", format!("打开图片失败: {e}"), false))?
        .with_guessed_format()
        .map_err(|e| JobError::job("BAD_IMAGE", format!("识别图片格式失败: {e}"), false))?;
    reader.limits(make_image_limits(max_pixels));
    reader
        .decode()
        .map_err(|e| JobError::job("BAD_IMAGE", format!("解码图片失败: {e}"), false))
}

fn read_dimensions_by_content_bounded(path: &Path, max_pixels: u64) -> Result<(u32, u32), JobError> {
    let mut reader = ImageReader::open(path)
        .map_err(|e| JobError::job("BAD_IMAGE", format!("打开图片失败: {e}"), false))?
        .with_guessed_format()
        .map_err(|e| JobError::job("BAD_IMAGE", format!("识别图片格式失败: {e}"), false))?;
    reader.limits(make_image_limits(max_pixels));
    reader
        .into_dimensions()
        .map_err(|e| JobError::job("BAD_IMAGE", format!("解析图片尺寸失败: {e}"), false))
}

pub fn optimize_and_slice_page(
    input_path: &Path,
    output_dir: &Path,
    stem: &str,
    policy: &ImagePolicy,
    is_cover: bool,
    descramble_segments: usize,
    descramble_fn: Option<fn(DynamicImage, usize) -> DynamicImage>,
) -> Result<Vec<PathBuf>, JobError> {
    let sniffed_ext = sniff_image_magic(input_path).ok();
    let orig_ext = sniffed_ext
        .map(str::to_string)
        .or_else(|| {
            input_path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| format!(".{}", s.to_ascii_lowercase()))
        })
        .unwrap_or_else(|| ".jpg".to_string());

    let requested_webp = policy.image_format.eq_ignore_ascii_case("WEBP");
    let cover_force_jpeg = is_cover && policy.telegraph_cover_jpeg;
    let want_webp = requested_webp && !cover_force_jpeg && cfg!(feature = "webp-lossy");
    if requested_webp && !cover_force_jpeg && !cfg!(feature = "webp-lossy") {
        warn_webp_fallback_once();
    }

    if orig_ext == ".gif" && descramble_segments == 0 {
        let (gw, gh) = read_dimensions_by_content_bounded(input_path, policy.max_pixels)?;
        if gw == 0
            || gh == 0
            || (policy.max_pixels > 0 && (gw as u64).saturating_mul(gh as u64) > policy.max_pixels)
        {
            return Err(JobError::job("IMAGE_LIMIT", "图片分辨率超出限制", false));
        }
        let out = output_dir.join(format!("{stem}.gif"));
        if out != input_path {
            fs::rename(input_path, &out)
                .map_err(|e| JobError::job("FILESYSTEM", format!("移动动图失败: {e}"), false))?;
        }
        return Ok(vec![out]);
    }

    let orig_size = fs::metadata(input_path).map(|m| m.len()).unwrap_or(0);
    if !policy.image_optimize_enabled
        && descramble_segments == 0
        && !(cover_force_jpeg && orig_ext == ".webp")
    {
        return Ok(vec![input_path.to_path_buf()]);
    }

    let same_format = if want_webp {
        orig_ext == ".webp"
    } else {
        matches!(orig_ext.as_str(), ".jpg" | ".jpeg")
    };
    let (w0, h0) = read_dimensions_by_content_bounded(input_path, policy.max_pixels)?;
    if w0 == 0
        || h0 == 0
        || (policy.max_pixels > 0 && (w0 as u64).saturating_mul(h0 as u64) > policy.max_pixels)
    {
        return Err(JobError::job("IMAGE_LIMIT", "图片分辨率超出限制", false));
    }

    if policy.image_optimize_enabled
        && descramble_segments == 0
        && policy.image_min_compress_bytes > 0
        && orig_size < policy.image_min_compress_bytes
        && same_format
    {
        let strip_threshold = if policy.max_slice_height > 0 {
            policy.max_slice_height.max(4000)
        } else {
            8000
        };
        let ratio0 = h0 as f64 / w0.max(1) as f64;
        let needs_slice = (policy.max_slice_height > 0 && h0 > strip_threshold && ratio0 > 3.5)
            || (w0 + h0 > 9500)
            || (ratio0 > 18.0);
        if !needs_slice {
            return Ok(vec![input_path.to_path_buf()]);
        }
    }

    let mut img = open_image_by_content(input_path, policy.max_pixels)?;
    // Flatten alpha onto white BEFORE descrambling so transparent areas don't turn black.
    img = flatten_alpha_if_needed(img);
    if descramble_segments > 0 {
        if let Some(f) = descramble_fn {
            img = f(img, descramble_segments);
        }
    }
    let grayscale = is_grayscale(&img, policy.grayscale_threshold);
    let (target_w, target_q) = if !policy.image_optimize_enabled {
        (0, 92)
    } else if grayscale {
        (policy.max_width_bw, policy.quality_bw)
    } else {
        (policy.max_width_color, policy.quality_color)
    };

    // Convert grayscale to Luma8 BEFORE resizing to cut resize CPU and RAM by 3x.
    if grayscale && img.as_luma8().is_none() {
        img = DynamicImage::ImageLuma8(img.to_luma8());
    } else if !grayscale && img.as_rgb8().is_none() {
        img = DynamicImage::ImageRgb8(img.to_rgb8());
    }

    if target_w > 0 && img.width() > target_w {
        let new_h = ((img.height() as f64) * (target_w as f64 / img.width() as f64))
            .round()
            .max(1.0) as u32;
        img = img.resize_exact(target_w, new_h, FilterType::Triangle);
    }

    let (w, h) = img.dimensions();
    let ratio = h as f64 / w.max(1) as f64;
    let strip_threshold = if policy.max_slice_height > 0 {
        policy.max_slice_height.max(4000)
    } else {
        8000
    };
    let should_slice = policy.image_optimize_enabled
        && ((policy.max_slice_height > 0 && h > strip_threshold && ratio > 3.5)
            || (w + h > 9500)
            || (ratio > 18.0));

    let ranges = if should_slice {
        let base_h = if policy.max_slice_height > 0 {
            policy.max_slice_height
        } else {
            2400
        };
        let eff_h = base_h
            .max(800)
            .min(w.saturating_mul(15).max(800))
            .min(9000u32.saturating_sub(w).max(800));
        compute_slice_ranges(h, eff_h)
    } else {
        vec![(0, h)]
    };

    let mut outputs = Vec::with_capacity(ranges.len());
    let mut total_out_bytes: u64 = 0;
    let mut used_any_webp = false;
    for (idx, (y, slice_h)) in ranges.iter().enumerate() {
        let eff_want_webp = want_webp && w <= 16_383 && *slice_h <= 16_383;
        used_any_webp |= eff_want_webp;
        let slice_ext = if eff_want_webp { ".webp" } else { ".jpg" };
        let part_name = if ranges.len() == 1 {
            format!("{stem}{slice_ext}")
        } else {
            format!("{stem}_{:02}{slice_ext}", idx + 1)
        };
        let dest = output_dir.join(part_name);
        let tmp = output_dir.join(format!("{stem}_tmp_{idx}{slice_ext}"));
        let out_bytes = if ranges.len() == 1 {
            encode_bounded_image(&img, grayscale, target_q, eff_want_webp, &tmp)
        } else {
            let slice_img = img.crop_imm(0, *y, w, *slice_h);
            encode_bounded_image(&slice_img, grayscale, target_q, eff_want_webp, &tmp)
        }
        .map_err(|e| {
            let _ = fs::remove_file(&tmp);
            for prev in &outputs {
                let _ = fs::remove_file(prev);
            }
            JobError::job("BAD_IMAGE", format!("图片编码失败: {e}"), false)
        })?;
        total_out_bytes = total_out_bytes.saturating_add(out_bytes);
        if let Err(e) = fs::rename(&tmp, &dest) {
            let _ = fs::remove_file(&tmp);
            for prev in &outputs {
                let _ = fs::remove_file(prev);
            }
            return Err(JobError::job(
                "FILESYSTEM",
                format!("保存优化图片失败: {e}"),
                false,
            ));
        }
        outputs.push(dest);
    }

    let saved_pct = if orig_size > 0 {
        (1.0 - (total_out_bytes as f64 / orig_size as f64)) * 100.0
    } else {
        0.0
    };
    info!(
        file = %input_path.file_name().and_then(|n| n.to_str()).unwrap_or(""),
        format = if used_any_webp { "WEBP" } else { "JPEG" },
        mode = if grayscale { "BW" } else { "Color" },
        slices = outputs.len(),
        orig_kb = orig_size / 1024,
        out_kb = total_out_bytes / 1024,
        saved_pct = format!("{saved_pct:.1}"),
        "image_optimized"
    );

    if outputs.len() == 1 && !outputs.iter().any(|p| p == input_path) {
        let _ = fs::remove_file(input_path);
    }
    Ok(outputs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slices_tall_image_and_merges_short_tail() {
        assert_eq!(
            compute_slice_ranges(5000, 2400),
            vec![(0, 2400), (2400, 2600)]
        );
        assert_eq!(
            compute_slice_ranges(5200, 2400),
            vec![(0, 2400), (2400, 2400), (4800, 400)]
        );
    }

    #[test]
    fn detects_grayscale() {
        let bw = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(64, 64, Rgb([128, 128, 128])));
        assert!(is_grayscale(&bw, 3.5));
        let color = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(64, 64, Rgb([220, 40, 40])));
        assert!(!is_grayscale(&color, 3.5));
    }

    #[cfg(feature = "webp-lossy")]
    #[test]
    fn encodes_lossy_webp() {
        let img = DynamicImage::ImageRgb8(ImageBuffer::from_fn(256, 256, |x, y| {
            Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8])
        }));
        let tmp = std::env::temp_dir().join("ht_media_test_lossy.webp");
        let sz = encode_bounded_image(&img, false, 75, true, &tmp).expect("webp encode");
        assert!(sz > 0);
        let head = fs::read(&tmp).unwrap();
        assert!(head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP");
        let _ = fs::remove_file(&tmp);
    }
}
