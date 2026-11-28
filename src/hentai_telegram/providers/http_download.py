from hentai_telegram.domain.errors import JobError
from hentai_telegram.storage.cbz import staged_pages, validate_image


async def stream_image(response, destination, max_bytes, source_name):
    limit_error = f"{source_name} 图片超出下载大小限制"
    if response.content_length is not None and response.content_length > max_bytes:
        raise JobError("SIZE_LIMIT", limit_error)
    size = 0
    with destination.open("wb") as file:
        async for chunk in response.content.iter_chunked(65536):
            size += len(chunk)
            if size > max_bytes:
                raise JobError("SIZE_LIMIT", limit_error)
            file.write(chunk)
    return size


async def stage_downloads(download, session, pages, stage, max_bytes, max_pixels, budget, source_name):
    total = sum(p.stat().st_size for p in stage.iterdir() if p.is_file() and p.suffix != ".part")
    for page in pages:
        for existing in staged_pages(stage, page.number):
            total -= existing.stat().st_size
            existing.unlink()
        remaining = budget - total
        if remaining <= 0:
            raise JobError("SIZE_LIMIT", f"{source_name} 任务超出下载大小限制")
        partial = stage / f"{page.number:06d}.part"
        try:
            total += await download(session, page, partial, min(max_bytes, remaining))
            ext = validate_image(partial, max_bytes, max_pixels)
            partial.replace(stage / f"{page.number:06d}{ext}")
        finally:
            partial.unlink(missing_ok=True)
