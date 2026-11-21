"""Strict input parsing. Only configured source domains are accepted."""
import re
from urllib.parse import urlparse, urlsplit

from hentai_telegram.domain.models import GALLERY_SOURCES

GALLERY_HOSTS = {"ehentai": "e-hentai.org", "exhentai": "exhentai.org"}


def parse_gallery_reference(reference: str, source: str) -> tuple[str, str]:
    host = GALLERY_HOSTS[source]
    name, _ = GALLERY_SOURCES[source]
    value = reference.strip()
    message = f"请输入 HTTPS {name} 画廊链接，例如 https://{host}/g/123456/0123456789/"
    if re.search(r"[\s\x00-\x1f\x7f]", value):
        raise ValueError(message)
    try:
        parsed = urlsplit(value)
    except ValueError as exc:
        raise ValueError(message) from exc
    match = re.fullmatch(r"/g/([1-9][0-9]{0,15})/([0-9a-f]{10})/?", parsed.path, re.IGNORECASE)
    if parsed.scheme != "https" or parsed.netloc.lower() not in (host, f"{host}:443") or not match:
        raise ValueError(message)
    gallery_id, token = match.groups()
    return gallery_id, f"https://{host}/g/{gallery_id}/{token.lower()}/"


def parse_exhentai_reference(reference: str) -> tuple[str, str]:
    return parse_gallery_reference(reference, "exhentai")


def parse_reference(reference: str, domains: tuple[str, ...] = ()) -> str:
    value = reference.strip()
    if value.lower().startswith("jm") and re.fullmatch(r"[1-9][0-9]{0,15}", value[2:]):
        return value[2:]
    if re.fullmatch(r"[1-9][0-9]{0,15}", value):
        return value

    parsed = urlparse(value)
    if (
        parsed.scheme != "https"
        or not parsed.hostname
        or parsed.username is not None
        or parsed.password is not None
        or parsed.port not in (None, 443)
    ):
        raise ValueError("只支持数字漫画 ID（如 123456 或 JM123456）或 HTTPS 漫画链接")

    if domains and parsed.hostname.lower() not in domains:
        raise ValueError(f"链接域名 {parsed.hostname} 不在白名单配置中")

    match = re.search(r"/(?:album|photo)/([1-9][0-9]{0,15})(?:/|$)", parsed.path)
    if not match:
        raise ValueError("无法从链接解析漫画 ID")
    return match.group(1)
