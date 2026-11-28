import asyncio
import json
import logging
import os
import re
import tempfile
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
    ):
        self.api_url = api_url.rstrip("/")
        self.upload_url = upload_url.strip() or "https://catbox.moe/user/api.php"
        self.access_token = access_token.strip()
        self.author_name = author_name
        self.author_url = author_url
        self.token_file = token_file
        self.catbox_userhash = catbox_userhash.strip()
        self.s3_client = s3_client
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
        ext = image_path.suffix.lower()
        content_type = {
            ".jpg": "image/jpeg",
            ".jpeg": "image/jpeg",
            ".png": "image/png",
            ".webp": "image/webp",
            ".gif": "image/gif",
        }.get(ext, "image/jpeg")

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
        ext = image_path.suffix.lower()
        content_type = {
            ".jpg": "image/jpeg",
            ".jpeg": "image/jpeg",
            ".png": "image/png",
            ".webp": "image/webp",
            ".gif": "image/gif",
        }.get(ext, "image/jpeg")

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
                        except Exception:  # noqa: BLE001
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

    async def create_page(
        self,
        session: aiohttp.ClientSession,
        title: str,
        content: list[dict[str, Any]],
        author_name: str = "",
        author_url: str = "",
    ) -> str:
        token = await self.ensure_token(session)
        payload = {
            "access_token": token,
            "title": title[:250] or "Manga",
            "author_name": (author_name or self.author_name)[:128],
            "author_url": (author_url or self.author_url)[:512],
            "content": json.dumps(content, ensure_ascii=False),
            "return_content": False,
        }

        for attempt in range(3):
            try:
                async with session.post(
                    f"{self.api_url}/createPage",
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
                        raise TelegraphError(f"发布页面响应无效: {exc}") from exc
                    if not isinstance(data, dict) or not data.get("ok"):
                        error_msg = str(data.get("error", "未知错误")) if isinstance(data, dict) else "响应格式无效"
                        wait_sec = _flood_wait_seconds(error_msg, attempt)
                        if wait_sec is not None and attempt < 2:
                            logger.info("telegraph_create_flood_wait wait=%s", wait_sec)
                            await asyncio.sleep(wait_sec)
                            continue
                        raise TelegraphError(f"发布页面失败: {error_msg}", retryable="FLOOD_WAIT" in error_msg.upper())
                    return data["result"]["url"]
            except (TimeoutError, aiohttp.ClientError) as exc:
                if attempt == 2:
                    raise TelegraphError(f"发布页面网络失败: {exc}") from exc
                await asyncio.sleep(1 + attempt)

        raise TelegraphError("发布页面重试耗尽")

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

        for attempt in range(3):
            try:
                async with session.post(
                    f"{self.api_url}/editPage",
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
                        raise TelegraphError(f"编辑页面响应无效: {exc}") from exc
                    if not isinstance(data, dict) or not data.get("ok"):
                        error_msg = str(data.get("error", "未知错误")) if isinstance(data, dict) else "响应格式无效"
                        if any(err in error_msg for err in ("PAGE_NOT_FOUND", "ACCESS_DENIED", "PAGE_SAVE_FAILED")):
                            logger.warning("edit_telegraph_page_skipped path=%s error=%s", clean_path, error_msg)
                            return False
                        wait_sec = _flood_wait_seconds(error_msg, attempt)
                        if wait_sec is not None and attempt < 2:
                            logger.info("telegraph_flood_wait path=%s wait=%s", clean_path, wait_sec)
                            await asyncio.sleep(wait_sec)
                            continue
                        raise TelegraphError(f"编辑页面失败: {error_msg}")
                    return True
            except (TimeoutError, aiohttp.ClientError) as exc:
                if attempt == 2:
                    raise TelegraphError(f"编辑页面网络失败: {exc}") from exc
                await asyncio.sleep(1 + attempt)

        raise TelegraphError("编辑页面重试耗尽")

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
        page_title = f"{manga_title} - 第{ordinal}话 {chapter_title}".strip()
        nodes: list[dict[str, Any]] = [
            {
                "tag": "figure",
                "children": [{"tag": "img", "attrs": {"src": url}}],
            }
            for url in image_urls
        ]

        return await self.create_page(session, page_title, nodes)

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
        page_title = f"{manga_title} - 目录".strip()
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
