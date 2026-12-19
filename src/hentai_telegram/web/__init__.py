"""Embedded Telegram Mini App web backend and static asset host."""

from hentai_telegram.web.server import MiniAppServer, create_miniapp_app

__all__ = ["MiniAppServer", "create_miniapp_app"]
