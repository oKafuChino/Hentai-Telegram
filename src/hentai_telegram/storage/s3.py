import asyncio
import json
import logging
import re
import threading
import uuid
from pathlib import Path
from typing import Any

import boto3
from botocore.config import Config
from botocore.exceptions import ClientError

logger = logging.getLogger(__name__)

_CONTENT_TYPES = {
    ".jpg": "image/jpeg",
    ".jpeg": "image/jpeg",
    ".png": "image/png",
    ".webp": "image/webp",
    ".gif": "image/gif",
}


class S3StorageError(Exception):
    pass


class S3StorageClient:
    """S3-compatible Object Storage Client for Cloudflare R2, Backblaze B2, MinIO, AWS S3."""

    def __init__(
        self,
        endpoint_url: str = "",
        bucket_name: str = "",
        access_key_id: str = "",
        secret_access_key: str = "",
        public_url: str = "",
        region_name: str = "auto",
        key_prefix: str = "manga/",
    ):
        self.endpoint_url = endpoint_url.strip().rstrip("/")
        self.bucket_name = bucket_name.strip()
        self.access_key_id = access_key_id.strip()
        self.secret_access_key = secret_access_key.strip()
        clean_public = public_url.strip().rstrip("/")
        if clean_public and "://" not in clean_public:
            clean_public = f"https://{clean_public}"
        self.public_url = clean_public
        self.region_name = region_name.strip() or "auto"
        self.key_prefix = key_prefix.strip().lstrip("/")
        if self.key_prefix and not self.key_prefix.endswith("/"):
            self.key_prefix += "/"

        self._s3_client = None
        self._client_lock = threading.Lock()

    def is_configured(self) -> bool:
        return bool(self.endpoint_url and self.bucket_name and self.access_key_id and self.secret_access_key)

    @property
    def client(self):
        if self._s3_client is None:
            with self._client_lock:
                if self._s3_client is None:
                    if not self.is_configured():
                        raise S3StorageError("S3/R2/B2 对象存储未配置完整")
                    config = Config(
                        region_name=self.region_name,
                        signature_version="s3v4",
                        retries={"max_attempts": 3, "mode": "standard"},
                    )
                    self._s3_client = boto3.client(
                        "s3",
                        endpoint_url=self.endpoint_url,
                        aws_access_key_id=self.access_key_id,
                        aws_secret_access_key=self.secret_access_key,
                        config=config,
                    )
        return self._s3_client

    def verify_bucket(self) -> dict[str, Any]:
        """Test connection and bucket access."""
        try:
            self.client.head_bucket(Bucket=self.bucket_name)
            return {
                "endpoint": self.endpoint_url,
                "bucket": self.bucket_name,
                "region": self.region_name,
                "public_url": self.public_url or f"{self.endpoint_url}/{self.bucket_name}",
            }
        except ClientError as exc:
            error_code = exc.response.get("Error", {}).get("Code", "Unknown")
            raise S3StorageError(f"存储桶验证失败 [{error_code}]: {exc}") from exc
        except Exception as exc:
            raise S3StorageError(f"连接存储桶失败: {exc}") from exc

    def build_key(
        self,
        source_id: str,
        chapter_ordinal: int,
        page_number: int | str,
        ext: str,
        version: str = "",
    ) -> str:
        """Construct an object key for a manga page, optionally scoped by a version token."""
        clean_id = str(source_id).strip()
        if not clean_id or any(c in clean_id for c in ("/", "\\", "*", "?", "..")):
            raise ValueError("Invalid source_id for S3 key")
        if isinstance(page_number, int) and not isinstance(page_number, bool):
            page_token = f"{page_number:04d}"
        else:
            page_token = str(page_number).strip()
            if not re.fullmatch(r"[0-9]{1,6}(?:_[0-9]{1,4})?", page_token):
                raise ValueError("Invalid page_number for S3 key")
        clean_version = str(version or "").strip()
        if clean_version:
            if not re.fullmatch(r"[A-Za-z0-9_-]{1,32}", clean_version):
                raise ValueError("Invalid version for S3 key")
            object_name = f"{clean_version}_{page_token}"
        else:
            object_name = page_token
        if isinstance(chapter_ordinal, bool) or not isinstance(chapter_ordinal, int) or chapter_ordinal < 0:
            raise ValueError("Invalid chapter_ordinal for S3 key")
        ext = ext if ext.startswith(".") else f".{ext}"
        if not re.fullmatch(r"\.[a-z0-9]{1,8}", ext.lower()):
            raise ValueError("Invalid extension for S3 key")
        prefix = self.key_prefix
        return f"{prefix}{clean_id}/{chapter_ordinal:04d}/{object_name}{ext}"

    def upload_file_sync(self, local_path: Path, object_key: str, content_type: str) -> str:
        """Synchronously upload a single file to S3/R2/B2."""
        extra_args = {
            "ContentType": content_type,
            "CacheControl": "public, max-age=31536000, immutable",
        }
        try:
            self.client.upload_file(
                Filename=str(local_path),
                Bucket=self.bucket_name,
                Key=object_key,
                ExtraArgs=extra_args,
            )
        except Exception as exc:
            logger.error("s3_upload_file_failed key=%s error=%s", object_key, exc)
            raise S3StorageError(f"上传文件至存储桶失败: {exc}") from exc

        base = self.public_url or f"{self.endpoint_url}/{self.bucket_name}"
        return f"{base}/{object_key.lstrip('/')}"

    async def upload_file(self, local_path: Path, object_key: str | None = None) -> str:
        """Asynchronously upload a local image to S3/R2/B2 and return the public URL."""
        if local_path.is_symlink() or not local_path.is_file():
            raise FileNotFoundError(f"文件不存在: {local_path}")

        content_type = _CONTENT_TYPES.get(local_path.suffix.lower(), "image/jpeg")

        if not object_key:
            object_key = f"{self.key_prefix}{uuid.uuid4().hex[:16]}_{local_path.name}"

        return await asyncio.to_thread(self.upload_file_sync, local_path, object_key, content_type)

    def generate_presigned_put_sync(
        self,
        object_key: str,
        ext: str,
        *,
        expires_in: int = 900,
    ) -> dict[str, Any]:
        """Generate a short-lived presigned PUT URL so remote workers need no S3 secrets."""
        if not self.is_configured():
            raise S3StorageError("S3/R2/B2 对象存储未配置完整")
        clean_ext = ext if ext.startswith(".") else f".{ext}"
        content_type = _CONTENT_TYPES.get(clean_ext.lower(), "image/jpeg")
        ttl = max(60, min(int(expires_in), 3600))
        try:
            upload_url = self.client.generate_presigned_url(
                ClientMethod="put_object",
                Params={
                    "Bucket": self.bucket_name,
                    "Key": object_key,
                    "ContentType": content_type,
                },
                ExpiresIn=ttl,
            )
        except Exception as exc:
            logger.error("s3_presign_failed key=%s error=%s", object_key, exc)
            raise S3StorageError(f"生成对象存储预签名上传链接失败: {exc}") from exc

        base = self.public_url or f"{self.endpoint_url}/{self.bucket_name}"
        public_url = f"{base}/{object_key.lstrip('/')}"
        return {
            "upload_url": upload_url,
            "public_url": public_url,
            "object_key": object_key,
            "headers": {"Content-Type": content_type},
            "expires_in": ttl,
        }

    async def generate_presigned_put(
        self,
        object_key: str,
        ext: str,
        *,
        expires_in: int = 900,
    ) -> dict[str, Any]:
        return await asyncio.to_thread(
            self.generate_presigned_put_sync,
            object_key,
            ext,
            expires_in=expires_in,
        )

    def library_backup_key(self) -> str:
        """Return the deterministic S3/R2 key for the manga library backup snapshot."""
        return f"{self.key_prefix}_backup/library.json"

    def upload_bytes_sync(
        self,
        object_key: str,
        body: bytes,
        *,
        content_type: str = "application/json; charset=utf-8",
        cache_control: str = "no-store",
    ) -> str:
        """Synchronously upload raw bytes to S3/R2/B2."""
        try:
            self.client.put_object(
                Bucket=self.bucket_name,
                Key=object_key,
                Body=body,
                ContentType=content_type,
                CacheControl=cache_control,
            )
        except Exception as exc:
            logger.error("s3_upload_bytes_failed key=%s error=%s", object_key, exc)
            raise S3StorageError(f"上传数据至存储桶失败: {exc}") from exc

        base = self.public_url or f"{self.endpoint_url}/{self.bucket_name}"
        return f"{base}/{object_key.lstrip('/')}"

    async def upload_json(self, object_key: str, data: dict[str, Any]) -> str:
        """Serialize a dict as UTF-8 JSON and upload it to S3/R2/B2."""
        payload = json.dumps(data, ensure_ascii=False).encode("utf-8")
        return await asyncio.to_thread(
            self.upload_bytes_sync,
            object_key,
            payload,
            content_type="application/json; charset=utf-8",
            cache_control="no-store",
        )

    def download_json_sync(self, object_key: str) -> dict[str, Any] | None:
        """Synchronously download and parse a JSON object from S3/R2/B2, returning None if missing."""
        try:
            resp = self.client.get_object(Bucket=self.bucket_name, Key=object_key)
        except ClientError as exc:
            code = str(exc.response.get("Error", {}).get("Code", "") or "")
            status = exc.response.get("ResponseMetadata", {}).get("HTTPStatusCode")
            if code in {"NoSuchKey", "NotFound", "404"} or status == 404:
                return None
            logger.error("s3_download_json_failed key=%s error=%s", object_key, exc)
            raise S3StorageError(f"从存储桶读取备份失败: {exc}") from exc
        except Exception as exc:
            logger.error("s3_download_json_failed key=%s error=%s", object_key, exc)
            raise S3StorageError(f"从存储桶读取备份失败: {exc}") from exc

        max_bytes = 64 * 1024 * 1024
        body_stream = resp["Body"]
        try:
            raw_body = body_stream.read(max_bytes + 1)
        finally:
            close = getattr(body_stream, "close", None)
            if callable(close):
                close()
        if len(raw_body) > max_bytes:
            raise S3StorageError("R2 备份文件体积超出上限 (64 MiB)")
        try:
            parsed = json.loads(raw_body.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            raise S3StorageError(f"R2 备份文件 JSON 格式无效: {exc}") from exc
        if not isinstance(parsed, dict):
            raise S3StorageError("R2 备份文件根节点必须是 JSON 对象")
        return parsed

    async def download_json(self, object_key: str) -> dict[str, Any] | None:
        """Asynchronously download and parse a JSON object from S3/R2/B2."""
        return await asyncio.to_thread(self.download_json_sync, object_key)

    def delete_manga_objects_sync(self, source_id: str) -> int:
        """Synchronously delete all objects associated with a manga source_id."""
        if not self.is_configured():
            return 0
        deleted_count = 0
        clean_id = str(source_id).strip()
        if not clean_id or any(c in clean_id for c in ("/", "\\", "*", "?", "..")):
            return 0
        prefixes = [
            f"{self.key_prefix}{clean_id}/",
            f"manga_{clean_id}/",
        ]
        for prefix in prefixes:
            try:
                paginator = self.client.get_paginator("list_objects_v2")
                for page in paginator.paginate(Bucket=self.bucket_name, Prefix=prefix):
                    contents = page.get("Contents", [])
                    if not contents:
                        continue
                    objects = [{"Key": item["Key"]} for item in contents]
                    for i in range(0, len(objects), 1000):
                        chunk = objects[i : i + 1000]
                        res = self.client.delete_objects(
                            Bucket=self.bucket_name,
                            Delete={"Objects": chunk},
                        )
                        deleted_count += len(res.get("Deleted", []))
                        errors = res.get("Errors") or []
                        if errors:
                            logger.warning(
                                "delete_manga_objects_partial_errors prefix=%s count=%d sample=%s",
                                prefix,
                                len(errors),
                                errors[:3],
                            )
            except Exception as exc:  # noqa: BLE001
                logger.warning("delete_manga_objects_failed prefix=%s error=%s", prefix, exc)
        return deleted_count

    async def delete_manga_objects(self, source_id: str) -> int:
        """Asynchronously delete all objects associated with a manga source_id."""
        return await asyncio.to_thread(self.delete_manga_objects_sync, source_id)
