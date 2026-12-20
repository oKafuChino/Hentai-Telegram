//! Low-memory single-page image optimizer and tall-strip slicer.
//! Processes one image at a time and drops buffers immediately after encoding.

use crate::models::ImagePolicy;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ExtendedColorType, GenericImageView, ImageBuffer, Rgb, Rgba};
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};

const MAX_TELEGRAPH_IMAGE_BYTES: u64 = 4_500_000;
const MIN_TAIL_SLICE_HEIGHT: u32 = 300;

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

pub fn is_grayscale(img: &DynamicImage, threshold: f32) -> bool {
    if matches!(img, DynamicImage::ImageLuma8(_) | DynamicImage::ImageLuma16(_)) {
        return true;
    }
    let thumb = img.resize_exact(128, 128, FilterType::Triangle).to_rgb8();
    let mut sum_rg = 0u64;
    let mut sum_gb = 0u64;
    let count = (thumb.width() * thumb.height()) as f64;
    if count == 0.0 {
        return false;
    }
    for pixel in thumb.pixels() {
        let r = pixel[0] as i32;
        let g = pixel[1] as i32;
        let b = pixel[2] as i32;
        sum_rg += (r - g).unsigned_abs() as u64;
        sum_gb += (g - b).unsigned_abs() as u64;
    }
    let avg = ((sum_rg as f64 / count) + (sum_gb as f64 / count)) / 2.0;
    (avg as f32) < threshold
}

fn flatten_alpha_if_needed(img: DynamicImage) -> DynamicImage {
    let has_alpha = img.color().has_alpha();
    if !has_alpha {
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
        let gray = img.to_luma8();
        encoder
            .encode(gray.as_raw(), w, h, ExtendedColorType::L8)
            .map_err(|e| format!("jpeg encode failed: {e}"))?;
    } else {
        let rgb = img.to_rgb8();
        encoder
            .encode(rgb.as_raw(), w, h, ExtendedColorType::Rgb8)
            .map_err(|e| format!("jpeg encode failed: {e}"))?;
    }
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
    let mut work = img.clone();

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

    let mut size = encode_once(&work, quality)?;
    while size > MAX_TELEGRAPH_IMAGE_BYTES && quality > 55 {
        quality = quality.saturating_sub(10).max(55);
        size = encode_once(&work, quality)?;
    }
    while size > MAX_TELEGRAPH_IMAGE_BYTES && work.width().min(work.height()) > 400 {
        let new_w = ((work.width() as f32 * 0.85).round() as u32).max(400);
        let new_h = ((work.height() as f32 * 0.85).round() as u32).max(400);
        if (new_w, new_h) == work.dimensions() {
            break;
        }
        work = work.resize(new_w, new_h, FilterType::Lanczos3);
        size = encode_once(&work, quality)?;
    }
    Ok((size, ext))
}

/// Optimize and optionally slice one downloaded page image.
/// Returns paths to temporary upload files (caller must delete them right after upload).
pub fn optimize_and_slice_page(
    input_path: &Path,
    policy: &ImagePolicy,
    is_first_image: bool,
) -> Vec<PathBuf> {
    if !policy.image_optimize_enabled {
        return vec![input_path.to_path_buf()];
    }

    let original_size = fs::metadata(input_path).map(|m| m.len()).unwrap_or(0);
    let orig_ext = input_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    // Preserve animated GIFs directly (Instant View supports GIF)
    if orig_ext == "gif" {
        return vec![input_path.to_path_buf()];
    }

    let want_fmt = if is_first_image && policy.telegraph_cover_jpeg {
        "JPEG"
    } else if policy.image_format.eq_ignore_ascii_case("WEBP") {
        "WEBP"
    } else {
        "JPEG"
    };

    let same_jpg = want_fmt == "JPEG" && (orig_ext == "jpg" || orig_ext == "jpeg");
    if policy.image_min_compress_bytes > 0 && original_size < policy.image_min_compress_bytes && same_jpg {
        if let Ok((_, h)) = image::image_dimensions(input_path) {
            if policy.max_slice_height == 0 || h <= policy.max_slice_height {
                return vec![input_path.to_path_buf()];
            }
        }
    }

    let Ok(raw_img) = image::open(input_path) else {
        return vec![input_path.to_path_buf()];
    };

    let flat = flatten_alpha_if_needed(raw_img);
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

    let resized = if max_w > 0 && flat.width() > max_w {
        let new_h = ((flat.height() as u64 * max_w as u64) / flat.width() as u64).max(1) as u32;
        flat.resize(max_w, new_h, FilterType::Lanczos3)
    } else {
        flat
    };

    let ranges = compute_slice_ranges(resized.height(), policy.max_slice_height);
    let parent = input_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = input_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("page");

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

        if encode_bounded(slice_img, grayscale, slice_fmt, target_q, &out_path).is_ok() {
            out_files.push(out_path);
        } else {
            let _ = fs::remove_file(&out_path);
            for f in &out_files {
                let _ = fs::remove_file(f);
            }
            return vec![input_path.to_path_buf()];
        }
    }

    if out_files.iter().all(|p| p != input_path) {
        let _ = fs::remove_file(input_path);
    }
    out_files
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
}
