"""Strict input parsing. Only configured source domains are accepted."""
import re
from urllib.parse import urlparse, urlsplit

from hentai_telegram.domain.models import GALLERY_SOURCES

GALLERY_HOSTS = {"ehentai": "e-hentai.org", "exhentai": "exhentai.org", "nhentai": "nhentai.net"}
GALLERY_ID = r"[1-9][0-9]{0,15}"


def parse_gallery_reference(reference: str, source: str, *, allow_id: bool = True) -> tuple[str, str]:
    host = GALLERY_HOSTS[source]
    name, _ = GALLERY_SOURCES[source]
    value = reference.strip()
    if source == "nhentai":
        pattern = rf"/g/({GALLERY_ID})/?"
        example = f"https://{host}/g/123456/"
        nh_value = value[2:] if allow_id and value.lower().startswith("nh") else value
        if allow_id and re.fullmatch(GALLERY_ID, nh_value):
            return nh_value, f"https://{host}/g/{nh_value}/"
        reference_type = "数字画廊 ID 或 HTTPS" if allow_id else "HTTPS"
    else:
        pattern = rf"/g/({GALLERY_ID})/([0-9a-f]{{10}})/?"
        example = f"https://{host}/g/123456/0123456789/"
        reference_type = "HTTPS"
    message = f"请输入 {name} {reference_type} 画廊链接，例如 {example}"
    if re.search(r"[\s\x00-\x1f\x7f]", value):
        raise ValueError(message)
    try:
        parsed = urlsplit(value)
    except ValueError as exc:
        raise ValueError(message) from exc
    match = re.fullmatch(pattern, parsed.path, re.IGNORECASE)
    if parsed.scheme != "https" or parsed.netloc.lower() not in (host, f"{host}:443") or not match:
        raise ValueError(message)
    return match[1], f"https://{host}{parsed.path.lower().rstrip('/')}/"


def parse_exhentai_reference(reference: str) -> tuple[str, str]:
    return parse_gallery_reference(reference, "exhentai")


def parse_reference(reference: str, domains: tuple[str, ...] = ()) -> str:
    value = reference.strip()
    if value.lower().startswith("jm") and re.fullmatch(r"[1-9][0-9]{0,15}", value[2:]):
        return value[2:]
    if re.fullmatch(r"[1-9][0-9]{0,15}", value):
        return value

    error_msg = "只支持数字漫画 ID（如 123456 或 JM123456）或 HTTPS 漫画链接"
    if re.search(r"[\s\x00-\x1f\x7f]", value):
        raise ValueError(error_msg)
    try:
        parsed = urlparse(value)
        port = parsed.port
    except ValueError as exc:
        raise ValueError(error_msg) from exc
    if (
        parsed.scheme != "https"
        or not parsed.hostname
        or parsed.username is not None
        or parsed.password is not None
        or port not in (None, 443)
    ):
        raise ValueError(error_msg)

    if domains and parsed.hostname.lower() not in domains:
        raise ValueError(f"链接域名 {parsed.hostname} 不在白名单配置中")

    match = re.search(r"/(?:album|photo)/([1-9][0-9]{0,15})(?:/|$)", parsed.path)
    if not match:
        raise ValueError("无法从链接解析漫画 ID")
    return match.group(1)


def looks_like_submission_reference(reference: str) -> bool:
    """Return True if a single-line input looks like a supported manga ID or URL."""
    value = reference.strip()
    if not value:
        return False
    lower = value.lower()
    if re.fullmatch(rf"(?:jm|nh|ex|eh)?{GALLERY_ID}", value, re.IGNORECASE):
        return True
    if lower.startswith(("http://", "https://")):
        return True
    return any(token in lower for token in ("comic", "album", "photo"))


def resolve_submission_reference(
    reference: str,
    *,
    gallery_source: str | None = None,
    domains: tuple[str, ...] = (),
) -> tuple[str, str, str]:
    """Resolve a single reference into (source, source_id, canonical_reference)."""
    value = reference.strip()
    if not value:
        raise ValueError("请输入漫画 ID 或链接")
    if re.search(r"[\s\x00-\x1f\x7f]", value):
        raise ValueError("每行仅支持输入一个漫画 ID 或链接（请换行分隔）")

    if gallery_source in GALLERY_SOURCES:
        source_id, gallery_url = parse_gallery_reference(value, gallery_source)
        return gallery_source, source_id, gallery_url
    if gallery_source == "jmcomic":
        source_id = parse_reference(value, domains)
        return "jmcomic", source_id, source_id
    if gallery_source is not None:
        raise ValueError(f"不支持的数据源: {gallery_source}")

    if "://" in value:
        try:
            hostname = (urlsplit(value).hostname or "").lower()
        except ValueError:
            hostname = ""
        for source, host in GALLERY_HOSTS.items():
            if hostname == host:
                source_id, gallery_url = parse_gallery_reference(value, source, allow_id=False)
                return source, source_id, gallery_url

    if re.fullmatch(rf"nh{GALLERY_ID}", value, re.IGNORECASE):
        source_id, gallery_url = parse_gallery_reference(value, "nhentai", allow_id=True)
        return "nhentai", source_id, gallery_url

    prefix_match = re.fullmatch(rf"(ex|eh){GALLERY_ID}", value, re.IGNORECASE)
    if prefix_match:
        source = "exhentai" if prefix_match[1].lower() == "ex" else "ehentai"
        parse_gallery_reference(value, source, allow_id=False)

    source_id = parse_reference(value, domains)
    return "jmcomic", source_id, source_id
