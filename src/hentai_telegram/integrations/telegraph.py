import asyncio
import json
import logging
import math
import os
import re
import tempfile
import uuid
from html import unescape
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

import aiohttp

from hentai_telegram.domain.errors import JobError
from hentai_telegram.domain.models import GALLERY_SOURCES, manga_display_id

logger = logging.getLogger(__name__)


def _extract_telegraph_path(path_or_url: str) -> str:
    raw = str(path_or_url or "").strip()
    if not raw or re.search(r"[\s\x00-\x1f\x7f]", raw):
        return ""
    if "://" in raw:
        try:
            parsed = urlsplit(raw)
        except ValueError:
            return ""
        if parsed.scheme not in {"http", "https"} or parsed.netloc.lower() != "telegra.ph":
            return ""
        clean = parsed.path.strip("/")
    else:
        clean = raw.split("?", 1)[0].split("#", 1)[0].strip("/")
    if not clean or "/" in clean or clean in {".", ".."}:
        return ""
    return clean


def _flood_wait_seconds(error_msg: str, attempt: int) -> int | None:
    if "FLOOD_WAIT" not in error_msg.upper():
        return None
    match = re.search(r"FLOOD_WAIT_?(\d+)?", error_msg, re.IGNORECASE)
    raw = int(match.group(1)) if match and match.group(1) else (attempt + 1) * 2
    return min(max(raw, 1), 120)


_IMAGE_CONTENT_TYPES = {
    ".jpg": "image/jpeg",
    ".jpeg": "image/jpeg",
    ".png": "image/png",
    ".webp": "image/webp",
    ".gif": "image/gif",
}


def _image_content_type(image_path: Path) -> str:
    return _IMAGE_CONTENT_TYPES.get(image_path.suffix.lower(), "image/jpeg")


async def _read_bounded_bytes(resp: Any, max_bytes: int) -> bytes:
    """Read HTTP response body up to max_bytes when streaming, with mock compatibility."""
    content = getattr(resp, "content", None)
    if isinstance(content, aiohttp.StreamReader):
        chunks: list[bytes] = []
        total = 0
        async for chunk in content.iter_chunked(65536):
            if not chunk:
                continue
            remaining = max_bytes - total
            if remaining <= 0:
                break
            if len(chunk) > remaining:
                chunks.append(chunk[:remaining])
                total += remaining
                break
            chunks.append(chunk)
            total += len(chunk)
        return b"".join(chunks)
    return await resp.read()


_TELEGRAM_BOT_UA = "TelegramBot (like TwitterBot)"
_OG_IMAGE_RE = re.compile(
    r'<meta\b(?=[^>]*\bproperty=["\']og:image["\'])(?=[^>]*\bcontent=["\']([^"\']+)["\'])[^>]*>',
    re.IGNORECASE,
)
_IMG_SRC_RE = re.compile(
    r'<img\b[^>]*\bsrc=["\']([^"\']+)["\']',
    re.IGNORECASE,
)


def _extract_img_srcs(page_html: str) -> list[str]:
    """Extract unique HTTP(S) image URLs referenced by <img> tags in Telegraph HTML."""
    seen: list[str] = []
    for raw in _IMG_SRC_RE.findall(page_html or ""):
        candidate = unescape(raw).strip()
        if candidate.startswith(("http://", "https://")) and candidate not in seen:
            seen.append(candidate)
    return seen


def _extract_node_images(nodes: Any) -> list[str]:
    """Recursively collect unique HTTP(S) image URLs from Telegraph API Node trees."""
    seen: list[str] = []

    def _walk(node: Any) -> None:
        if isinstance(node, list):
            for item in node:
                _walk(item)
            return
        if not isinstance(node, dict):
            return
        if str(node.get("tag", "")).lower() == "img":
            attrs = node.get("attrs")
            if isinstance(attrs, dict):
                src = str(attrs.get("src") or "").strip()
                if src.startswith(("http://", "https://")) and src not in seen:
                    seen.append(src)
        if "children" in node:
            _walk(node["children"])

    _walk(nodes)
    return seen


def _trim_to_slug_budget(head: str, suffix: str, max_len: int, max_slug_bytes: int) -> str:
    """Trim head so character length and percent-encoded Telegraph slug stay within limits."""
    from urllib.parse import quote

    def _encoded_len(text: str) -> int:
        return len(quote(text, safe="-_~"))

    candidate = f"{head.rstrip()}{suffix}" if head.strip() else suffix.strip()
    if len(candidate) <= max_len and _encoded_len(candidate) <= max_slug_bytes:
        return candidate
    if suffix and len(suffix) < max_len and _encoded_len(suffix) < max_slug_bytes:
        lo, hi = 0, min(len(head), max_len - len(suffix))
        while lo < hi:
            mid = (lo + hi + 1) // 2
            trial = f"{head[:mid].rstrip()}{suffix}"
            if len(trial) <= max_len and _encoded_len(trial) <= max_slug_bytes:
                lo = mid
            else:
                hi = mid - 1
        return f"{head[:lo].rstrip()}{suffix}" if lo > 0 else suffix.lstrip(" -")

    combined = f"{head}{suffix}".strip()
    lo, hi = 0, min(len(combined), max_len)
    while lo < hi:
        mid = (lo + hi + 1) // 2
        trial = combined[:mid].rstrip()
        if len(trial) <= max_len and _encoded_len(trial) <= max_slug_bytes:
            lo = mid
        else:
            hi = mid - 1
    return combined[:lo].rstrip() or combined[:1]


def _format_chapter_page_title(
    manga_title: str,
    chapter_title: str,
    ordinal: int,
    max_len: int = 64,
    max_slug_bytes: int = 180,
) -> str:
    """Build a concise, non-duplicated Telegraph title keeping percent-encoded slugs under 255 bytes."""
    m = " ".join(str(manga_title or "").split())
    c = " ".join(str(chapter_title or "").split())
    generic = {f"第{ordinal}话", f"第 {ordinal} 话", f"第{ordinal}話", f"第 {ordinal} 話", "全本", "单行本"}
    if not c or c == m or m.startswith(c) or c in generic:
        suffix = f" - 第{ordinal}话"
        head = m
        fallback = f"第{ordinal}话"
    elif c.startswith(m):
        suffix = ""
        head = c
        fallback = f"第{ordinal}话"
    else:
        suffix = ""
        head = f"{m} - 第{ordinal}话 {c}".strip() if m else c
        fallback = f"第{ordinal}话"

    if not head and not suffix:
        return fallback
    return _trim_to_slug_budget(head, suffix, max_len, max_slug_bytes) or fallback


def extract_og_image(page_html: str) -> str | None:
    """Extract and unescape the og:image URL from a Telegraph HTML document."""
    match = _OG_IMAGE_RE.search(page_html or "")
    if not match:
        return None
    candidate = unescape(match.group(1)).strip()
    if candidate.startswith(("http://", "https://")):
        return candidate
    return None


async def warm_telegraph_preview(
    session: aiohttp.ClientSession,
    page_url: str,
    *,
    retry_delay: float = 0.5,
) -> bool:
    """Verify Telegraph edge propagation and warm CDN edge cache for og:image."""
    if not page_url or not page_url.startswith(("http://", "https://")):
        return False

    headers = {"User-Agent": _TELEGRAM_BOT_UA}
    timeout = aiohttp.ClientTimeout(total=10)
    og_image_url: str | None = None
    html_text = ""
    page_ok = False

    for attempt in range(3):
        try:
            async with session.get(page_url, headers=headers, timeout=timeout) as resp:
                if resp.status == 200:
                    if isinstance(getattr(resp, "content", None), aiohttp.StreamReader):
                        raw_html = await _read_bounded_bytes(resp, 2 * 1024 * 1024)
                        charset = getattr(resp, "charset", None) or "utf-8"
                        html_text = raw_html.decode(charset, errors="replace")
                    else:
                        html_text = await resp.text()
                    page_ok = True
                    og_image_url = extract_og_image(html_text)
                    if og_image_url:
                        break
        except (TimeoutError, aiohttp.ClientError, UnicodeError) as exc:
            logger.debug("warm_telegraph_page_error url=%s attempt=%d error=%s", page_url, attempt + 1, exc)
        if attempt < 2 and retry_delay > 0:
            await asyncio.sleep(retry_delay * (attempt + 1))

    if not page_ok:
        logger.warning("warm_telegraph_page_unready url=%s", page_url)
        return False

    async def _fetch_img(img_url: str, retries: int = 1) -> bool:
        for attempt in range(retries + 1):
            try:
                async with session.get(img_url, headers=headers, timeout=timeout) as img_resp:
                    content_type = (img_resp.headers.get("Content-Type") or "").lower()
                    await _read_bounded_bytes(img_resp, 8 * 1024 * 1024)
                    if img_resp.status == 200 and (not content_type or content_type.startswith("image/")):
                        return True
                    logger.warning(
                        "warm_telegraph_cover_unhealthy url=%s status=%s content_type=%s",
                        img_url,
                        img_resp.status,
                        content_type,
                    )
                    return False
            except (TimeoutError, aiohttp.ClientError) as exc:
                logger.debug("warm_telegraph_cover_error url=%s attempt=%d error=%s", img_url, attempt + 1, exc)
                if attempt < retries and retry_delay > 0:
                    await asyncio.sleep(retry_delay)
        return False

    cover_ok = True
    if og_image_url:
        cover_ok = await _fetch_img(og_image_url, retries=1)

    extra_imgs = [u for u in _extract_img_srcs(html_text) if u != og_image_url]
    if extra_imgs:
        sem = asyncio.Semaphore(8)

        async def _warm_one(img_url: str) -> bool:
            async with sem:
                return await _fetch_img(img_url, retries=0)

        results = await asyncio.gather(*(_warm_one(u) for u in extra_imgs))
        failed = sum(1 for ok in results if not ok)
        if failed:
            logger.warning("warm_telegraph_images_unhealthy url=%s failed=%d total=%d", page_url, failed, len(extra_imgs))
            return False

    return cover_ok


class TelegraphError(JobError):
    def __init__(self, message: str, retryable: bool = True):
        super().__init__("TELEGRAPH_ERROR", f"Telegraph 操作失败: {message}", retryable=retryable)


class TelegraphClient:
    def __init__(
        self,
        api_url: str = "https://api.telegra.ph",
        upload_url: str = "https://catbox.moe/user/api.php",
        access_token: str = "",
        author_name: str = "Hentai-Telegram",
        author_url: str = "",
        token_file: Path | None = None,
        catbox_userhash: str = "",
        s3_client: Any | None = None,
        max_images_per_page: int = 100,
    ):
        self.api_url = api_url.rstrip("/")
        self.upload_url = upload_url.strip() or "https://catbox.moe/user/api.php"
        self.access_token = access_token.strip()
        self.author_name = author_name
        self.author_url = author_url
        self.token_file = token_file
        self.catbox_userhash = catbox_userhash.strip()
        self.s3_client = s3_client
        self.max_images_per_page = max(1, int(max_images_per_page))
        self.chapter_page_urls: dict[str, list[str]] = {}
        self._token_lock = asyncio.Lock()

    async def ensure_token(self, session: aiohttp.ClientSession) -> str:
        if self.access_token:
            return self.access_token
        async with self._token_lock:
            if not self.access_token:
                self.access_token = await self._load_or_create_token(session)
            return self.access_token

    async def _load_or_create_token(self, session: aiohttp.ClientSession) -> str:
        if self.token_file and self.token_file.is_symlink():
            raise TelegraphError("Telegraph 令牌文件不能是符号链接", retryable=False)
        if self.token_file and self.token_file.is_file():
            with self.token_file.open(encoding="utf-8") as stream:
                if os.name == "posix":
                    os.fchmod(stream.fileno(), 0o600)
                token = stream.read().strip()
            if token:
                return token

        logger.info("creating_telegraph_account author=%s", self.author_name)
        payload = {
            "short_name": (self.author_name[:32] or "HentaiBot"),
            "author_name": (self.author_name[:128] or "Hentai-Telegram"),
            "author_url": self.author_url[:512],
        }
        try:
            async with session.post(
                f"{self.api_url}/createAccount",
                json=payload,
                timeout=aiohttp.ClientTimeout(total=60),
            ) as resp:
                if isinstance(resp.status, int) and resp.status != 200:
                    text = await resp.text()
                    raise TelegraphError(f"创建 Telegraph 账号失败 HTTP {resp.status}: {text[:200]}")
                try:
                    data = await resp.json(content_type=None)
                except (ValueError, aiohttp.ClientError) as exc:
                    raise TelegraphError(f"创建 Telegraph 账号响应无效: {exc}") from exc
                if not isinstance(data, dict) or not data.get("ok"):
                    err = data.get("error", "未知错误") if isinstance(data, dict) else "响应格式无效"
                    raise TelegraphError(f"创建 Telegraph 账号失败: {err}")
                token = data["result"]["access_token"]
        except (TimeoutError, aiohttp.ClientError) as exc:
            raise TelegraphError(f"创建 Telegraph 账号网络失败: {exc}") from exc

        if self.token_file:
            try:
                self.token_file.parent.mkdir(parents=True, exist_ok=True)
                fd, name = tempfile.mkstemp(prefix=".telegraph-token-", dir=self.token_file.parent)
                temporary = Path(name)
                try:
                    with os.fdopen(fd, "w", encoding="utf-8") as stream:
                        stream.write(token)
                    temporary.replace(self.token_file)
                finally:
                    temporary.unlink(missing_ok=True)
            except OSError as exc:
                logger.warning("save_telegraph_token_failed error=%s", exc)

        return token

    async def upload_image(
        self,
        session: aiohttp.ClientSession,
        image_path: Path,
        key: str | None = None,
    ) -> str:
        """Upload a single local image to storage and return the public URL.

        Priority:
        1. Cloudflare R2 / Backblaze B2 S3 storage (if configured)
        2. Catbox API (https://catbox.moe/user/api.php)
        3. Custom Telegraph-compatible image upload proxy
        """
        if not image_path.is_file():
            raise TelegraphError(f"图片不存在: {image_path.name}", retryable=False)

        # 1. Cloudflare R2 / Backblaze B2 S3 Object Storage
        if self.s3_client and self.s3_client.is_configured():
            try:
                return await self.s3_client.upload_file(image_path, object_key=key)
            except Exception as exc:
                logger.error("s3_upload_failed key=%s error=%s", key, exc)
                raise TelegraphError(f"R2/B2 对象存储上传失败: {exc}") from exc

        # 2. HTTP upload (Catbox / Custom proxy)
        target_url = self.upload_url.strip()
        # telegra.ph/upload is permanently discontinued by Telegram; automatically use Catbox
        if not target_url or target_url.rstrip("/") == "https://telegra.ph/upload":
            target_url = "https://catbox.moe/user/api.php"

        try:
            return await self._do_upload(session, target_url, image_path)
        except Exception as exc:
            if "catbox.moe" not in target_url:
                logger.warning("custom_upload_failed url=%s error=%s; falling back to catbox", target_url, exc)
                try:
                    return await self._upload_to_catbox(session, image_path)
                except Exception as fb_exc:
                    raise TelegraphError(f"图片上传失败 (主服务与备用 Catbox 均失败): {exc} / {fb_exc}") from fb_exc
            raise

    async def _do_upload(self, session: aiohttp.ClientSession, url: str, image_path: Path) -> str:
        if "catbox.moe" in url:
            return await self._upload_to_catbox(session, image_path, endpoint=url)
        return await self._upload_to_telegraph_proxy(session, url, image_path)

    async def _upload_to_catbox(
        self,
        session: aiohttp.ClientSession,
        image_path: Path,
        endpoint: str = "https://catbox.moe/user/api.php",
    ) -> str:
        content_type = _image_content_type(image_path)

        for attempt in range(3):
            try:
                with image_path.open("rb") as f:
                    form = aiohttp.FormData()
                    form.add_field("reqtype", "fileupload")
                    if self.catbox_userhash:
                        form.add_field("userhash", self.catbox_userhash)
                    form.add_field(
                        "fileToUpload",
                        f,
                        filename=image_path.name,
                        content_type=content_type,
                    )
                    headers = {
                        "User-Agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
                    }
                    async with session.post(endpoint, data=form, headers=headers, timeout=aiohttp.ClientTimeout(total=60)) as resp:
                        text = (await resp.text()).strip()
                        if resp.status == 200 and text.startswith(("https://", "http://")) and not any(c.isspace() for c in text):
                            return text
                        if (resp.status == 429 or resp.status >= 500) and attempt < 2:
                            await asyncio.sleep(1 + attempt)
                            continue
                        raise TelegraphError(f"Catbox 上传失败 HTTP {resp.status}: {text[:200]}")
            except (TimeoutError, aiohttp.ClientError) as exc:
                if attempt == 2:
                    raise TelegraphError(f"Catbox 连接失败: {exc}")
                await asyncio.sleep(1 + attempt)

        raise TelegraphError("Catbox 上传重试耗尽")

    async def _upload_to_telegraph_proxy(
        self,
        session: aiohttp.ClientSession,
        url: str,
        image_path: Path,
    ) -> str:
        content_type = _image_content_type(image_path)

        for attempt in range(3):
            try:
                with image_path.open("rb") as f:
                    form = aiohttp.FormData()
                    form.add_field(
                        "file",
                        f,
                        filename=image_path.name,
                        content_type=content_type,
                    )
                    headers = {
                        "User-Agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
                    }
                    async with session.post(url, data=form, headers=headers, timeout=aiohttp.ClientTimeout(total=60)) as resp:
                        if resp.status != 200:
                            text = await resp.text()
                            if (resp.status == 429 or resp.status >= 500) and attempt < 2:
                                await asyncio.sleep(1 + attempt)
                                continue
                            raise TelegraphError(f"HTTP {resp.status}: {text[:200]}")
                        try:
                            body = await resp.json(content_type=None)
                        except (ValueError, aiohttp.ClientError):
                            text = (await resp.text()).strip()
                            if text.startswith(("https://", "http://")) and not any(c.isspace() for c in text):
                                return text
                            raise TelegraphError(f"代理上传响应格式错误: {text[:200]}")

                        if isinstance(body, list) and len(body) > 0 and isinstance(body[0], dict) and isinstance(body[0].get("src"), str):
                            src = body[0]["src"]
                            if src.startswith(("http://", "https://")):
                                return src
                            base = "https://telegra.ph"
                            if "://" in url:
                                parts = url.split("://", 1)
                                domain = parts[1].split("/", 1)[0]
                                base = f"{parts[0]}://{domain}"
                            return f"{base}{src}"
                        if isinstance(body, dict):
                            if isinstance(body.get("url"), str):
                                return body["url"]
                            if isinstance(body.get("src"), str):
                                return body["src"]
                            if "error" in body:
                                raise TelegraphError(f"代理上传响应错误: {body['error']}")
                        raise TelegraphError(f"代理上传返回未知数据: {body}")
            except (TimeoutError, aiohttp.ClientError) as exc:
                if attempt == 2:
                    raise TelegraphError(f"代理上传连接失败: {exc}")
                await asyncio.sleep(1 + attempt)

        raise TelegraphError("代理上传重试耗尽")

    async def _post_api(
        self,
        session: aiohttp.ClientSession,
        endpoint: str,
        payload: dict[str, Any],
        action_label: str,
        *,
        skip_errors: tuple[str, ...] = (),
        retryable_on_error: bool | None = None,
    ) -> dict[str, Any] | None:
        for attempt in range(3):
            try:
                async with session.post(
                    f"{self.api_url}/{endpoint}",
                    data=payload,
                    timeout=aiohttp.ClientTimeout(total=60),
                ) as resp:
                    if resp.status != 200:
                        text = await resp.text()
                        if (resp.status == 429 or resp.status >= 500) and attempt < 2:
                            await asyncio.sleep(1 + attempt)
                            continue
                        raise TelegraphError(f"HTTP {resp.status}: {text[:200]}")
                    try:
                        data = await resp.json(content_type=None)
                    except (ValueError, aiohttp.ClientError) as exc:
                        raise TelegraphError(f"{action_label}响应无效: {exc}") from exc
                    if not isinstance(data, dict) or not data.get("ok"):
                        error_msg = str(data.get("error", "未知错误")) if isinstance(data, dict) else "响应格式无效"
                        if skip_errors and any(err in error_msg for err in skip_errors):
                            logger.warning("edit_telegraph_page_skipped path=%s error=%s", payload.get("path", ""), error_msg)
                            return None
                        wait_sec = _flood_wait_seconds(error_msg, attempt)
                        if wait_sec is not None and attempt < 2:
                            logger.info("telegraph_flood_wait endpoint=%s wait=%s", endpoint, wait_sec)
                            await asyncio.sleep(wait_sec)
                            continue
                        is_retryable = ("FLOOD_WAIT" in error_msg.upper()) if retryable_on_error is None else retryable_on_error
                        raise TelegraphError(f"{action_label}失败: {error_msg}", retryable=is_retryable)
                    return data
            except (TimeoutError, aiohttp.ClientError) as exc:
                if attempt == 2:
                    raise TelegraphError(f"{action_label}网络失败: {exc}") from exc
                await asyncio.sleep(1 + attempt)

        raise TelegraphError(f"{action_label}重试耗尽")

    async def create_page(
        self,
        session: aiohttp.ClientSession,
        title: str,
        content: list[dict[str, Any]],
        author_name: str = "",
        author_url: str = "",
    ) -> str:
        """Create a Telegraph page with a random UUID slug, then replace its title via editPage."""
        token = await self.ensure_token(session)
        final_title = (title or "").strip()[:250] or "Manga"
        temp_title = str(uuid.uuid4())
        eff_author = (author_name or self.author_name)[:128]
        eff_author_url = (author_url or self.author_url)[:512]
        payload = {
            "access_token": token,
            "title": temp_title,
            "author_name": eff_author,
            "author_url": eff_author_url,
            "content": json.dumps(content, ensure_ascii=False),
            "return_content": False,
        }
        data = await self._post_api(session, "createPage", payload, "发布页面")
        assert data is not None
        result = data["result"]
        page_url = result["url"]
        page_path = result.get("path") or page_url
        edited = await self.edit_page(
            session=session,
            path=page_path,
            title=final_title,
            content=content,
            author_name=eff_author,
            author_url=eff_author_url,
        )
        if not edited:
            logger.warning("telegraph_title_replace_failed url=%s title=%s", page_url, final_title)
        return page_url

    async def get_page_images(
        self,
        session: aiohttp.ClientSession,
        path_or_url: str,
    ) -> list[str]:
        """Fetch ordered unique image URLs from an existing Telegraph page via getPage API."""
        clean_path = _extract_telegraph_path(path_or_url)
        if not clean_path:
            return []
        payload = {
            "path": clean_path,
            "return_content": "true",
        }
        data = await self._post_api(
            session,
            "getPage",
            payload,
            "读取页面",
            skip_errors=("PAGE_NOT_FOUND",),
            retryable_on_error=True,
        )
        if not data:
            return []
        result = data.get("result") or {}
        content = result.get("content") or []
        return _extract_node_images(content)

    async def edit_page(
        self,
        session: aiohttp.ClientSession,
        path: str,
        title: str,
        content: list[dict[str, Any]],
        author_name: str | None = None,
        author_url: str | None = None,
    ) -> bool:
        """Edit an existing Telegraph page."""
        clean_path = _extract_telegraph_path(path)
        if not clean_path:
            return False
        token = await self.ensure_token(session)

        eff_author = self.author_name if author_name is None else author_name
        eff_author_url = self.author_url if author_url is None else author_url

        payload = {
            "access_token": token,
            "path": clean_path,
            "title": (title[:250] or "已删除"),
            "author_name": (eff_author or "")[:128],
            "author_url": (eff_author_url or "")[:512],
            "content": json.dumps(content, ensure_ascii=False),
            "return_content": False,
        }
        data = await self._post_api(
            session,
            "editPage",
            payload,
            "编辑页面",
            skip_errors=("PAGE_NOT_FOUND", "ACCESS_DENIED", "PAGE_SAVE_FAILED"),
            retryable_on_error=True,
        )
        return data is not None

    async def delete_page(
        self,
        path_or_url: str,
        session: aiohttp.ClientSession | None = None,
    ) -> bool:
        """Overwrite a Telegraph page to clear all comic images and mark as deleted."""
        clean_path = _extract_telegraph_path(path_or_url)
        if not clean_path:
            return False

        empty_nodes: list[dict[str, Any]] = [
            {"tag": "p", "children": ["该内容已被删除或下架。"]},
        ]

        if session is not None:
            return await self.edit_page(
                session=session,
                path=clean_path,
                title="已删除",
                content=empty_nodes,
                author_name="",
                author_url="",
            )

        async with aiohttp.ClientSession(trust_env=True) as new_session:
            return await self.edit_page(
                session=new_session,
                path=clean_path,
                title="已删除",
                content=empty_nodes,
                author_name="",
                author_url="",
            )

    async def delete_pages(
        self,
        urls_or_paths: list[str],
        session: aiohttp.ClientSession | None = None,
    ) -> int:
        """Overwrite multiple Telegraph pages, returning count of successfully cleared pages."""
        if not urls_or_paths:
            return 0
        deleted_count = 0
        if session is not None:
            for item in urls_or_paths:
                try:
                    if await self.delete_page(item, session=session):
                        deleted_count += 1
                except Exception as exc:  # noqa: BLE001
                    logger.warning("delete_telegraph_page_failed item=%s error=%s", item, exc)
            return deleted_count

        async with aiohttp.ClientSession(trust_env=True) as new_session:
            for item in urls_or_paths:
                try:
                    if await self.delete_page(item, session=new_session):
                        deleted_count += 1
                except Exception as exc:  # noqa: BLE001
                    logger.warning("delete_telegraph_page_failed item=%s error=%s", item, exc)
            return deleted_count

    async def create_chapter_page(
        self,
        session: aiohttp.ClientSession,
        manga_title: str,
        chapter_title: str,
        ordinal: int,
        image_urls: list[str],
        channel_url: str = "",
    ) -> str:
        if not image_urls:
            raise TelegraphError("没有图片可发布到 Telegraph", retryable=False)

        page_title = _format_chapter_page_title(manga_title, chapter_title, ordinal)
        limit = self.max_images_per_page

        if len(image_urls) <= limit:
            nodes: list[dict[str, Any]] = [
                {
                    "tag": "figure",
                    "children": [{"tag": "img", "attrs": {"src": url}}],
                }
                for url in image_urls
            ]
            page_url = await self.create_page(session, page_title, nodes)
            self.chapter_page_urls[page_url] = [page_url]
            return page_url

        num_pages = math.ceil(len(image_urls) / limit)
        if num_pages == 2:
            vol_suffixes = [" (上)", " (下)"]
        elif num_pages == 3:
            vol_suffixes = [" (上)", " (中)", " (下)"]
        else:
            vol_suffixes = [f" (第{i + 1}/{num_pages}卷)" for i in range(num_pages)]
        subtitles = [_trim_to_slug_budget(page_title, suffix, 64, 180) for suffix in vol_suffixes]

        chunks = [image_urls[i * limit : (i + 1) * limit] for i in range(num_pages)]
        page_urls: list[str] = []
        for idx, (part_title, chunk) in enumerate(zip(subtitles, chunks, strict=True)):
            img_nodes: list[dict[str, Any]] = [
                {"tag": "figure", "children": [{"tag": "img", "attrs": {"src": url}}]}
                for url in chunk
            ]
            page_url = await self.create_page(session, part_title, img_nodes)
            page_urls.append(page_url)
            if idx < num_pages - 1:
                await asyncio.sleep(0.3)

        self.chapter_page_urls[page_urls[0]] = list(page_urls)

        for idx, (part_title, part_url, chunk) in enumerate(zip(subtitles, page_urls, chunks, strict=True)):
            nav_children: list[Any] = []
            if idx > 0:
                nav_children.append({"tag": "a", "attrs": {"href": page_urls[idx - 1]}, "children": ["⬅️ 上一卷"]})
            if 0 < idx < num_pages - 1:
                nav_children.append("  |  ")
            if idx < num_pages - 1:
                nav_children.append({"tag": "a", "attrs": {"href": page_urls[idx + 1]}, "children": ["➡️ 下一卷"]})
            nav_bar = {"tag": "p", "children": nav_children}
            img_nodes = [
                {"tag": "figure", "children": [{"tag": "img", "attrs": {"src": url}}]}
                for url in chunk
            ]
            # Keep cover figure as the first node on Part 1 so og:description stays clean
            full_nodes = img_nodes + [nav_bar] if idx == 0 else [nav_bar] + img_nodes + [nav_bar]
            try:
                await self.edit_page(session=session, path=part_url, title=part_title, content=full_nodes)
            except Exception as exc:  # noqa: BLE001
                logger.warning("telegraph_chapter_nav_update_failed url=%s error=%s", part_url, exc)

        return page_urls[0]

    async def create_index_page(
        self,
        session: aiohttp.ClientSession,
        manga_title: str,
        authors: tuple[str, ...],
        tags: tuple[str, ...],
        source_id: str,
        chapters: list[dict[str, Any]],
        channel_url: str = "",
        source: str = "jmcomic",
    ) -> str:
        """Create a table of contents / index page for multi-chapter manga."""
        clean_manga = " ".join(str(manga_title or "").split())
        page_title = (
            _trim_to_slug_budget(clean_manga, " - 目录", 64, 180)
            if clean_manga
            else "目录"
        )
        raw_sid = str(source_id).strip()
        display_id = manga_display_id(source, raw_sid)
        source_lower = (source or "jmcomic").lower()
        source_label = GALLERY_SOURCES[source_lower][0] if source_lower in GALLERY_SOURCES else "JMComic"
        nodes: list[dict[str, Any]] = [
            {"tag": "h3", "children": [manga_title]},
            {"tag": "p", "children": [f"📝 作者: {', '.join(authors) if authors else '未知'}"]},
            {"tag": "p", "children": [f"🏷 标签: {', '.join(tags) if tags else '无'}"]},
            {"tag": "p", "children": [f"🆔 漫画ID: {display_id}"]},
            {"tag": "p", "children": [f"📖 来源: {source_label}"]},
        ]
        nodes.append({"tag": "hr"})
        nodes.append({"tag": "h4", "children": ["📖 章节列表"]})

        chapter_items = []
        for ch in chapters:
            url = ch.get("telegraph_url") or "#"
            ordinal = ch.get("ordinal", 1)
            title = ch.get("title", f"第 {ordinal} 话")
            chapter_items.append({
                "tag": "li",
                "children": [
                    {"tag": "a", "attrs": {"href": url}, "children": [f"第 {ordinal} 话: {title}"]},
                ],
            })

        nodes.append({"tag": "ol", "children": chapter_items})

        return await self.create_page(session, page_title, nodes)
