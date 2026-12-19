"""Telegram Mini App initData verification and security middlewares."""

from __future__ import annotations

import hashlib
import hmac
import json
import time
from typing import Any
from urllib.parse import parse_qsl

from aiohttp import web

MAX_INIT_DATA_LENGTH = 16384
CLOCK_SKEW_SECONDS = 120
TG_SESSION_KEY = web.RequestKey("tg_session", dict[str, Any])
USER_ID_KEY = web.RequestKey("user_id", int)
WORKER_NODE_KEY = web.RequestKey("worker_node", dict[str, Any])


class InitDataError(Exception):
    """Raised when Telegram Mini App initData authentication fails."""

    def __init__(self, message: str, *, status: int = 401, code: str = "UNAUTHORIZED"):
        super().__init__(message)
        self.status = status
        self.code = code


def validate_init_data(
    raw_init_data: str,
    bot_token: str,
    allowed_user_ids: frozenset[int],
    *,
    max_age: int = 86400,
    now: float | None = None,
) -> dict[str, Any]:
    """Validate Telegram WebApp initData HMAC-SHA256 signature and admin membership."""
    raw = (raw_init_data or "").strip()
    if not raw:
        raise InitDataError("缺少 Telegram Mini App 身份凭据", status=401, code="UNAUTHORIZED")
    if len(raw) > MAX_INIT_DATA_LENGTH:
        raise InitDataError("身份凭据长度超出限制", status=401, code="UNAUTHORIZED")
    if not bot_token:
        raise InitDataError("服务端未配置 Bot Token", status=500, code="SERVER_CONFIG")

    try:
        pairs = parse_qsl(raw, keep_blank_values=True, strict_parsing=True)
    except ValueError as exc:
        raise InitDataError("无效的 initData 格式", status=401, code="UNAUTHORIZED") from exc

    fields: dict[str, str] = {}
    for key, value in pairs:
        if key in fields:
            raise InitDataError("initData 包含重复字段", status=401, code="UNAUTHORIZED")
        fields[key] = value

    received_hash = fields.get("hash", "")
    if len(received_hash) != 64 or any(ch not in "0123456789abcdefABCDEF" for ch in received_hash):
        raise InitDataError("initData 签名格式无效", status=401, code="UNAUTHORIZED")

    data_check_string = "\n".join(
        f"{key}={value}"
        for key, value in sorted(fields.items())
        if key != "hash"
    )
    secret_key = hmac.new(b"WebAppData", bot_token.encode("utf-8"), hashlib.sha256).digest()
    expected_hash = hmac.new(secret_key, data_check_string.encode("utf-8"), hashlib.sha256).hexdigest()

    if not hmac.compare_digest(expected_hash, received_hash.lower()):
        raise InitDataError("initData 签名校验失败", status=401, code="UNAUTHORIZED")

    raw_auth_date = fields.get("auth_date", "")
    try:
        auth_date = int(raw_auth_date)
    except ValueError as exc:
        raise InitDataError("initData 缺少有效的 auth_date", status=401, code="UNAUTHORIZED") from exc

    current_time = time.time() if now is None else float(now)
    if auth_date > current_time + CLOCK_SKEW_SECONDS:
        raise InitDataError("initData 签发时间无效", status=401, code="UNAUTHORIZED")
    if current_time - auth_date > max_age:
        raise InitDataError("登录状态已过期，请重新打开 Mini App", status=401, code="SESSION_EXPIRED")

    raw_user = fields.get("user", "")
    if not raw_user:
        raise InitDataError("initData 缺少用户信息", status=401, code="UNAUTHORIZED")
    try:
        user_obj = json.loads(raw_user)
    except json.JSONDecodeError as exc:
        raise InitDataError("initData 用户信息解析失败", status=401, code="UNAUTHORIZED") from exc

    if not isinstance(user_obj, dict):
        raise InitDataError("initData 用户信息格式无效", status=401, code="UNAUTHORIZED")
    raw_uid = user_obj.get("id")
    if isinstance(raw_uid, bool) or not isinstance(raw_uid, int) or raw_uid <= 0:
        raise InitDataError("initData 用户 ID 无效", status=401, code="UNAUTHORIZED")
    if user_obj.get("is_bot"):
        raise InitDataError("机器人账号不可访问管理面板", status=403, code="FORBIDDEN")
    if not allowed_user_ids or raw_uid not in allowed_user_ids:
        raise InitDataError("仅限管理员使用该管理面板", status=403, code="FORBIDDEN")

    return {
        "user_id": raw_uid,
        "user": user_obj,
        "auth_date": auth_date,
        "query_id": fields.get("query_id", ""),
    }


def extract_init_data_header(request: web.Request) -> str:
    header = request.headers.get("X-Telegram-Init-Data", "").strip()
    if header:
        return header
    auth_header = request.headers.get("Authorization", "").strip()
    if auth_header.lower().startswith("tma "):
        return auth_header[4:].strip()
    return ""


def create_security_headers_middleware():
    csp = (
        "default-src 'self'; "
        "script-src 'self' https://telegram.org; "
        "style-src 'self' 'unsafe-inline'; "
        "img-src 'self' data: https: blob:; "
        "connect-src 'self'; "
        "font-src 'self' data:; "
        "frame-ancestors 'self' https://web.telegram.org https://*.telegram.org; "
        "base-uri 'self'; "
        "form-action 'self'"
    )

    @web.middleware
    async def security_headers(request: web.Request, handler):
        try:
            response = await handler(request)
        except web.HTTPException as exc:
            exc.headers.setdefault("X-Content-Type-Options", "nosniff")
            exc.headers.setdefault("Referrer-Policy", "no-referrer")
            exc.headers.setdefault("Content-Security-Policy", csp)
            raise
        response.headers.setdefault("X-Content-Type-Options", "nosniff")
        response.headers.setdefault("Referrer-Policy", "no-referrer")
        response.headers.setdefault("Content-Security-Policy", csp)
        return response

    return security_headers


def extract_bearer_token(request: web.Request) -> str:
    auth_header = request.headers.get("Authorization", "").strip()
    if auth_header.lower().startswith("bearer "):
        return auth_header[7:].strip()
    return ""


def create_worker_auth_middleware(store, *, enabled: bool):
    @web.middleware
    async def worker_auth_middleware(request: web.Request, handler):
        if not request.path.startswith("/api/worker/"):
            return await handler(request)
        if request.method == "OPTIONS":
            return web.Response(status=204)
        if not enabled:
            return web.json_response(
                {"ok": False, "code": "NOT_FOUND", "error": "多节点 Worker API 未启用"},
                status=404,
            )

        token = extract_bearer_token(request)
        if not token:
            return web.json_response(
                {"ok": False, "code": "UNAUTHORIZED", "error": "缺少 Worker Bearer Token"},
                status=401,
            )

        node = store.authenticate_worker_token(token)
        if not node:
            return web.json_response(
                {"ok": False, "code": "UNAUTHORIZED", "error": "Worker Token 无效"},
                status=401,
            )
        if not node.get("enabled", 1):
            return web.json_response(
                {"ok": False, "code": "NODE_DISABLED", "error": "该节点已被管理员禁用"},
                status=403,
            )

        request[WORKER_NODE_KEY] = node
        return await handler(request)

    return worker_auth_middleware


def create_auth_middleware(
    bot_token: str,
    allowed_user_ids: frozenset[int],
    *,
    max_age: int = 86400,
):
    @web.middleware
    async def auth_middleware(request: web.Request, handler):
        if not request.path.startswith("/api/") or request.path.startswith("/api/worker/"):
            return await handler(request)
        if request.method == "OPTIONS":
            return web.Response(status=204)

        raw_init_data = extract_init_data_header(request)
        try:
            session = validate_init_data(
                raw_init_data,
                bot_token,
                allowed_user_ids,
                max_age=max_age,
            )
        except InitDataError as exc:
            return web.json_response(
                {"ok": False, "code": exc.code, "error": str(exc)},
                status=exc.status,
            )

        request[TG_SESSION_KEY] = session
        request[USER_ID_KEY] = session["user_id"]
        return await handler(request)

    return auth_middleware
