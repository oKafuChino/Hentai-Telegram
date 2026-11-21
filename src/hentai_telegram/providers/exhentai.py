from http.cookies import CookieError, SimpleCookie

from hentai_telegram.domain.errors import JobError
from hentai_telegram.providers.ehentai import EHentaiProvider


class ExHentaiProvider(EHentaiProvider):
    source = "exhentai"
    access_hint = "请检查链接、账号权限和 Cookie"

    def __init__(self, cookie_header: str, timeout: int, max_pages: int):
        super().__init__(timeout, max_pages)
        cookies = SimpleCookie()
        try:
            cookies.load(cookie_header)
        except CookieError:
            cookies.clear()
        names = ("ipb_member_id", "ipb_pass_hash", "igneous")
        self.cookie_header = "; ".join(
            cookies[name].OutputString() for name in names if name in cookies and cookies[name].value
        )
        self.configured = all(name in cookies and cookies[name].value for name in names)

    def _session(self):
        if not self.configured:
            raise JobError("EXHENTAI_CONFIG", "请在服务端配置有效的 EXHENTAI_COOKIE 后重试")
        return super()._session()
