import asyncio
import ipaddress
import logging
import re
import socket
import ssl
from contextlib import asynccontextmanager
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import urlencode, urljoin, urlsplit

import aiohttp
import requests
from urllib3.exceptions import HTTPError as Urllib3HTTPError

from hentai_telegram.domain.errors import JobError
from hentai_telegram.domain.models import GALLERY_SOURCES, Chapter, Manga, Page, normalize_tags
from hentai_telegram.providers.http_download import stage_downloads, stream_image
from hentai_telegram.providers.reference import GALLERY_HOSTS, parse_gallery_reference

PAGE_PATH = re.compile(r"/s/[0-9a-f]{10}/([1-9][0-9]{0,15})-([1-9][0-9]{0,5})/?", re.IGNORECASE)
MEDIA_DOMAINS = (GALLERY_HOSTS["ehentai"], GALLERY_HOSTS["exhentai"], "ehgt.org", "hath.network")
HTML_LIMIT = 4 * 1024 * 1024
IMAGE_READ_BUFSIZE = 4 * 1024 * 1024
CONTENT_RANGE = re.compile(r"bytes (\d+)-(\d+)/(\d+|\*)", re.IGNORECASE)
RELOAD_TOKEN = re.compile(r"""\bnl\(\s*['"]([a-zA-Z0-9_-]{1,80})['"]\s*\)""")
MAX_RELOADS = 3
RECOVERABLE_IMAGE_ERRORS = frozenset({"NETWORK", "TIMEOUT", "SERVER_ERROR", "IMAGE_SERVER"})
DEFAULT_HEADERS = {
    "User-Agent": (
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) "
        "AppleWebKit/537.36 (KHTML, like Gecko) "
        "Chrome/131.0.0.0 Safari/537.36"
    ),
    "Accept": "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8",
    "Accept-Language": "en-US,en;q=0.9",
}
logger = logging.getLogger(__name__)


def _ssl_context() -> ssl.SSLContext:
    """Build a verifying SSL context tolerant of missing TLS close_notify."""
    context = ssl.create_default_context()
    try:
        import certifi
        context.load_verify_locations(cafile=certifi.where())
    except (ImportError, OSError, ssl.SSLError):
        pass
    context.options |= getattr(ssl, "OP_IGNORE_UNEXPECTED_EOF", 0)
    return context


def _has_ipv4_route() -> bool:
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        sock.connect(("1.1.1.1", 80))
        return True
    except OSError:
        return False
    finally:
        sock.close()


def _fallback_family() -> int:
    """Prefer IPv4 fallback unless an IPv6 proxy endpoint or IPv6-only route is used."""
    try:
        for proxy_info in aiohttp.helpers.proxies_from_env().values():
            host = proxy_info.proxy.host or ""
            try:
                if isinstance(ipaddress.ip_address(host), ipaddress.IPv6Address):
                    return 0
            except ValueError:
                continue
    except (AttributeError, OSError, ValueError):
        pass
    return socket.AF_INET if _has_ipv4_route() else 0


def _iter_requests_chunks(response):
    encoding = response.headers.get("Content-Encoding", "").strip().lower()
    if encoding in {"", "identity"}:
        while chunk := response.raw.read(65536, decode_content=False):
            yield chunk
    else:
        for chunk in response.iter_content(chunk_size=65536):
            if chunk:
                yield chunk


def _describe_network_error(exc: BaseException) -> str:
    """Format a concise, URL-free diagnostic summary for network failures."""
    name = type(exc).__name__
    cause = getattr(exc, "certificate_error", None) or getattr(exc, "os_error", None)
    detail = str(cause) if cause is not None else str(exc)
    detail = re.sub(r"https?://\S+", "[URL]", detail)
    detail = " ".join(detail.split())
    if not detail or detail == name:
        return name
    return f"{name}: {detail[:240]}"


class GalleryHTML(HTMLParser):
    def __init__(self):
        super().__init__()
        self.titles: dict[str, str] = {}
        self.page_count = 0
        self.links: list[str] = []
        self.tags: list[str] = []
        self.artists: list[str] = []
        self.image = ""
        self.reload_token = ""
        self._thumbnail_depth = 0
        self._capture: tuple[str, str] | None = None
        self._text: list[str] = []

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        element_id = attrs.get("id") or ""
        if tag == "div" and (self._thumbnail_depth or element_id == "gdt"):
            self._thumbnail_depth += 1
        elif tag == "h1" and element_id in {"gn", "gj"}:
            self._capture = (tag, element_id)
        elif tag == "td" and "gdt2" in (attrs.get("class") or "").split():
            self._capture = (tag, "page_count")
        elif tag == "a":
            if element_id == "loadfail":
                self._read_reload_token(attrs.get("onclick"))
            elif element_id.startswith("ta_"):
                self._capture = (tag, "artist" if element_id.startswith("ta_artist:") else "tag")
            elif self._thumbnail_depth and attrs.get("href"):
                self.links.append(attrs["href"])
        elif tag == "img" and element_id == "img":
            self.image = attrs.get("src") or ""
            self._read_reload_token(attrs.get("onerror"))

    def _read_reload_token(self, script):
        match = RELOAD_TOKEN.search(script or "")
        if match:
            self.reload_token = match[1]

    def handle_data(self, data):
        if self._capture:
            self._text.append(data)

    def handle_endtag(self, tag):
        if tag == "div" and self._thumbnail_depth:
            self._thumbnail_depth -= 1
        if not self._capture or tag != self._capture[0]:
            return
        key = self._capture[1]
        value = " ".join("".join(self._text).split())
        self._capture = None
        self._text.clear()
        if key == "page_count":
            match = re.fullmatch(r"([1-9][0-9]{0,6}) pages?", value, re.IGNORECASE)
            if match:
                self.page_count = int(match[1])
        elif key in {"tag", "artist"}:
            self.tags.append(value)
            if key == "artist":
                self.artists.append(value)
        else:
            self.titles[key] = value


def _page_link(link: str, base: str, host: str) -> tuple[str, re.Match] | None:
    try:
        url = urlsplit(urljoin(base, link))
    except ValueError:
        return None
    match = PAGE_PATH.fullmatch(url.path)
    if url.scheme == "https" and url.netloc.lower() in (host, f"{host}:443") and match:
        return f"https://{host}{url.path}", match
    return None


def _media_url(url: str) -> str | None:
    try:
        parsed = urlsplit(url)
        host = parsed.hostname or ""
        port = parsed.port
    except ValueError:
        return None
    if (
        parsed.scheme != "https"
        or parsed.username is not None
        or not any(host == domain or host.endswith(f".{domain}") for domain in MEDIA_DOMAINS)
        or (port not in (None, 443) and not host.endswith(".hath.network"))
    ):
        return None
    return url


class EHentaiProvider:
    source = "ehentai"
    cookie_header = ""
    access_hint = "请检查链接和画廊访问权限"

    def __init__(self, timeout: int, max_pages: int):
        self.timeout = aiohttp.ClientTimeout(
            total=timeout, sock_connect=min(timeout, 15), sock_read=min(timeout, 45),
        )
        self.max_pages = max_pages
        self.host = GALLERY_HOSTS[self.source]
        self.name, _ = GALLERY_SOURCES[self.source]

    def _error(self, code, message):
        return JobError(f"{self.source.upper()}_{code}", f"{self.name} {message}")

    def _build_session(self, *, family: int = 0, force_close: bool = False) -> aiohttp.ClientSession:
        connector = aiohttp.TCPConnector(
            ssl=_ssl_context(),
            family=family,
            force_close=force_close,
        )
        return aiohttp.ClientSession(
            timeout=self.timeout,
            cookie_jar=aiohttp.DummyCookieJar(),
            connector=connector,
            headers=DEFAULT_HEADERS,
            trust_env=True,
            read_bufsize=IMAGE_READ_BUFSIZE,
        )

    def _session(self) -> aiohttp.ClientSession:
        return self._build_session()

    def _check_http_status(self, status: int, *, stage: str, host: str | None) -> None:
        site = stage in {"gallery", "reader"}
        if status != 200:
            logger.warning("gallery_http_error source=%s stage=%s host=%s status=%s",
                           self.source, stage, host, status)
        if status == 509:
            raise self._error("QUOTA", "图片配额已用完")
        if status == 429:
            raise JobError("RATE_LIMIT", f"{self.name} 请求被限流，请稍后重试", True)
        if status >= 500:
            raise JobError("SERVER_ERROR", f"{self.name} 服务暂时不可用", True)
        if site and (300 <= status < 400 or status in {401, 403}):
            raise self._error("ACCESS", f"拒绝访问，{self.access_hint}")
        if site and status in {404, 410}:
            raise self._error("NOT_FOUND", "画廊或图片页面不存在")
        if not site and status in {403, 404, 410}:
            raise JobError("IMAGE_SERVER", f"{self.name} 图片服务器返回 HTTP {status}", True)
        if status != 200:
            raise self._error("HTTP", "返回了意外的 HTTP 状态")

    async def _with_fallback(self, session, operation):
        """Retry transient network/timeout failures once on a fresh IPv4 connection."""
        try:
            return await operation(session)
        except JobError as exc:
            if exc.code not in {"NETWORK", "TIMEOUT"} or not isinstance(session, aiohttp.ClientSession):
                raise
            family = _fallback_family()
            logger.info(
                "gallery_connection_fallback source=%s family=%s code=%s",
                self.source, family, exc.code,
            )
            async with self._build_session(family=family, force_close=True) as fb_session:
                return await operation(fb_session)

    @asynccontextmanager
    async def _get(self, session, url, *, stage, referer=None):
        site = stage != "image"
        headers = {"Cookie": self.cookie_header} if site and self.cookie_header else {}
        if referer:
            headers["Referer"] = referer
        try:
            async with session.get(url, headers=headers, allow_redirects=False) as response:
                self._check_http_status(response.status, stage=stage, host=urlsplit(url).hostname)
                yield response
        except (TimeoutError, aiohttp.ClientError) as exc:
            detail = _describe_network_error(exc)
            logger.warning("gallery_network_error source=%s stage=%s host=%s error=%s detail=%s",
                           self.source, stage, urlsplit(url).hostname, type(exc).__name__, detail)
            label = {"gallery": "画廊页", "reader": "阅读页", "image": "图片服务器"}[stage]
            if isinstance(exc, TimeoutError):
                raise JobError("TIMEOUT", f"{self.name} {label}请求超时 ({detail})", True) from None
            raise JobError("NETWORK", f"{self.name} {label}连接失败 ({detail})", True) from None

    async def _html(self, session, url, *, stage="gallery") -> GalleryHTML:
        async def _read_html(active_session) -> GalleryHTML:
            async with self._get(active_session, url, stage=stage) as response:
                if response.content_type not in {"text/html", "application/xhtml+xml"}:
                    raise self._error("ACCESS", f"页面不可读，{self.access_hint}")
                data = bytearray()
                async for chunk in response.content.iter_chunked(65536):
                    data.extend(chunk)
                    if len(data) > HTML_LIMIT:
                        raise JobError("SIZE_LIMIT", f"{self.name} 页面超出大小限制")
            parser = GalleryHTML()
            parser.feed(data.decode("utf-8", errors="replace"))
            parser.close()
            return parser

        return await self._with_fallback(session, _read_html)

    def _check_gallery(self, html: GalleryHTML):
        if not html.page_count or not any(html.titles.values()):
            raise self._error("GALLERY", f"画廊信息不可读，{self.access_hint}")
        if html.page_count > self.max_pages:
            raise JobError("PAGE_LIMIT", f"{self.name} 画廊页数超出限制")

    async def get_manga(self, reference: str) -> Manga:
        gallery_id, url = parse_gallery_reference(reference, self.source)
        async with self._session() as session:
            html = await self._html(session, url)
        self._check_gallery(html)
        title = html.titles.get("gn") or html.titles["gj"]
        return Manga(
            self.source, gallery_id, title, authors=normalize_tags(html.artists),
            chapters=(Chapter(url, 1, "全本"),), tags=normalize_tags(html.tags),
        )

    async def get_pages(self, chapter_id: str) -> tuple[Page, ...]:
        gallery_id, url = parse_gallery_reference(chapter_id, self.source)
        pages: dict[int, Page] = {}
        async with self._session() as session:
            html = await self._html(session, url)
            self._check_gallery(html)
            count = html.page_count
            for index in range(count):
                if index:
                    html = await self._html(session, f"{url}?p={index}")
                before = len(pages)
                for href in html.links:
                    link = _page_link(href, url, self.host)
                    if link and link[1][1] == gallery_id:
                        number = int(link[1][2])
                        if number <= count:
                            pages.setdefault(number, Page(number, link[0]))
                if len(pages) == count:
                    return tuple(pages[number] for number in range(1, count + 1))
                if len(pages) == before:
                    break
        raise self._error("PAGES", "画廊页清单不完整")

    async def _download(self, session, page: Page, destination: Path, max_bytes: int) -> int:
        link = _page_link(page.url, f"https://{self.host}/", self.host)
        if not link or int(link[1][2]) != page.number:
            raise self._error("IMAGE", "图片页面地址无效")
        page_url = link[0]
        html = await self._html(session, page_url, stage="reader")
        seen_tokens: set[str] = set()
        reloads = 0
        while True:
            try:
                return await self._fetch_image(session, html, page_url, destination, max_bytes)
            except JobError as exc:
                if (
                    exc.code not in RECOVERABLE_IMAGE_ERRORS
                    or not html.reload_token
                    or html.reload_token in seen_tokens
                    or reloads >= MAX_RELOADS
                ):
                    if reloads:
                        raise JobError(
                            exc.code,
                            f"第 {page.number} 页重载后仍失败，{exc}",
                            exc.retryable,
                            exc.delay,
                        ) from None
                    raise
                seen_tokens.add(html.reload_token)
                reloads += 1
                logger.info(
                    "gallery_image_reload source=%s page=%s attempt=%s code=%s",
                    self.source, page.number, reloads, exc.code,
                )
                reload_url = f"{page_url}?{urlencode({'nl': html.reload_token})}"
                try:
                    html = await self._html(session, reload_url, stage="reader")
                except JobError as reload_exc:
                    raise JobError(
                        reload_exc.code,
                        f"第 {page.number} 页重载后仍失败，{reload_exc}",
                        reload_exc.retryable,
                        reload_exc.delay,
                    ) from None

    async def _fetch_image(self, session, html, page_url, destination, max_bytes):
        if not html.image:
            raise self._error("IMAGE", "页面未提供图片，请检查权限和图片配额")
        try:
            image_url = _media_url(urljoin(page_url, html.image))
        except ValueError:
            image_url = None
        if image_url is None:
            raise self._error("IMAGE", "返回的图片地址无效或域名不受支持")
        if urlsplit(image_url).path.lower().endswith("/509.gif"):
            raise self._error("QUOTA", "图片配额已用完")

        async def _stream(active_session) -> int:
            try:
                async with self._get(active_session, image_url, stage="image", referer=page_url) as response:
                    return await stream_image(response, destination, max_bytes, self.name)
            except BaseException:
                destination.unlink(missing_ok=True)
                raise

        try:
            return await self._with_fallback(session, _stream)
        except JobError as exc:
            if exc.code not in {"NETWORK", "TIMEOUT"} or not isinstance(session, aiohttp.ClientSession):
                raise
            logger.info(
                "gallery_requests_fallback source=%s host=%s code=%s",
                self.source, urlsplit(image_url).hostname, exc.code,
            )
            return await asyncio.to_thread(
                self._download_image_requests, image_url, page_url, destination, max_bytes,
            )

    def _download_image_requests(self, image_url: str, page_url: str, destination: Path, max_bytes: int) -> int:
        """Download an image with requests/urllib3, resuming partial Range transfers when supported."""
        connect_timeout = self.timeout.sock_connect or 15
        read_timeout = self.timeout.sock_read or 45
        headers = {**DEFAULT_HEADERS, "Referer": page_url, "Accept-Encoding": "identity"}
        host = urlsplit(image_url).hostname
        received = 0
        for attempt in range(3):
            before = received
            req_headers = dict(headers)
            mode = "wb"
            expected_total: int | None = None
            if received > 0:
                req_headers["Range"] = f"bytes={received}-"
            try:
                with requests.get(
                    image_url,
                    headers=req_headers,
                    stream=True,
                    allow_redirects=False,
                    timeout=(connect_timeout, read_timeout),
                ) as response:
                    status = response.status_code
                    if received > 0 and status == 206:
                        content_range = response.headers.get("Content-Range", "").strip()
                        match = CONTENT_RANGE.fullmatch(content_range)
                        if not match or int(match[1]) != received or int(match[2]) < received:
                            raise JobError("NETWORK", f"{self.name} 图片服务器返回了无效的断点续传范围", True)
                        if match[3] != "*":
                            expected_total = int(match[3])
                            if expected_total > max_bytes:
                                raise JobError("SIZE_LIMIT", f"{self.name} 图片超出下载大小限制")
                        mode = "ab"
                    else:
                        self._check_http_status(status, stage="image_fallback", host=host)
                        received = 0
                        before = 0
                        raw_length = response.headers.get("Content-Length")
                        if raw_length is not None and raw_length.strip().isdigit():
                            expected_total = int(raw_length.strip())
                            if expected_total > max_bytes:
                                raise JobError("SIZE_LIMIT", f"{self.name} 图片超出下载大小限制")

                    with destination.open(mode) as file:
                        for chunk in _iter_requests_chunks(response):
                            received += len(chunk)
                            if received > max_bytes:
                                raise JobError("SIZE_LIMIT", f"{self.name} 图片超出下载大小限制")
                            file.write(chunk)
                    if expected_total is not None and received < expected_total:
                        raise requests.exceptions.ChunkedEncodingError(
                            f"IncompleteRead({received} bytes read, {expected_total - received} more expected)"
                        )
                    return received
            except JobError:
                destination.unlink(missing_ok=True)
                raise
            except (requests.RequestException, Urllib3HTTPError) as exc:
                detail = _describe_network_error(exc)
                logger.warning(
                    "gallery_network_error source=%s stage=image_fallback host=%s error=%s detail=%s",
                    self.source, host, type(exc).__name__, detail,
                )
                if attempt == 2 or received <= before:
                    destination.unlink(missing_ok=True)
                    if isinstance(exc, requests.Timeout) or "timeout" in type(exc).__name__.lower():
                        raise JobError("TIMEOUT", f"{self.name} 图片服务器请求超时 ({detail})", True) from None
                    raise JobError("NETWORK", f"{self.name} 图片服务器连接失败 ({detail})", True) from None
        destination.unlink(missing_ok=True)
        raise JobError("NETWORK", f"{self.name} 图片服务器连接失败", True)

    async def download(self, page: Page, destination: Path, max_bytes: int):
        async with self._session() as session:
            await self._download(session, page, destination, max_bytes)

    async def download_batch(self, pages, stage, max_bytes, max_pixels, budget):
        async with self._session() as session:
            await stage_downloads(
                self._download, session, pages, stage, max_bytes, max_pixels, budget, self.name,
            )
