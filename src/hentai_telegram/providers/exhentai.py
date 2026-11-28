import re
from http.cookies import CookieError, SimpleCookie

from hentai_telegram.domain.errors import JobError
from hentai_telegram.providers.ehentai import EHentaiProvider


def _extract_cookie_map(cookie_header: str) -> dict[str, str]:
    extracted: dict[str, str] = {}
    if not cookie_header or any(c in cookie_header for c in "\r\n\x00"):
        return extracted
    names = ("ipb_member_id", "ipb_pass_hash", "igneous")
    cookies = SimpleCookie()
    try:
        cookies.load(cookie_header)
        for name in names:
            if name in cookies and cookies[name].value:
                extracted[name] = cookies[name].value
    except CookieError:
        pass
    if len(extracted) < len(names):
        for part in cookie_header.split(";"):
            part = part.strip()
            if "=" not in part:
                continue
            key, val = part.split("=", 1)
            key = key.strip()
            val = val.strip()
            if key in names and val and not re.search(r"[\s\x00-\x1f\x7f;]", val):
                extracted.setdefault(key, val)
    return extracted


class ExHentaiProvider(EHentaiProvider):
    source = "exhentai"
    access_hint = "请检查链接、账号权限和 Cookie"

    def __init__(self, cookie_header: str, timeout: int, max_pages: int):
        super().__init__(timeout, max_pages)
        names = ("ipb_member_id", "ipb_pass_hash", "igneous")
        cookie_map = _extract_cookie_map(cookie_header)
        self.cookie_header = "; ".join(
            f"{name}={cookie_map[name]}" for name in names if name in cookie_map
        )
        self.configured = all(name in cookie_map for name in names)

    def _session(self):
        if not self.configured:
            raise JobError("EXHENTAI_CONFIG", "请在服务端配置有效的 EXHENTAI_COOKIE 后重试")
        return super()._session()
