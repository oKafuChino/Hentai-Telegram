from html.parser import HTMLParser


class _TelegraphTitles(HTMLParser):
    def __init__(self) -> None:
        super().__init__()
        self.preview_titles: list[str] = []
        self.heading: list[str] = []
        self._reading_heading = False
        self._found_heading = False

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        if tag == "meta":
            metadata = dict(attrs)
            if metadata.get("property") == "og:title":
                self.preview_titles.append(metadata.get("content") or "")
        elif tag == "h1" and not self._found_heading:
            self._reading_heading = self._found_heading = True

    def handle_endtag(self, tag: str) -> None:
        if tag == "h1":
            self._reading_heading = False

    def handle_data(self, data: str) -> None:
        if self._reading_heading:
            self.heading.append(data)


def telegraph_title_matches(html: str, title: str) -> bool:
    page = _TelegraphTitles()
    page.feed(html)
    page.close()
    expected = " ".join(title.split())
    # The UUID also appears in the canonical URL and og:url on a fresh page.
    titles = ["".join(page.heading), *page.preview_titles]
    return bool(expected and page.preview_titles) and all(
        " ".join(value.split()) == expected for value in titles
    )
