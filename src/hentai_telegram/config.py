from __future__ import annotations

import json
import math
import os
import re
import sys
from dataclasses import dataclass, field
from urllib.parse import urlsplit


def _int(name: str, default: int) -> int:
    value = os.getenv(name)
    return default if value in (None, "") else int(value)


def _bool(name: str, default: bool) -> bool:
    value = os.getenv(name)
    if value is None or value == "":
        return default
    return value.strip().lower() in {"true", "1", "yes"}


def _float(name: str, default: float, *, low: float | None = None, high: float | None = None) -> float:
    raw = os.getenv(name)
    if raw is None or raw == "":
        value = default
    else:
        try:
            value = float(raw)
        except ValueError:
            value = default
        if not math.isfinite(value):
            value = default
    if low is not None:
        value = max(low, value)
    if high is not None:
        value = min(high, value)
    return value


_WORKER_SOURCE_ALIASES = {
    "jm": "jmcomic",
    "jmcomic": "jmcomic",
    "ex": "exhentai",
    "exhentai": "exhentai",
    "eh": "ehentai",
    "ehentai": "ehentai",
    "nh": "nhentai",
    "nhentai": "nhentai",
}
VALID_WORKER_SOURCES = ("jmcomic", "exhentai", "ehentai", "nhentai")
VALID_DISPATCH_POLICIES = frozenset({"affinity", "strict", "fifo"})


def normalize_worker_sources(raw: str | list[str] | tuple[str, ...] | None) -> tuple[str, ...]:
    if raw is None:
        return VALID_WORKER_SOURCES
    if isinstance(raw, str):
        items = [part.strip().lower() for part in raw.split(",") if part.strip()]
    else:
        items = [str(part).strip().lower() for part in raw if str(part).strip()]
    if not items:
        return VALID_WORKER_SOURCES
    result: list[str] = []
    for item in items:
        mapped = _WORKER_SOURCE_ALIASES.get(item)
        if not mapped:
            raise ValueError(f"不支持的图源能力: {item}")
        if mapped not in result:
            result.append(mapped)
    return tuple(result)


@dataclass(frozen=True, slots=True)
class Settings:
    telegram_bot_token: str = field(repr=False)
    allowed_user_ids: frozenset[int]
    telegram_channel_id: str
    database_url: str = "sqlite+aiosqlite:///./data/app/hentai_telegram.db"
    storage_root: str = "/storage"
    download_concurrency: int = 2
    retry_max_attempts: int = 3
    min_free_space_gb: int = 2
    resume_free_space_gb: int = 5
    disk_space_check_enabled: bool = False
    provider_command: str = ""
    provider_domains: tuple[str, ...] = ()
    update_command: str = ""
    exhentai_cookie: str = field(default="", repr=False)
    operation_timeout: int = 300
    max_page_bytes: int = 30 * 1024 * 1024
    max_pixels: int = 50_000_000
    max_chapter_pages: int = 2000
    max_task_bytes: int = 10 * 1024**3
    telegraph_api_url: str = "https://api.telegra.ph"
    telegraph_upload_url: str = "https://catbox.moe/user/api.php"
    telegraph_access_token: str = field(default="", repr=False)
    telegraph_author_name: str = "Hentai-Telegram"
    telegraph_author_url: str = ""
    telegraph_max_images_per_page: int = 100
    telegraph_cover_jpeg: bool = True
    telegraph_publish_delay: float = 15.0
    telegram_cache_chat_id: str = ""
    instant_view_prewarm_delay: float = 3.0
    catbox_userhash: str = field(default="", repr=False)
    s3_endpoint_url: str = ""
    s3_bucket_name: str = ""
    s3_access_key_id: str = field(default="", repr=False)
    s3_secret_access_key: str = field(default="", repr=False)
    s3_public_url: str = ""
    s3_region_name: str = "auto"
    s3_key_prefix: str = "manga/"
    image_format: str = "WEBP"
    image_optimize_enabled: bool = True
    image_jpeg_quality: int = 85
    image_max_width: int = 1600
    image_min_compress_bytes: int = 100 * 1024
    max_width_bw: int = 1280
    max_width_color: int = 1440
    max_slice_height: int = 2400
    quality_bw: int = 75
    quality_color: int = 80
    grayscale_threshold: float = 3.5
    nhentai_api_key: str = field(default="", repr=False)
    miniapp_enabled: bool = False
    miniapp_host: str = "127.0.0.1"
    miniapp_port: int = 8080
    miniapp_public_url: str = ""
    miniapp_init_data_ttl: int = 86400
    miniapp_send_bot_notifications: bool = True
    multi_node_enabled: bool = False
    local_worker_enabled: bool = True
    worker_api_enabled: bool = False
    node_lease_seconds: int = 120
    node_heartbeat_interval: int = 20
    node_dispatch_policy: str = "affinity"

    @classmethod
    def from_env(cls) -> Settings:
        token = os.getenv("TELEGRAM_BOT_TOKEN", "").strip()
        users = os.getenv("TELEGRAM_ALLOWED_USER_IDS", "").strip()
        channel = os.getenv("TELEGRAM_CHANNEL_ID", "").strip()
        if not token or token == "replace-me":
            raise ValueError("TELEGRAM_BOT_TOKEN 必须配置")
        if not users:
            raise ValueError("TELEGRAM_ALLOWED_USER_IDS 必须配置至少一个管理员数字 ID")
        try:
            allowed = frozenset(int(item.strip()) for item in users.split(",") if item.strip())
        except ValueError as exc:
            raise ValueError("TELEGRAM_ALLOWED_USER_IDS 必须是逗号分隔的数字 ID") from exc
        if not allowed or any(u <= 0 for u in allowed):
            raise ValueError("TELEGRAM_ALLOWED_USER_IDS 必须包含正整数 ID")

        minimum = _int("MIN_FREE_SPACE_GB", 2)
        resume = _int("RESUME_FREE_SPACE_GB", 5)
        if minimum < 0 or resume <= minimum:
            raise ValueError("RESUME_FREE_SPACE_GB 必须大于 MIN_FREE_SPACE_GB")

        raw_upload = os.getenv("TELEGRAPH_UPLOAD_URL", "").strip()
        if not raw_upload or raw_upload.rstrip("/") == "https://telegra.ph/upload":
            upload_url = "https://catbox.moe/user/api.php"
        else:
            upload_url = raw_upload

        r2_acc = os.getenv("R2_ACCOUNT_ID", "").strip()
        r2_default_ep = f"https://{r2_acc}.r2.cloudflarestorage.com" if r2_acc else ""
        s3_endpoint = (
            os.getenv("S3_ENDPOINT_URL")
            or os.getenv("R2_ENDPOINT_URL")
            or os.getenv("B2_ENDPOINT_URL")
            or r2_default_ep
        ).strip()
        s3_bucket = (
            os.getenv("S3_BUCKET_NAME")
            or os.getenv("R2_BUCKET_NAME")
            or os.getenv("B2_BUCKET_NAME")
            or ""
        ).strip()
        s3_key_id = (
            os.getenv("S3_ACCESS_KEY_ID")
            or os.getenv("R2_ACCESS_KEY_ID")
            or os.getenv("B2_KEY_ID")
            or ""
        ).strip()
        s3_secret = (
            os.getenv("S3_SECRET_ACCESS_KEY")
            or os.getenv("R2_SECRET_ACCESS_KEY")
            or os.getenv("B2_APPLICATION_KEY")
            or ""
        ).strip()
        s3_public = (
            os.getenv("S3_PUBLIC_URL")
            or os.getenv("R2_PUBLIC_URL")
            or os.getenv("R2_CUSTOM_DOMAIN")
            or os.getenv("B2_PUBLIC_URL")
            or ""
        ).strip()
        s3_region = (
            os.getenv("S3_REGION_NAME")
            or os.getenv("R2_REGION_NAME")
            or os.getenv("B2_REGION_NAME")
            or "auto"
        ).strip() or "auto"
        s3_prefix = (
            os.getenv("S3_KEY_PREFIX")
            or os.getenv("R2_KEY_PREFIX")
            or "manga/"
        ).strip()

        opt_enabled = os.getenv("IMAGE_OPTIMIZE_ENABLED", "true").lower() in {"true", "1", "yes"}
        img_format = os.getenv("IMAGE_FORMAT", "WEBP").strip().upper() or "WEBP"
        if img_format == "JPG":
            img_format = "JPEG"
        jpeg_quality = _int("IMAGE_JPEG_QUALITY", 85)
        max_width = _int("IMAGE_MAX_WIDTH", 1600)
        min_bytes = _int("IMAGE_MIN_COMPRESS_BYTES", 100 * 1024)
        max_w_bw = _int("MAX_WIDTH_BW", 1280)
        max_w_color = _int("MAX_WIDTH_COLOR", 1440)
        max_slice_h = max(0, _int("MAX_SLICE_HEIGHT", 2400))
        q_bw = _int("QUALITY_BW", 75)
        q_color = _int("QUALITY_COLOR", 80)
        gray_th = _float("GRAYSCALE_THRESHOLD", 3.5, low=0.0)
        telegraph_max_images = _int("TELEGRAPH_MAX_IMAGES_PER_PAGE", 100)
        telegraph_cover_jpeg = os.getenv("TELEGRAPH_COVER_JPEG", "true").lower() in {"true", "1", "yes"}
        publish_delay = _float("TELEGRAPH_PUBLISH_DELAY", 15.0, low=0.0, high=120.0)
        cache_chat_id = (os.getenv("TELEGRAM_CACHE_CHAT_ID") or os.getenv("TG_CACHE_CHAT_ID") or "").strip()
        prewarm_delay = _float("INSTANT_VIEW_PREWARM_DELAY", 3.0, low=0.0, high=15.0)
        miniapp_enabled = os.getenv("MINIAPP_ENABLED", "false").lower() in {"true", "1", "yes"}
        miniapp_host = os.getenv("MINIAPP_HOST", "127.0.0.1").strip() or "127.0.0.1"
        miniapp_port = _int("MINIAPP_PORT", 8080)
        miniapp_public_url = os.getenv("MINIAPP_PUBLIC_URL", "").strip().rstrip("/")
        miniapp_init_data_ttl = _int("MINIAPP_INIT_DATA_TTL", 86400)
        miniapp_send_bot_notifications = (
            os.getenv("MINIAPP_SEND_BOT_NOTIFICATIONS", "true").lower() in {"true", "1", "yes"}
        )
        multi_node_enabled = _bool("MULTI_NODE_ENABLED", False)
        local_worker_enabled = _bool("LOCAL_WORKER_ENABLED", True)
        worker_api_enabled = _bool("WORKER_API_ENABLED", multi_node_enabled)
        node_lease_seconds = _int("NODE_LEASE_SECONDS", 120)
        node_heartbeat_interval = _int("NODE_HEARTBEAT_INTERVAL", 20)
        node_dispatch_policy = (
            os.getenv("NODE_DISPATCH_POLICY", "affinity").strip().lower() or "affinity"
        )

        return cls(
            telegram_bot_token=token,
            allowed_user_ids=allowed,
            telegram_channel_id=channel,
            database_url=os.getenv("DATABASE_URL", "sqlite+aiosqlite:///./data/app/hentai_telegram.db"),
            storage_root=os.getenv("STORAGE_ROOT", "./data/storage"),
            download_concurrency=_int("DOWNLOAD_CONCURRENCY", 2),
            retry_max_attempts=_int("RETRY_MAX_ATTEMPTS", 3),
            min_free_space_gb=minimum,
            resume_free_space_gb=resume,
            disk_space_check_enabled=os.getenv("DISK_SPACE_CHECK_ENABLED", "false").lower() in {"true", "1", "yes"},
            provider_command=os.getenv("PROVIDER_COMMAND") or json.dumps([sys.executable, "-m", "hentai_telegram.providers.jm_adapter"]),
            provider_domains=tuple(x.strip().lower() for x in os.getenv("PROVIDER_DOMAINS", "").split(",") if x.strip()),
            update_command=os.getenv("UPDATE_COMMAND", "").strip(),
            exhentai_cookie=os.getenv("EXHENTAI_COOKIE", "").strip(),
            nhentai_api_key=os.getenv("NHENTAI_API_KEY", "").strip(),
            operation_timeout=_int("OPERATION_TIMEOUT", 300),
            max_page_bytes=_int("MAX_PAGE_BYTES", 30 * 1024 * 1024),
            max_pixels=_int("MAX_PIXELS", 50_000_000),
            max_chapter_pages=_int("MAX_CHAPTER_PAGES", 2000),
            max_task_bytes=_int("MAX_TASK_BYTES", 10 * 1024**3),
            telegraph_api_url=os.getenv("TELEGRAPH_API_URL", "https://api.telegra.ph").rstrip("/"),
            telegraph_upload_url=upload_url,
            telegraph_access_token=os.getenv("TELEGRAPH_ACCESS_TOKEN", "").strip(),
            telegraph_author_name=os.getenv("TELEGRAPH_AUTHOR_NAME", "Hentai-Telegram").strip(),
            telegraph_author_url=os.getenv("TELEGRAPH_AUTHOR_URL", "").strip(),
            telegraph_max_images_per_page=telegraph_max_images,
            telegraph_cover_jpeg=telegraph_cover_jpeg,
            telegraph_publish_delay=publish_delay,
            telegram_cache_chat_id=cache_chat_id,
            instant_view_prewarm_delay=prewarm_delay,
            catbox_userhash=os.getenv("CATBOX_USERHASH", "").strip(),
            s3_endpoint_url=s3_endpoint,
            s3_bucket_name=s3_bucket,
            s3_access_key_id=s3_key_id,
            s3_secret_access_key=s3_secret,
            s3_public_url=s3_public,
            s3_region_name=s3_region,
            s3_key_prefix=s3_prefix,
            image_format=img_format,
            image_optimize_enabled=opt_enabled,
            image_jpeg_quality=max(50, min(jpeg_quality, 95)),
            image_max_width=max(0, max_width),
            image_min_compress_bytes=max(0, min_bytes),
            max_width_bw=max(0, max_w_bw),
            max_width_color=max(0, max_w_color),
            max_slice_height=max_slice_h,
            quality_bw=max(50, min(q_bw, 95)),
            quality_color=max(50, min(q_color, 95)),
            grayscale_threshold=gray_th,
            miniapp_enabled=miniapp_enabled,
            miniapp_host=miniapp_host,
            miniapp_port=miniapp_port,
            miniapp_public_url=miniapp_public_url,
            miniapp_init_data_ttl=miniapp_init_data_ttl,
            miniapp_send_bot_notifications=miniapp_send_bot_notifications,
            multi_node_enabled=multi_node_enabled,
            local_worker_enabled=local_worker_enabled,
            worker_api_enabled=worker_api_enabled,
            node_lease_seconds=node_lease_seconds,
            node_heartbeat_interval=node_heartbeat_interval,
            node_dispatch_policy=node_dispatch_policy,
        )

    def __post_init__(self):
        for name in (
            "download_concurrency",
            "retry_max_attempts",
            "operation_timeout",
            "max_page_bytes",
            "max_pixels",
            "max_chapter_pages",
            "max_task_bytes",
            "telegraph_max_images_per_page",
            "miniapp_init_data_ttl",
        ):
            if getattr(self, name) <= 0:
                raise ValueError(f"{name} 必须为正整数")
        if not (1 <= self.miniapp_port <= 65535):
            raise ValueError("miniapp_port 必须在 1 到 65535 之间")
        if self.miniapp_public_url:
            if re.search(r"[\s\x00-\x1f\x7f]", self.miniapp_public_url):
                raise ValueError("MINIAPP_PUBLIC_URL 不能包含空白或控制字符")
            parsed = urlsplit(self.miniapp_public_url)
            if (
                parsed.scheme.lower() != "https"
                or not parsed.hostname
                or parsed.username is not None
                or parsed.password is not None
            ):
                raise ValueError("MINIAPP_PUBLIC_URL 必须是合法的 https:// 公网地址")
        elif self.miniapp_enabled:
            raise ValueError("启用 MINIAPP_ENABLED 时必须配置以 https:// 开头的 MINIAPP_PUBLIC_URL")
        if not math.isfinite(self.telegraph_publish_delay) or self.telegraph_publish_delay < 0:
            raise ValueError("telegraph_publish_delay 不能为负数或无效值")
        if not math.isfinite(self.instant_view_prewarm_delay) or self.instant_view_prewarm_delay < 0:
            raise ValueError("instant_view_prewarm_delay 不能为负数或无效值")
        if self.node_lease_seconds < 30:
            raise ValueError("NODE_LEASE_SECONDS 不能小于 30")
        if self.node_heartbeat_interval < 5 or self.node_heartbeat_interval >= self.node_lease_seconds:
            raise ValueError("NODE_HEARTBEAT_INTERVAL 必须在 5 到 NODE_LEASE_SECONDS 之间")
        if self.node_dispatch_policy not in VALID_DISPATCH_POLICIES:
            raise ValueError("NODE_DISPATCH_POLICY 必须是 affinity、strict 或 fifo")


@dataclass(frozen=True, slots=True)
class WorkerNodeSettings:
    master_url: str
    worker_token: str = field(repr=False)
    storage_root: str = "./data/worker-storage"
    capabilities: tuple[str, ...] = VALID_WORKER_SOURCES
    download_concurrency: int = 2
    operation_timeout: int = 300
    provider_command: str = ""
    provider_domains: tuple[str, ...] = ()
    exhentai_cookie: str = field(default="", repr=False)
    nhentai_api_key: str = field(default="", repr=False)
    disk_space_check_enabled: bool = False
    min_free_space_gb: int = 2
    heartbeat_interval: int = 20
    poll_interval: float = 3.0
    max_page_bytes: int = 30 * 1024 * 1024
    max_pixels: int = 50_000_000
    max_chapter_pages: int = 2000
    max_task_bytes: int = 10 * 1024**3
    telegraph_upload_url: str = "https://catbox.moe/user/api.php"
    catbox_userhash: str = field(default="", repr=False)
    s3_endpoint_url: str = ""
    s3_bucket_name: str = ""
    s3_access_key_id: str = field(default="", repr=False)
    s3_secret_access_key: str = field(default="", repr=False)
    s3_public_url: str = ""
    s3_region_name: str = "auto"
    s3_key_prefix: str = "manga/"

    @classmethod
    def from_env(cls) -> WorkerNodeSettings:
        master_url = os.getenv("MASTER_URL", "").strip().rstrip("/")
        worker_token = os.getenv("WORKER_TOKEN", "").strip()
        if not master_url:
            raise ValueError("MASTER_URL 必须配置（Master 节点的 HTTP/HTTPS 地址）")
        parsed = urlsplit(master_url)
        if (
            parsed.scheme.lower() not in {"http", "https"}
            or not parsed.hostname
            or parsed.username is not None
            or parsed.password is not None
        ):
            raise ValueError("MASTER_URL 必须是合法的 http:// 或 https:// 地址")
        if not worker_token:
            raise ValueError("WORKER_TOKEN 必须配置")

        capabilities = normalize_worker_sources(os.getenv("WORKER_SOURCES", ""))
        raw_upload = os.getenv("TELEGRAPH_UPLOAD_URL", "").strip()
        if not raw_upload or raw_upload.rstrip("/") == "https://telegra.ph/upload":
            upload_url = "https://catbox.moe/user/api.php"
        else:
            upload_url = raw_upload

        r2_acc = os.getenv("R2_ACCOUNT_ID", "").strip()
        r2_default_ep = f"https://{r2_acc}.r2.cloudflarestorage.com" if r2_acc else ""
        s3_endpoint = (
            os.getenv("S3_ENDPOINT_URL")
            or os.getenv("R2_ENDPOINT_URL")
            or os.getenv("B2_ENDPOINT_URL")
            or r2_default_ep
        ).strip()
        s3_bucket = (
            os.getenv("S3_BUCKET_NAME")
            or os.getenv("R2_BUCKET_NAME")
            or os.getenv("B2_BUCKET_NAME")
            or ""
        ).strip()
        s3_key_id = (
            os.getenv("S3_ACCESS_KEY_ID")
            or os.getenv("R2_ACCESS_KEY_ID")
            or os.getenv("B2_KEY_ID")
            or ""
        ).strip()
        s3_secret = (
            os.getenv("S3_SECRET_ACCESS_KEY")
            or os.getenv("R2_SECRET_ACCESS_KEY")
            or os.getenv("B2_APPLICATION_KEY")
            or ""
        ).strip()
        s3_public = (
            os.getenv("S3_PUBLIC_URL")
            or os.getenv("R2_PUBLIC_URL")
            or os.getenv("R2_CUSTOM_DOMAIN")
            or os.getenv("B2_PUBLIC_URL")
            or ""
        ).strip()
        s3_region = (
            os.getenv("S3_REGION_NAME")
            or os.getenv("R2_REGION_NAME")
            or os.getenv("B2_REGION_NAME")
            or "auto"
        ).strip() or "auto"
        s3_prefix = (
            os.getenv("S3_KEY_PREFIX")
            or os.getenv("R2_KEY_PREFIX")
            or "manga/"
        ).strip()

        poll_interval = _float("WORKER_POLL_INTERVAL", 3.0, low=1.0, high=60.0)

        return cls(
            master_url=master_url,
            worker_token=worker_token,
            storage_root=os.getenv("STORAGE_ROOT", "./data/worker-storage"),
            capabilities=capabilities,
            download_concurrency=_int("DOWNLOAD_CONCURRENCY", 2),
            operation_timeout=_int("OPERATION_TIMEOUT", 300),
            provider_command=os.getenv("PROVIDER_COMMAND")
            or json.dumps([sys.executable, "-m", "hentai_telegram.providers.jm_adapter"]),
            provider_domains=tuple(
                x.strip().lower() for x in os.getenv("PROVIDER_DOMAINS", "").split(",") if x.strip()
            ),
            exhentai_cookie=os.getenv("EXHENTAI_COOKIE", "").strip(),
            nhentai_api_key=os.getenv("NHENTAI_API_KEY", "").strip(),
            disk_space_check_enabled=_bool("DISK_SPACE_CHECK_ENABLED", False),
            min_free_space_gb=_int("MIN_FREE_SPACE_GB", 2),
            heartbeat_interval=_int("NODE_HEARTBEAT_INTERVAL", 20),
            poll_interval=max(1.0, min(poll_interval, 60.0)),
            max_page_bytes=_int("MAX_PAGE_BYTES", 30 * 1024 * 1024),
            max_pixels=_int("MAX_PIXELS", 50_000_000),
            max_chapter_pages=_int("MAX_CHAPTER_PAGES", 2000),
            max_task_bytes=_int("MAX_TASK_BYTES", 10 * 1024**3),
            telegraph_upload_url=upload_url,
            catbox_userhash=os.getenv("CATBOX_USERHASH", "").strip(),
            s3_endpoint_url=s3_endpoint,
            s3_bucket_name=s3_bucket,
            s3_access_key_id=s3_key_id,
            s3_secret_access_key=s3_secret,
            s3_public_url=s3_public,
            s3_region_name=s3_region,
            s3_key_prefix=s3_prefix,
        )

    def __post_init__(self):
        if self.download_concurrency <= 0:
            raise ValueError("download_concurrency 必须为正整数")
        if self.operation_timeout <= 0:
            raise ValueError("operation_timeout 必须为正整数")
        if self.heartbeat_interval < 5:
            raise ValueError("NODE_HEARTBEAT_INTERVAL 不能小于 5")
        if self.min_free_space_gb < 0:
            raise ValueError("MIN_FREE_SPACE_GB 不能为负数")
        for name in ("max_page_bytes", "max_pixels", "max_chapter_pages", "max_task_bytes"):
            if getattr(self, name) <= 0:
                raise ValueError(f"{name} 必须为正整数")
