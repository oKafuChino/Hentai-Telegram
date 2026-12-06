import io
import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from hentai_telegram.providers.jm_adapter import (
    StageError,
    classify_error,
    handle,
    initialize_client,
)


class Photo:
    id, name = "52", "第一章"
    def __len__(self):
        return 2
    def __getitem__(self, index):
        return ("image0", "image1")[index]


class SDK:
    def get_album_detail(self, album_id):
        class Album(list):
            name, authors = "漫画", ["作者"]
        return Album([Photo()])
    def get_photo_detail(self, photo_id):
        return Photo()
    def download_by_image_detail(self, image, path):
        self.image = image
        Path(path).write_bytes(b"decoded")


class AdapterTests(unittest.TestCase):
    def test_pixel_limit_rejects_header_before_sdk_decodes(self):
        from PIL import Image
        stream = io.BytesIO()
        Image.new('RGB', (40, 40)).save(stream, 'PNG')
        content = stream.getvalue()
        class DecodingSDK(SDK):
            loaded = False
            def download_by_image_detail(self, image, path):
                with Image.open(io.BytesIO(content)) as decoded:
                    self.loaded = True
                    decoded.load()
                    decoded.save(path, 'JPEG')
        client = DecodingSDK()
        previous = Image.MAX_IMAGE_PIXELS
        with tempfile.TemporaryDirectory() as directory:
            request = {'operation': 'download_batch', 'pages': [{'number': 1, 'url': 'jm:52:0'}],
                       'directory': directory, 'max_bytes': 10000, 'max_pixels': 1000, 'budget': 10000}
            with self.assertRaises(StageError) as caught:
                handle(request, client)
            self.assertFalse(client.loaded)
            self.assertEqual(classify_error(caught.exception, 'download')['error']['code'], 'IMAGE_LIMIT')
            self.assertEqual(Image.MAX_IMAGE_PIXELS, previous)

    def test_actors_take_precedence_over_tags_in_metadata(self):
        class Album(list):
            name, authors = 'Book', ()
            actors = (' 优香 ', '优香', None)
            works = ('蔚蓝档案',)
            tags = tuple(f'tag-{i}' for i in range(100))
            @property
            def characters(self):
                raise AttributeError('not supported')
        with patch.object(SDK, 'get_album_detail', return_value=Album([Photo()])):
            tags = handle({'operation': 'metadata', 'id': '42'}, SDK())['tags']
        self.assertEqual(tags[:2], ['优香', '蔚蓝档案'])
        self.assertEqual(len(tags), 100)

    def test_missing_actors_still_returns_other_tags(self):
        class Album(list):
            name, authors = 'Book', ()
            works, tags = ('原作',), ('剧情',)
            @property
            def actors(self):
                raise ValueError('unavailable')
        with patch.object(SDK, 'get_album_detail', return_value=Album([Photo()])):
            self.assertEqual(handle({'operation': 'metadata', 'id': '42'}, SDK())['tags'], ['原作', '剧情'])

    def test_disk_full_sdk_error_is_not_retried_as_network(self):
        import errno
        result = classify_error(OSError(errno.ENOSPC, "full"), "image_download_decode")
        self.assertEqual(result["error"]["code"], "DISK_FULL")

    def test_batch_reuses_chapter_and_preserves_pages_on_failure(self):
        from PIL import Image
        class BatchSDK(SDK):
            refreshes = 0
            downloads = 0
            fail = True
            def get_photo_detail(self, photo_id):
                self.refreshes += 1
                return Photo()
            def download_by_image_detail(self, image, path):
                self.downloads += 1
                if image == "image1" and self.fail:
                    raise ConnectionError("offline")
                Image.new("RGB", (8, 8)).save(path, "JPEG")
        client = BatchSDK()
        with tempfile.TemporaryDirectory() as root:
            request = {"operation": "download_batch", "pages": [
                {"url": "jm:52:0", "number": 1}, {"url": "jm:52:1", "number": 2}],
                "directory": root, "max_bytes": 10000, "max_pixels": 1000, "budget": 20000}
            with self.assertRaises(StageError):
                handle(request, client)
            self.assertEqual(client.refreshes, 1)
            first = Path(root) / "000001.jpg"
            before = first.read_bytes()
            client.fail = False
            request["pages"] = request["pages"][1:]
            self.assertEqual(handle(request, client), {})
            self.assertEqual(client.refreshes, 2)
            self.assertEqual(client.downloads, 3)
            self.assertEqual(first.read_bytes(), before)
            self.assertTrue((Path(root) / "000002.jpg").exists())

    def test_download_error_identifies_refresh_or_image_stage(self):
        class ResponseUnexpectedException(Exception):
            pass
        request = {"operation": "download", "url": "jm:52:1", "max_bytes": 30}
        with tempfile.TemporaryDirectory() as directory:
            request["destination"] = str(Path(directory) / "image.part")
            for method, phase in (("get_photo_detail", "download_photo_refresh"),
                                  ("download_by_image_detail", "image_download_decode")):
                client = SDK()
                with (
                    patch.object(client, method, side_effect=ResponseUnexpectedException("secret body")),
                    self.assertRaises(StageError) as caught,
                ):
                    handle(request, client)
                result = classify_error(caught.exception, "download")
                self.assertEqual(result["error"]["diagnostic"]["phase"], phase)
                self.assertEqual(result["error"]["code"], "JM_RESPONSE_UNEXPECTED")
                self.assertNotIn("secret body", json.dumps(result))

    def test_initialization_unexpected_response_retries_and_recovers(self):
        class ResponseUnexpectedException(Exception):
            pass
        error = ResponseUnexpectedException("secret response")
        error.__context__ = AssertionError("secret")
        self.assertEqual(classify_error(error, "client_init")["error"]["code"], "JM_RESPONSE_UNEXPECTED")
        client = object()
        with patch("hentai_telegram.providers.jm_adapter.make_client", side_effect=[error, client]) as factory, patch("hentai_telegram.providers.jm_adapter.time.sleep"):
            self.assertIs(initialize_client(), client)
            self.assertEqual(factory.call_count, 2)

    def test_initialization_retry_is_bounded_and_config_errors_not_retried(self):
        for error, attempts in ((ConnectionError("offline"), 3), (ValueError("config"), 1)):
            with patch("hentai_telegram.providers.jm_adapter.make_client", side_effect=error) as factory, patch("hentai_telegram.providers.jm_adapter.time.sleep"):
                with self.assertRaises(type(error)):
                    initialize_client()
                self.assertEqual(factory.call_count, attempts)

    def test_source_error_classification_and_redaction(self):
        for error, expected in ((TimeoutError("secret-url"), "TIMEOUT"),
                                (AttributeError("secret-cookie"), "JM_SDK_INCOMPATIBLE"),
                                (ConnectionError("secret-password"), "NETWORK")):
            result = classify_error(error, "metadata")
            self.assertEqual(result["error"]["code"], expected)
            self.assertNotIn("secret", json.dumps(result))
        wrapper = RuntimeError("sensitive SDK message")
        wrapper.__cause__ = TimeoutError("sensitive proxy URL")
        self.assertEqual(classify_error(wrapper, "metadata")["error"]["code"], "TIMEOUT")

    def test_sdk_metadata_and_stable_pages(self):
        client = SDK()
        self.assertEqual(handle({"operation": "metadata", "id": "42"}, client)["chapters"], [{"id": "52", "title": "第一章"}])
        self.assertEqual(handle({"operation": "pages", "chapter_id": "52"}, client)["pages"], ["jm:52:0", "jm:52:1"])

    def test_sdk_decoder_and_size_limit(self):
        with tempfile.TemporaryDirectory() as root:
            destination = Path(root) / "image.part"
            client = SDK()
            request = {"operation": "download", "url": "jm:52:1", "destination": str(destination), "max_bytes": 30}
            self.assertEqual(handle(request, client), {})
            self.assertEqual(client.image, "image1")
            self.assertEqual(destination.read_bytes(), b"decoded")
            destination.unlink()
            request["max_bytes"] = 1
            self.assertEqual(handle(request, client)["error"]["code"], "SIZE_LIMIT")
            self.assertFalse(destination.exists())
            self.assertFalse(list(Path(root).glob("*.jpg")))

    def test_retry_all_fail_exception_unwraps_inner_errors_and_retries_client_init(self):
        class RequestRetryAllFailException(Exception):
            def __init__(self, msg, context):
                super().__init__(msg)
                self.context = context

            @property
            def errors(self):
                return self.context.get("retry_errors", [])

        class DNSError(Exception):
            pass

        class ResponseUnexpectedException(Exception):
            def __init__(self, msg, resp):
                super().__init__(msg)
                self.resp = resp

        # 1. Timeout inside retry_errors -> TIMEOUT + redacted
        timeout_exc = RequestRetryAllFailException(
            "secret-domain failed",
            {"retry_errors": [{"domain": "secret.example", "error": TimeoutError("secret timeout")}]},
        )
        res_timeout = classify_error(timeout_exc, "album_metadata")
        self.assertEqual(res_timeout["error"]["code"], "TIMEOUT")
        self.assertEqual(res_timeout["error"]["diagnostic"]["exceptions"], ["RequestRetryAllFailException", "TimeoutError"])
        self.assertNotIn("secret", json.dumps(res_timeout))

        # 2. curl_cffi DNSError inside retry_errors during client_init -> NETWORK (never JM_CONFIG_ERROR)
        dns_exc = RequestRetryAllFailException(
            "dns failed",
            {"retry_errors": [{"domain": "secret.example", "error": DNSError("secret lookup")}]},
        )
        res_dns = classify_error(dns_exc, "client_init")
        self.assertEqual(res_dns["error"]["code"], "NETWORK")
        self.assertNotIn("secret", json.dumps(res_dns))

        # 3. ResponseUnexpectedException with .resp.status_code=502 -> SERVER_ERROR
        bad_gw = RequestRetryAllFailException(
            "502",
            {"retry_errors": [{"error": ResponseUnexpectedException("secret html", type("R", (), {"status_code": 502})())}]},
        )
        self.assertEqual(classify_error(bad_gw, "album_metadata")["error"]["code"], "SERVER_ERROR")
        self.assertEqual(classify_error(bad_gw, "album_metadata")["error"]["diagnostic"]["http_status"], 502)

        # 4. Empty retry_errors still avoids JM_CONFIG_ERROR / JM_CLIENT_ERROR
        empty_exc = RequestRetryAllFailException("all failed", {"retry_errors": []})
        self.assertEqual(classify_error(empty_exc, "client_init")["error"]["code"], "NETWORK")
        self.assertEqual(classify_error(empty_exc, "album_metadata")["error"]["code"], "NETWORK")

        # 5. initialize_client retries RequestRetryAllFailException instead of failing on attempt 1
        client = object()
        with patch("hentai_telegram.providers.jm_adapter.make_client", side_effect=[dns_exc, client]) as factory, patch(
            "hentai_telegram.providers.jm_adapter.time.sleep"
        ):
            self.assertIs(initialize_client(), client)
            self.assertEqual(factory.call_count, 2)

    def test_make_client_enables_domain_failover_and_falls_back_from_updated_list(self):
        import os
        import sys
        import types

        from hentai_telegram.providers.jm_adapter import make_client

        class RequestRetryAllFailException(Exception):
            pass

        captured_options = []
        client_obj = object()
        fake_config = types.SimpleNamespace(
            DOMAIN_API_LIST=["a.example", "b.example", "c.example", "d.example"],
            DOMAIN_API_UPDATED_LIST=["stale.example"],
            FLAG_API_CLIENT_AUTO_UPDATE_DOMAIN=True,
        )

        class FakeOption:
            def __init__(self, raw):
                self.raw = raw

            def new_jm_client(self):
                if fake_config.FLAG_API_CLIENT_AUTO_UPDATE_DOMAIN:
                    raise RequestRetryAllFailException("updated domains failed")
                return client_obj

        class FakeJmOption:
            @staticmethod
            def construct(options):
                captured_options.append(options)
                return FakeOption(options)

        fake_mod = types.SimpleNamespace(JmOption=FakeJmOption, JmModuleConfig=fake_config)
        with patch.dict(sys.modules, {"jmcomic": fake_mod}), patch.dict(os.environ, {}, clear=False):
            os.environ.pop("JM_API_DOMAINS", None)
            result = make_client()
        self.assertIs(result, client_obj)
        self.assertGreaterEqual(captured_options[0]["client"]["retry_times"], 3)
        self.assertTrue(fake_config.FLAG_API_CLIENT_AUTO_UPDATE_DOMAIN)

        # Custom JM_API_DOMAINS scales retry_times smoothly up to domain count - 1 (capped at 5)
        captured_options.clear()
        fake_config.FLAG_API_CLIENT_AUTO_UPDATE_DOMAIN = True
        with (
            patch.dict(sys.modules, {"jmcomic": fake_mod}),
            patch.dict(os.environ, {"JM_API_DOMAINS": "d1.test,d2.test,d3.test,d4.test,d5.test"}),
            patch.object(FakeOption, "new_jm_client", return_value=client_obj),
        ):
            self.assertIs(make_client(), client_obj)
        self.assertEqual(captured_options[0]["client"]["retry_times"], 4)
        self.assertEqual(captured_options[0]["client"]["domain"], ["d1.test", "d2.test", "d3.test", "d4.test", "d5.test"])


if __name__ == "__main__":
    unittest.main()
