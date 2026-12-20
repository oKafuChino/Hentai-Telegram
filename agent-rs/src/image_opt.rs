//! Low-memory, low-CPU single-page image descrambler, optimizer, and tall-strip slicer.
//! Processes one image at a time and drops buffers immediately after encoding.

use crate::error::AgentError;
use crate::models::ImagePolicy;
use crate::providers::jmcomic::descramble_dynamic_image;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ExtendedColorType, GenericImageView, ImageBuffer, ImageReader, Rgb, Rgba};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

const MAX_TELEGRAPH_IMAGE_BYTES: u64 = 4_500_000;
const MIN_TAIL_SLICE_HEIGHT: u32 = 300;
const GRAYSCALE_SAMPLE_GRID: u32 = 32;

/// Compute slice `(y, height)` windows for a tall image, merging a short tail (<300px).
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

/// Fast strided grayscale check (zero allocation, no full-frame resize).
pub fn is_grayscale(img: &DynamicImage, threshold: f32) -> bool {
    if matches!(img, DynamicImage::ImageLuma8(_) | DynamicImage::ImageLuma16(_)) {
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
                let r = raw[idx] as i32;
                let g = raw[idx + 1] as i32;
                let b = raw[idx + 2] as i32;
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
                let r = raw[idx] as i32;
                let g = raw[idx + 1] as i32;
                let b = raw[idx + 2] as i32;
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
                let r = p[0] as i32;
                let g = p[1] as i32;
                let b = p[2] as i32;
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
    if !img.color().has_alpha() {
        return img;
    }
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut rgb: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::new(w, h);
    for (x, y, px) in rgba.enumerate_pixels() {
        let Rgba([r, g, b, a]) = *px;
        if a == 255 {
            rgb.put_pixel(x, y, Rgb([r, g, b]));
        } else if a == 0 {
            rgb.put_pixel(x, y, Rgb([255, 255, 255]));
        } else {
            let alpha = a as u16;
            let inv = 255 - alpha;
            let out_r = ((r as u16 * alpha + 255 * inv) / 255) as u8;
            let out_g = ((g as u16 * alpha + 255 * inv) / 255) as u8;
            let out_b = ((b as u16 * alpha + 255 * inv) / 255) as u8;
            rgb.put_pixel(x, y, Rgb([out_r, out_g, out_b]));
        }
    }
    DynamicImage::ImageRgb8(rgb)
}

fn encode_jpeg(img: &DynamicImage, grayscale: bool, quality: u8, dest: &Path) -> Result<u64, String> {
    let file = File::create(dest).map_err(|e| format!("create jpeg failed: {e}"))?;
    let mut writer = BufWriter::new(file);
    let (w, h) = img.dimensions();
    let mut encoder = JpegEncoder::new_with_quality(&mut writer, quality);
    if grayscale {
        if let Some(gray) = img.as_luma8() {
            encoder
                .encode(gray.as_raw(), w, h, ExtendedColorType::L8)
                .map_err(|e| format!("jpeg encode failed: {e}"))?;
        } else {
            let gray = img.to_luma8();
            encoder
                .encode(gray.as_raw(), w, h, ExtendedColorType::L8)
                .map_err(|e| format!("jpeg encode failed: {e}"))?;
        }
    } else if let Some(rgb) = img.as_rgb8() {
        encoder
            .encode(rgb.as_raw(), w, h, ExtendedColorType::Rgb8)
            .map_err(|e| format!("jpeg encode failed: {e}"))?;
    } else {
        let rgb = img.to_rgb8();
        encoder
            .encode(rgb.as_raw(), w, h, ExtendedColorType::Rgb8)
            .map_err(|e| format!("jpeg encode failed: {e}"))?;
    }
    writer.flush().map_err(|e| format!("flush jpeg failed: {e}"))?;
    drop(writer);
    fs::metadata(dest)
        .map(|m| m.len())
        .map_err(|e| format!("stat jpeg failed: {e}"))
}

#[cfg(feature = "webp-lossy")]
fn encode_webp_lossy(img: &DynamicImage, quality: u8, dest: &Path) -> Result<u64, String> {
    let rgb = img.to_rgb8();
    let (w, h) = rgb.dimensions();
    let encoded = webp::Encoder::from_rgb(rgb.as_raw(), w, h).encode(quality as f32);
    fs::write(dest, &*encoded).map_err(|e| format!("write webp failed: {e}"))?;
    Ok(encoded.len() as u64)
}

fn encode_bounded(
    img: &DynamicImage,
    grayscale: bool,
    target_format: &str,
    target_q: u8,
    dest: &Path,
) -> Result<(u64, &'static str), String> {
    let mut quality = target_q.clamp(50, 95);

    #[cfg(feature = "webp-lossy")]
    let use_webp = target_format.eq_ignore_ascii_case("WEBP");
    #[cfg(not(feature = "webp-lossy"))]
    let use_webp = {
        let _ = target_format;
        false
    };

    let ext = if use_webp { ".webp" } else { ".jpg" };

    let encode_once = |im: &DynamicImage, q: u8| -> Result<u64, String> {
        #[cfg(feature = "webp-lossy")]
        if use_webp {
            return encode_webp_lossy(im, q, dest);
        }
        encode_jpeg(im, grayscale, q, dest)
    };

    // Fast path: zero clone of pixel buffer.
    let mut size = encode_once(img, quality)?;
    while size > MAX_TELEGRAPH_IMAGE_BYTES && quality > 55 {
        quality = quality.saturating_sub(10).max(55);
        size = encode_once(img, quality)?;
    }

    if size > MAX_TELEGRAPH_IMAGE_BYTES && img.width().min(img.height()) > 400 {
        let mut work = img.resize(
            ((img.width() as f32 * 0.85).round() as u32).max(400),
            ((img.height() as f32 * 0.85).round() as u32).max(400),
            FilterType::Triangle,
        );
        size = encode_once(&work, quality)?;
        while size > MAX_TELEGRAPH_IMAGE_BYTES && work.width().min(work.height()) > 400 {
            let new_w = ((work.width() as f32 * 0.85).round() as u32).max(400);
            let new_h = ((work.height() as f32 * 0.85).round() as u32).max(400);
            if (new_w, new_h) == work.dimensions() {
                break;
            }
            work = work.resize(new_w, new_h, FilterType::Triangle);
            size = encode_once(&work, quality)?;
        }
    }
    Ok((size, ext))
}

fn open_image_by_content(path: &Path) -> Result<DynamicImage, AgentError> {
    ImageReader::open(path)
        .and_then(|r| r.with_guessed_format())
        .map_err(|_| AgentError::job("BAD_IMAGE", "无法识别图片格式", false))?
        .decode()
        .map_err(|_| AgentError::job("BAD_IMAGE", "无法解码图片", false))
}

fn read_dimensions_by_content(path: &Path) -> Result<(u32, u32), AgentError> {
    ImageReader::open(path)
        .and_then(|r| r.with_guessed_format())
        .map_err(|_| AgentError::job("BAD_IMAGE", "无法识别图片格式", false))?
        .into_dimensions()
        .map_err(|_| AgentError::job("BAD_IMAGE", "无法解析图片尺寸", false))
}

/// Descramble (if `descramble_segments > 0`), optimize, and optionally slice one page in a
/// single decode + single encode pass to halve CPU time and peak memory on low-spec nodes.
pub fn optimize_and_slice_page(
    input_path: &Path,
    policy: &ImagePolicy,
    is_first_image: bool,
    descramble_segments: usize,
) -> Result<Vec<PathBuf>, AgentError> {
    let orig_ext = input_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    // Preserve animated GIFs directly (Instant View supports GIF; never scrambled).
    if orig_ext == "gif" {
        return Ok(vec![input_path.to_path_buf()]);
    }

    let need_descramble = descramble_segments > 1;
    if !policy.image_optimize_enabled && !need_descramble {
        return Ok(vec![input_path.to_path_buf()]);
    }

    let parent = input_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = input_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("page");

    if !policy.image_optimize_enabled && need_descramble {
        let raw_img = open_image_by_content(input_path)?;
        let flat = flatten_alpha_if_needed(raw_img);
        let descrambled = descramble_dynamic_image(flat, descramble_segments);
        let grayscale = matches!(descrambled, DynamicImage::ImageLuma8(_));
        let out_path = parent.join(format!("{stem}_opt.jpg"));
        encode_bounded(&descrambled, grayscale, "JPEG", 90, &out_path)
            .map_err(|e| AgentError::job("BAD_IMAGE", format!("编码还原图片失败: {e}"), false))?;
        let _ = fs::remove_file(input_path);
        return Ok(vec![out_path]);
    }

    let original_size = fs::metadata(input_path).map(|m| m.len()).unwrap_or(0);
    let want_fmt = if is_first_image && policy.telegraph_cover_jpeg {
        "JPEG"
    } else if cfg!(feature = "webp-lossy") && policy.image_format.eq_ignore_ascii_case("WEBP") {
        "WEBP"
    } else {
        "JPEG"
    };

    let same_jpg = want_fmt == "JPEG" && (orig_ext == "jpg" || orig_ext == "jpeg");
    if !need_descramble
        && policy.image_min_compress_bytes > 0
        && original_size < policy.image_min_compress_bytes
        && same_jpg
    {
        if let Ok((_, h)) = read_dimensions_by_content(input_path) {
            if policy.max_slice_height == 0 || h <= policy.max_slice_height {
                return Ok(vec![input_path.to_path_buf()]);
            }
        }
    }

    let raw_img = match open_image_by_content(input_path) {
        Ok(img) => img,
        Err(err) => {
            if need_descramble {
                return Err(err);
            }
            return Ok(vec![input_path.to_path_buf()]);
        }
    };

    // Flatten transparency onto white BEFORE descrambling (descramble drops alpha onto black).
    let flat_raw = flatten_alpha_if_needed(raw_img);
    let flat = if need_descramble {
        descramble_dynamic_image(flat_raw, descramble_segments)
    } else {
        flat_raw
    };
    let grayscale = is_grayscale(&flat, policy.grayscale_threshold);
    let max_w = if grayscale {
        policy.max_width_bw
    } else {
        policy.max_width_color
    };
    let target_q = if grayscale {
        policy.quality_bw
    } else {
        policy.quality_color
    };

    // Triangle (bilinear) is 4x-8x faster than Lanczos3 on low-spec VPS CPUs.
    let resized = if max_w > 0 && flat.width() > max_w {
        let new_h = ((flat.height() as u64 * max_w as u64) / flat.width() as u64).max(1) as u32;
        flat.resize(max_w, new_h, FilterType::Triangle)
    } else {
        flat
    };

    let ranges = compute_slice_ranges(resized.height(), policy.max_slice_height);
    let mut out_files = Vec::with_capacity(ranges.len());
    for (idx, (y, slice_h)) in ranges.iter().enumerate() {
        let slice_fmt = if idx == 0 { want_fmt } else { policy.image_format.as_str() };
        #[cfg(feature = "webp-lossy")]
        let out_ext = if slice_fmt.eq_ignore_ascii_case("WEBP") {
            ".webp"
        } else {
            ".jpg"
        };
        #[cfg(not(feature = "webp-lossy"))]
        let out_ext = ".jpg";

        let out_path = if ranges.len() == 1 {
            parent.join(format!("{stem}_opt{out_ext}"))
        } else {
            parent.join(format!("{stem}_s{:02}{out_ext}", idx + 1))
        };

        let cropped;
        let slice_img = if ranges.len() == 1 {
            &resized
        } else {
            cropped = resized.crop_imm(0, *y, resized.width(), *slice_h);
            &cropped
        };

        match encode_bounded(slice_img, grayscale, slice_fmt, target_q, &out_path) {
            Ok(_) => out_files.push(out_path),
            Err(e) => {
                let _ = fs::remove_file(&out_path);
                for f in &out_files {
                    let _ = fs::remove_file(f);
                }
                if need_descramble {
                    return Err(AgentError::job("BAD_IMAGE", format!("编码还原图片失败: {e}"), false));
                }
                return Ok(vec![input_path.to_path_buf()]);
            }
        }
    }

    if out_files.iter().all(|p| p != input_path) {
        let _ = fs::remove_file(input_path);
    }
    Ok(out_files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slices_tall_image_and_merges_short_tail() {
        assert_eq!(compute_slice_ranges(1000, 2400), vec![(0, 1000)]);
        assert_eq!(compute_slice_ranges(2600, 2400), vec![(0, 2600)]);
        assert_eq!(
            compute_slice_ranges(5200, 2400),
            vec![(0, 2400), (2400, 2400), (4800, 400)]
        );
        assert_eq!(compute_slice_ranges(5000, 2400), vec![(0, 2400), (2400, 2600)]);
    }

    #[test]
    fn detects_grayscale_with_strided_sampling() {
        let bw = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(64, 64, Rgb([120, 120, 120])));
        assert!(is_grayscale(&bw, 3.5));

        let color = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(64, 64, Rgb([220, 40, 40])));
        assert!(!is_grayscale(&color, 3.5));
    }
}
