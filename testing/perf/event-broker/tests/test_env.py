import sys
import threading
import urllib.request
from collections.abc import Iterator
from dataclasses import dataclass
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

from runner.env import CommandResult, HttpResponse, real_env


# Plumbing: a loopback HTTP server that answers every GET with one scripted response, or with
# `raw` bytes as they are when set.


@dataclass
class LoopbackServer:
    url: str
    status: int = 200
    body: bytes = b""
    raw: bytes | None = None


@pytest.fixture
def server() -> Iterator[LoopbackServer]:
    class Handler(BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            if scripted.raw is not None:
                self.wfile.write(scripted.raw)
                return
            self.send_response(scripted.status)
            self.send_header("Content-Length", str(len(scripted.body)))
            self.end_headers()
            self.wfile.write(scripted.body)

        def log_message(self, *args: object) -> None:
            pass

    httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    scripted = LoopbackServer(url=f"http://127.0.0.1:{httpd.server_address[1]}")
    thread = threading.Thread(target=httpd.serve_forever, daemon=True)
    thread.start()
    try:
        yield scripted
    finally:
        httpd.shutdown()
        httpd.server_close()
        thread.join()


def test_real_http_bypasses_a_configured_proxy_for_loopback(server, monkeypatch):
    monkeypatch.setenv("http_proxy", "http://127.0.0.1:9")
    monkeypatch.setenv("HTTP_PROXY", "http://127.0.0.1:9")
    monkeypatch.delenv("no_proxy", raising=False)
    monkeypatch.delenv("NO_PROXY", raising=False)
    # `urlopen` reuses the global opener an earlier call built; clearing it makes a plain
    # `urlopen` build one from this test's proxy settings.
    monkeypatch.setattr(urllib.request, "_opener", None)
    server.status = 200
    server.body = b"ok"

    response = real_env().http.get(f"{server.url}/x")

    assert response == HttpResponse(200, b"ok")


def test_real_http_returns_an_error_status_as_a_response(server):
    server.status = 503
    server.body = b"busy"

    response = real_env().http.get(f"{server.url}/x")

    assert response == HttpResponse(503, b"busy")


def test_real_http_turns_a_protocol_error_into_a_connection_error(server):
    server.raw = b"NOT HTTP\r\n\r\n"

    with pytest.raises(ConnectionError) as error:
        real_env().http.get(f"{server.url}/x")

    assert type(error.value) is ConnectionError
    assert str(error.value) == "BadStatusLine: NOT HTTP\r\n"


def test_real_commands_capture_keeps_non_utf8_output():
    argv = [sys.executable, "-c", "import sys; sys.stdout.buffer.write(b'\\xff')"]

    result = real_env().commands.capture(argv)

    assert result == CommandResult(0, "\udcff", "")
