import json
import re
from contextlib import asynccontextmanager
from pathlib import Path
from urllib.parse import urlsplit

import aiohttp

from hentai_telegram.domain.errors import JobError
from hentai_telegram.domain.models import Chapter, Manga, Page, normalize_tags
from hentai_telegram.providers.http_download import stage_downloads, stream_image
from hentai_telegram.providers.reference import GALLERY_HOSTS, parse_gallery_reference

SITE = f"https://{GALLERY_HOSTS['nhentai']}"
API = f"{SITE}/api/v2"
USER_AGENT = "Hentai-Telegram/1.0 (https://github.com/oKafuChino/Hentai-Telegram)"
JSON_LIMIT = 4 * 1024 * 1024
IMAGE_PATH = re.compile(r"/?(?:[a-z0-9_-]+/)*[a-z0-9_.-]+\.(?:jpe?g|png|webp|gif)", re.ASCII | re.IGNORECASE)
IMAGE_SERVER = re.compile(r"i[0-9]*\.nhentai\.net(?::443)?", re.ASCII | re.IGNORECASE)


def _cdn_origin(server: str) -> str | None:
    try:
        parsed = urlsplit(server)
    except ValueError:
        return None
    if (
        parsed.scheme == "https"
        and IMAGE_SERVER.fullmatch(parsed.netloc)
        and parsed.path in {"", "/"}
        and not (parsed.query or parsed.fragment)
    ):
        return f"https://{parsed.netloc.lower()}"
    return None


class NHentaiProvider:
    source = "nhentai"

    def __init__(self, timeout: int, max_pages: int, *, api_key: str = ""):
        self.timeout = aiohttp.ClientTimeout(
            total=timeout, sock_connect=min(timeout, 15), sock_read=min(timeout, 45),
        )
        self.max_pages = max_pages
        self.api_key = api_key

    def _session(self) -> aiohttp.ClientSession:
        return aiohttp.ClientSession(
            timeout=self.timeout, cookie_jar=aiohttp.DummyCookieJar(), trust_env=True,
        )

    @asynccontextmanager
    async def _get(self, session, url: str, *, api: bool):
        headers = {"User-Agent": USER_AGENT}
        if api:
            headers["Accept"] = "application/json"
            if self.api_key:
                headers["Authorization"] = f"Key {self.api_key}"
        else:
            headers["Referer"] = f"{SITE}/"
        try:
            async with session.get(url, headers=headers, allow_redirects=False) as response:
                status = response.status
                if status == 429:
                    retry_after = response.headers.get("Retry-After", "").strip()
                    delay = min(int(retry_after), 86400) if re.fullmatch(r"[0-9]{1,8}", retry_after) else 0
                    raise JobError("RATE_LIMIT", "nHentai 请求被限流，请稍后重试", True, delay)
                if status >= 500:
                    raise JobError("SERVER_ERROR", "nHentai 服务暂时不可用", True)
                if status in {401, 403} or 300 <= status < 400:
                    hint = "，请检查 NHENTAI_API_KEY 和访问权限" if api else ""
                    raise JobError("NHENTAI_ACCESS", f"nHentai 拒绝访问{hint}")
                if status in {404, 410}:
                    raise JobError("NHENTAI_NOT_FOUND", "nHentai 画廊或图片不存在")
                if status != 200:
                    raise JobError("NHENTAI_HTTP", f"nHentai 返回了意外的 HTTP 状态 {status}")
                yield response
        except TimeoutError:
            raise JobError("TIMEOUT", "nHentai 请求超时", True) from None
        except aiohttp.ClientError:
            raise JobError("NETWORK", "nHentai 网络连接失败", True) from None

    async def _json(self, session, endpoint: str) -> dict:
        async with self._get(session, f"{API}/{endpoint}", api=True) as response:
            if response.content_type != "application/json":
                raise JobError("NHENTAI_API", "nHentai API 未返回 JSON 数据")
            body = bytearray()
            async for chunk in response.content.iter_chunked(65536):
                body.extend(chunk)
                if len(body) > JSON_LIMIT:
                    raise JobError("SIZE_LIMIT", "nHentai API 响应超出大小限制")
        try:
            result = json.loads(body)
        except (ValueError, RecursionError):
            raise JobError("NHENTAI_API", "nHentai API 返回的 JSON 数据无效") from None
        if not isinstance(result, dict):
            raise JobError("NHENTAI_API", "nHentai API 返回的数据格式无效")
        return result

    async def _gallery(self, session, gallery_id: str) -> dict:
        gallery = await self._json(session, f"galleries/{gallery_id}")
        count = gallery.get("num_pages")
        if type(gallery.get("id")) is not int or str(gallery["id"]) != gallery_id:
            raise JobError("NHENTAI_GALLERY", "nHentai 返回了不匹配的画廊编号")
        if type(count) is not int or not 0 < count <= self.max_pages:
            raise JobError("PAGE_LIMIT", "nHentai 画廊页数超出限制或为空")
        return gallery

    async def get_manga(self, reference: str) -> Manga:
        gallery_id, gallery_url = parse_gallery_reference(reference, self.source)
        async with self._session() as session:
            gallery = await self._gallery(session, gallery_id)
        titles = gallery.get("title")
        if not isinstance(titles, dict):
            raise JobError("NHENTAI_GALLERY", "nHentai 画廊缺少标题")
        title = next((text.strip() for key in ("japanese", "english", "pretty")
                      if isinstance(text := titles.get(key), str) and text.strip()), None)
        if title is None:
            raise JobError("NHENTAI_GALLERY", "nHentai 画廊缺少标题")
        tags = gallery.get("tags")
        tags = [tag for tag in tags if isinstance(tag, dict)] if isinstance(tags, list) else []
        return Manga(
            self.source, gallery_id, title,
            authors=normalize_tags([tag.get("name") for tag in tags if tag.get("type") == "artist"]),
            chapters=(Chapter(gallery_url, 1, "全本"),),
            tags=normalize_tags([tag.get("name") for tag in tags]),
        )

    async def get_pages(self, chapter_id: str) -> tuple[Page, ...]:
        gallery_id, _ = parse_gallery_reference(chapter_id, self.source)
        async with self._session() as session:
            gallery = await self._gallery(session, gallery_id)
            cdn = await self._json(session, "cdn")
        servers = cdn.get("image_servers")
        if not isinstance(servers, list):
            raise JobError("NHENTAI_CDN", "nHentai 未返回可用的图片服务器")
        origin = next((base for server in servers if isinstance(server, str)
                       and (base := _cdn_origin(server))), None)
        if origin is None:
            raise JobError("NHENTAI_CDN", "nHentai 未返回可用的图片服务器")

        entries = gallery.get("pages")
        count = gallery["num_pages"]
        if not isinstance(entries, list) or len(entries) != count:
            raise JobError("NHENTAI_PAGES", "nHentai 画廊页清单不完整")
        pages = {}
        for entry in entries:
            number = entry.get("number") if isinstance(entry, dict) else None
            if type(number) is not int or not 1 <= number <= count or number in pages:
                raise JobError("NHENTAI_PAGES", "nHentai 图片页码无效或重复")
            path = entry.get("path")
            if (
                not isinstance(path, str)
                or not IMAGE_PATH.fullmatch(path)
                or any(part in {".", ".."} for part in path.split("/"))
            ):
                raise JobError("NHENTAI_PAGES", "nHentai 返回的图片路径无效")
            pages[number] = Page(number, f"{origin}/{path.lstrip('/')}")
        return tuple(pages[number] for number in range(1, count + 1))

    async def _download(self, session, page: Page, destination: Path, max_bytes: int) -> int:
        try:
            url = urlsplit(page.url)
        except ValueError:
            raise JobError("NHENTAI_IMAGE", "nHentai 图片地址无效") from None
        origin = _cdn_origin(f"{url.scheme}://{url.netloc}")
        if not origin or not IMAGE_PATH.fullmatch(url.path) or url.query or url.fragment:
            raise JobError("NHENTAI_IMAGE", "nHentai 图片地址无效")
        async with self._get(session, f"{origin}{url.path}", api=False) as response:
            return await stream_image(response, destination, max_bytes, "nHentai")

    async def download(self, page: Page, destination: Path, max_bytes: int) -> None:
        async with self._session() as session:
            await self._download(session, page, destination, max_bytes)

    async def download_batch(self, pages, stage, max_bytes, max_pixels, budget):
        async with self._session() as session:
            await stage_downloads(
                self._download, session, pages, stage, max_bytes, max_pixels, budget, "nHentai",
            )
