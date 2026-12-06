import logging
from contextlib import ExitStack
from pathlib import Path

from PIL import Image, ImageChops, ImageStat

logger = logging.getLogger(__name__)

# Telegraph / Telegram Instant View image payload limit (5 MB ceiling with safety headroom)
MAX_TELEGRAPH_IMAGE_BYTES = 4_500_000


def is_grayscale_image(img: Image.Image, threshold: float = 3.5) -> bool:
    """Determine whether an image is predominantly black & white (grayscale)."""
    if img.mode in ("L", "1"):
        return True

    with ExitStack() as stack:
        thumb = img.resize((128, 128), Image.Resampling.BILINEAR)
        stack.callback(thumb.close)
        if thumb.mode != "RGB":
            rgb_thumb = thumb.convert("RGB")
            stack.callback(rgb_thumb.close)
        else:
            rgb_thumb = thumb

        r, g, b = rgb_thumb.split()
        stack.callback(r.close)
        stack.callback(g.close)
        stack.callback(b.close)
        diff_rg = ImageChops.difference(r, g)
        diff_gb = ImageChops.difference(g, b)
        stack.callback(diff_rg.close)
        stack.callback(diff_gb.close)

        mean_rg = ImageStat.Stat(diff_rg).mean[0]
        mean_gb = ImageStat.Stat(diff_gb).mean[0]
        avg_diff = (mean_rg + mean_gb) / 2.0

    return avg_diff < threshold


def _flatten_alpha(raw_im: Image.Image) -> Image.Image:
    if raw_im.mode in ("RGBA", "LA", "PA") or (raw_im.mode == "P" and "transparency" in raw_im.info):
        with raw_im.convert("RGBA") as rgba:
            bg = Image.new("RGB", rgba.size, (255, 255, 255))
            bg.paste(rgba, mask=rgba.split()[3])
            return bg
    return raw_im.copy()


def _save_bounded_image(
    im: Image.Image,
    temp_path: Path,
    fmt: str,
    target_q: int,
    max_bytes: int = MAX_TELEGRAPH_IMAGE_BYTES,
) -> int:
    """Encode image to temp_path and shrink quality/dimensions if exceeding Telegram limits."""
    work_im = im
    quality = max(50, min(target_q, 95))

    def _encode(img_obj: Image.Image, q: int) -> int:
        if fmt == "WEBP":
            save_kwargs = {
                "format": "WEBP",
                "quality": q,
                "method": 6,
            }
        else:
            save_kwargs = {
                "format": "JPEG",
                "quality": q,
                "optimize": True,
                "progressive": True,
            }
            if img_obj.mode == "RGB":
                save_kwargs["subsampling"] = "4:2:0"
        img_obj.save(temp_path, **save_kwargs)
        return temp_path.stat().st_size

    size = _encode(work_im, quality)
    while max_bytes > 0 and size > max_bytes and quality > 55:
        quality = max(55, quality - 10)
        size = _encode(work_im, quality)

    while max_bytes > 0 and size > max_bytes and min(work_im.size) > 400:
        new_w = max(400, round(work_im.width * 0.85))
        new_h = max(400, round(work_im.height * 0.85))
        if (new_w, new_h) == work_im.size:
            break
        resized = work_im.resize((new_w, new_h), Image.Resampling.LANCZOS)
        if work_im is not im:
            work_im.close()
        work_im = resized
        size = _encode(work_im, quality)

    if work_im is not im:
        work_im.close()
    return size


def optimize_image(
    image_path: Path,
    max_width_bw: int = 1280,
    max_width_color: int = 1440,
    quality_bw: int = 75,
    quality_color: int = 80,
    grayscale_threshold: float = 3.5,
    max_width: int = 0,
    quality: int = 0,
    min_bytes: int = 0,
    image_format: str = "JPEG",
) -> Path:
    """Optimize a manga page image into Progressive JPEG (default for Instant View) or WebP.

    Features:
    1. Grayscale discrimination: Distinguishes B&W manga pages from color pages.
       - Black & white pages are converted to single-channel 8-bit 'L' grayscale.
       - Color pages are converted to standard RGB.
    2. Proportional downscaling with high-quality Lanczos resampling:
       - B&W pages: restricted to max_width_bw (default 1280px).
       - Color pages: restricted to max_width_color (default 1440px).
    3. High-efficiency encoding:
       - Default Progressive JPEG (optimize=True, progressive=True) for universal Telegram Instant View compatibility.
       - WebP (method=6) when image_format="WEBP".
       - Strips all EXIF/ICC metadata and enforces Telegraph's <5MB payload ceiling.
    4. Safe replacement: Always returns the path to the optimized file (.jpg or .webp).
    """
    if not image_path.is_file():
        return image_path

    fmt = (image_format or "JPEG").strip().upper()
    if fmt == "JPG":
        fmt = "JPEG"
    target_ext = ".webp" if fmt == "WEBP" else ".jpg"

    original_size = image_path.stat().st_size
    ext_lower = image_path.suffix.lower()
    same_format = ext_lower in {".jpg", ".jpeg"} if target_ext == ".jpg" else ext_lower == target_ext
    if min_bytes > 0 and original_size < min_bytes and same_format:
        return image_path

    # Support legacy parameters if explicitly passed
    if max_width > 0:
        max_width_bw = min(max_width_bw, max_width)
        max_width_color = min(max_width_color, max_width)
    if quality > 0:
        quality_bw = min(quality_bw, quality)
        quality_color = min(quality_color, quality)

    temp_path = image_path.parent / f"{image_path.stem}.tmp_opt{target_ext}"
    target_path = image_path.with_suffix(target_ext)

    try:
        with Image.open(image_path) as raw_im:
            if getattr(raw_im, "is_animated", False) and not (fmt != "WEBP" and ext_lower == ".webp"):
                # Keep animated GIFs (supported by Instant View); convert animated WebP to JPEG if targeting JPEG
                return image_path

            # Transparency handling: composite onto solid white background
            im = _flatten_alpha(raw_im)

            # Grayscale vs color discrimination
            is_bw = is_grayscale_image(im, threshold=grayscale_threshold)
            if is_bw:
                im = im.convert("L")
                target_w = max_width_bw
                target_q = quality_bw
            else:
                im = im.convert("RGB")
                target_w = max_width_color
                target_q = quality_color

            # Viewport downscaling
            orig_w, orig_h = im.size
            if orig_w <= 0 or orig_h <= 0:
                return image_path
            if target_w > 0 and orig_w > target_w:
                new_h = max(1, round(orig_h * (target_w / float(orig_w))))
                im = im.resize((target_w, new_h), Image.Resampling.LANCZOS)

            compressed_size = _save_bounded_image(im, temp_path, fmt, target_q)

            # Replace original image with compressed file
            temp_path.replace(target_path)
            if image_path != target_path and image_path.exists():
                image_path.unlink()

            logger.info(
                "image_optimized file=%s -> %s format=%s mode=%s %dKB -> %dKB (%.1f%% saved)",
                image_path.name,
                target_path.name,
                fmt,
                "BW" if is_bw else "Color",
                original_size // 1024,
                compressed_size // 1024,
                (1 - compressed_size / max(1, original_size)) * 100,
            )
            return target_path

    except Exception as exc:  # noqa: BLE001
        logger.warning("optimize_image_failed file=%s error=%s; using original", image_path.name, exc)
        temp_path.unlink(missing_ok=True)
        return image_path


def slice_tall_image(
    image_path: Path,
    max_slice_height: int = 2400,
    quality_bw: int = 75,
    quality_color: int = 80,
    grayscale_threshold: float = 3.5,
    image_format: str = "JPEG",
    first_slice_format: str | None = None,
) -> list[Path]:
    """Slice ultra-tall strip/webtoon images so Telegram Instant View does not reject extreme aspect ratios."""
    if not image_path.is_file():
        return [image_path]

    def _normalize_fmt(raw: str) -> tuple[str, str]:
        normalized = (raw or "JPEG").strip().upper()
        if normalized == "JPG":
            normalized = "JPEG"
        return normalized, (".webp" if normalized == "WEBP" else ".jpg")

    fmt, target_ext = _normalize_fmt(image_format)
    first_fmt, first_ext = _normalize_fmt(first_slice_format) if first_slice_format else (fmt, target_ext)

    created: list[Path] = []
    try:
        with Image.open(image_path) as raw_im:
            if getattr(raw_im, "is_animated", False):
                return [image_path]
            orig_w, orig_h = raw_im.size
            if orig_w <= 0 or orig_h <= 0:
                return [image_path]

            aspect_ratio = orig_h / float(orig_w)
            strip_threshold = max(max_slice_height, 4000) if max_slice_height > 0 else 8000
            needs_slice = (
                (max_slice_height > 0 and orig_h > strip_threshold and aspect_ratio > 3.5)
                or (orig_w + orig_h > 9500)
                or (aspect_ratio > 18.0)
            )
            if not needs_slice:
                return [image_path]

            effective_slice_h = max(800, max_slice_height if max_slice_height > 0 else 2400)
            # Ensure even a single slice stays well under Telegram's 20:1 aspect ratio and 10000px w+h limit
            effective_slice_h = min(effective_slice_h, max(800, orig_w * 15), max(800, 9000 - orig_w))
            if orig_h <= effective_slice_h:
                return [image_path]

            with ExitStack() as img_stack:
                flat_im = _flatten_alpha(raw_im)
                if flat_im is not raw_im:
                    img_stack.callback(flat_im.close)
                is_bw = is_grayscale_image(flat_im, threshold=grayscale_threshold)
                im = flat_im.convert("L" if is_bw else "RGB")
                if im is not raw_im and im is not flat_im:
                    img_stack.callback(im.close)
                target_q = quality_bw if is_bw else quality_color

                cuts: list[tuple[int, int]] = []
                y = 0
                while y < orig_h:
                    next_y = min(y + effective_slice_h, orig_h)
                    remaining = orig_h - next_y
                    if 0 < remaining < 300:
                        cuts.append((y, orig_h))
                        break
                    cuts.append((y, next_y))
                    y = next_y

                if len(cuts) <= 1:
                    return [image_path]

                for idx, (y0, y1) in enumerate(cuts, start=1):
                    part = im.crop((0, y0, orig_w, y1))
                    slice_fmt, slice_ext = (first_fmt, first_ext) if idx == 1 else (fmt, target_ext)
                    part_path = image_path.parent / f"{image_path.stem}_{idx:02d}{slice_ext}"
                    temp_path = image_path.parent / f"{image_path.stem}_{idx:02d}.tmp_slice{slice_ext}"
                    try:
                        _save_bounded_image(part, temp_path, slice_fmt, target_q)
                        temp_path.replace(part_path)
                        created.append(part_path)
                    finally:
                        temp_path.unlink(missing_ok=True)
                        part.close()

            if image_path.exists() and image_path not in created:
                image_path.unlink()
            logger.info("tall_image_sliced file=%s slices=%d (%dx%d)", image_path.name, len(created), orig_w, orig_h)
            return created
    except Exception as exc:  # noqa: BLE001
        for orphan in created:
            if orphan != image_path:
                orphan.unlink(missing_ok=True)
        logger.warning("slice_tall_image_failed file=%s error=%s; using original", image_path.name, exc)
        return [image_path]
