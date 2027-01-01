import socket
import sys
import threading
import time
import traceback
import urllib.request
from collections.abc import Callable, Iterator
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

from runner import env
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


# Plumbing: a loopback HTTP/1.1 server that keeps each connection open and records its POSTs.
# `answer` gets the requests of the connection so far, the current one included. Header names are
# recorded in lower case.


@dataclass(frozen=True)
class SentRequest:
    path: str
    headers: dict[str, str]
    body: bytes


@dataclass(frozen=True)
class LoadAnswer:
    status: int = 200
    body: bytes = b"ok"
    close: bool = False
    raw: bytes | None = None


@dataclass
class LoadServer:
    host: str
    answer: Callable[[list[SentRequest]], LoadAnswer] = lambda requests: LoadAnswer()
    connections: list[list[SentRequest]] = field(default_factory=list)

    @property
    def url(self) -> str:
        return f"http://{self.host}/x"


@pytest.fixture
def load_server() -> Iterator[LoadServer]:
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"
        # One write per answer; without this the kernel may hold the body back.
        wbufsize = -1

        def setup(self) -> None:
            super().setup()
            self.requests: list[SentRequest] = []
            scripted.connections.append(self.requests)

        def do_POST(self) -> None:
            body = self.rfile.read(int(self.headers["Content-Length"]))
            headers = {name.lower(): value for name, value in self.headers.items()}
            self.requests.append(SentRequest(self.path, headers, body))
            answer = scripted.answer(self.requests)
            if answer.raw is not None:
                self.wfile.write(answer.raw)
                self.close_connection = True
                return
            self.send_response(answer.status)
            self.send_header("Content-Length", str(len(answer.body)))
            if answer.close:
                self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(answer.body)

        def log_message(self, *args: object) -> None:
            pass

    httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    scripted = LoadServer(host=f"127.0.0.1:{httpd.server_address[1]}")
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
    assert str(error.value) == "broken HTTP answer: BadStatusLine"


def test_a_broken_body_of_an_error_status_is_a_connection_error(server):
    server.raw = b"HTTP/1.1 503 X\r\nContent-Length: 9\r\n\r\nab"

    with pytest.raises(ConnectionError) as error:
        real_env().http.get(f"{server.url}/x")

    assert type(error.value) is ConnectionError
    assert str(error.value) == "broken HTTP answer: IncompleteRead"


def test_a_broken_answer_that_echoes_the_bearer_shows_it_in_no_message(server):
    headers = {"Authorization": "Bearer bearer-sentinel"}
    server.raw = b"Bearer bearer-sentinel\r\n\r\n"

    with pytest.raises(ConnectionError) as error:
        real_env().http.get_query(f"{server.url}/x", {}, headers)

    assert str(error.value) == "broken HTTP answer: BadStatusLine"
    assert "bearer-sentinel" not in "".join(traceback.format_exception(error.value))


@pytest.mark.parametrize(
    ("send", "request_line"),
    [
        (
            lambda http, url, headers: http.get_query(url, {"limit": "1"}, headers),
            "GET http://127.0.0.1:9/x?limit=1",
        ),
        (
            lambda http, url, headers: http.post_json(url, {}, headers),
            "POST http://127.0.0.1:9/x",
        ),
        (
            lambda http, url, headers: http.put_json(url, {}, headers),
            "PUT http://127.0.0.1:9/x",
        ),
    ],
    ids=["get", "post", "put"],
)
def test_a_bearer_that_is_no_legal_header_value_shows_in_no_message(send, request_line):
    headers = {"Authorization": "Bearer bearer-sentinel\n"}

    with pytest.raises(ValueError) as error:
        send(real_env().http, "http://127.0.0.1:9/x", headers)

    assert str(error.value) == f"{request_line} was not sent: the URL or a header is not valid"
    assert "bearer-sentinel" not in "".join(traceback.format_exception(error.value))


def test_a_load_sends_over_all_its_connections_at_once(load_server):
    first_requests = threading.Barrier(3)

    def answer(requests: list[SentRequest]) -> LoadAnswer:
        if len(requests) == 1:
            try:
                first_requests.wait(timeout=2)
            except threading.BrokenBarrierError:
                return LoadAnswer(500, b"alone")
        return LoadAnswer()

    load_server.answer = answer

    load = real_env().http.post_json_load(load_server.url, {}, {}, connections=3, seconds=0.2)

    served = sum(len(requests) for requests in load_server.connections)
    assert load.answers == {HttpResponse(200, b"ok"): served}


def test_a_load_keeps_its_connections_open_and_counts_every_answer(load_server):
    headers = {"X-ToolKit-Internal-Token": "sentinel"}

    load = real_env().http.post_json_load(
        load_server.url, {"a": 1}, headers, connections=3, seconds=0.2
    )

    sent = SentRequest(
        path="/x",
        headers={
            "host": load_server.host,
            "accept-encoding": "identity",
            "content-length": "8",
            "content-type": "application/json",
            "x-toolkit-internal-token": "sentinel",
        },
        body=b'{"a": 1}',
    )
    counts = [len(requests) for requests in load_server.connections]
    assert len(counts) == 3
    assert load_server.connections == [[sent] * count for count in counts]
    assert load.answers == {HttpResponse(200, b"ok"): sum(counts)}
    assert load.seconds >= 0.2


def test_a_load_counts_different_answers_apart(load_server):
    load_server.answer = lambda requests: (
        LoadAnswer(503, b"busy") if len(requests) == 2 else LoadAnswer()
    )

    load = real_env().http.post_json_load(load_server.url, {}, {}, connections=2, seconds=0.2)

    served = sum(len(requests) for requests in load_server.connections)
    assert load.answers == {HttpResponse(200, b"ok"): served - 2, HttpResponse(503, b"busy"): 2}


def test_the_time_of_a_load_runs_to_its_last_answer(load_server):
    def answer(requests: list[SentRequest]) -> LoadAnswer:
        if requests is load_server.connections[0]:
            time.sleep(0.3)
        return LoadAnswer()

    load_server.answer = answer

    load = real_env().http.post_json_load(load_server.url, {}, {}, connections=2, seconds=0.05)

    assert load.seconds >= 0.3


def test_a_load_leaves_the_opening_of_its_connections_out_of_its_time(load_server, monkeypatch):
    connect = socket.create_connection
    opened_at = []

    def slow_connect(*args, **kwargs) -> socket.socket:
        time.sleep(0.1)
        connection = connect(*args, **kwargs)
        opened_at.append(time.monotonic())
        return connection

    monkeypatch.setattr(socket, "create_connection", slow_connect)

    load = real_env().http.post_json_load(load_server.url, {}, {}, connections=2, seconds=0.05)

    assert len(opened_at) == 2
    assert 0.05 <= load.seconds <= time.monotonic() - opened_at[-1]


def client_threads(before: list[threading.Thread]) -> list[threading.Thread]:
    """The threads started since `before`, without the test server's own handler threads."""
    return [
        thread
        for thread in threading.enumerate()
        if thread not in before and "process_request_thread" not in thread.name
    ]


def test_a_server_that_closes_a_connection_ends_the_load(load_server, monkeypatch):
    connect = socket.create_connection
    sockets = []

    def recorded_connect(*args, **kwargs) -> socket.socket:
        sockets.append(connect(*args, **kwargs))
        return sockets[-1]

    monkeypatch.setattr(socket, "create_connection", recorded_connect)
    # Only one of the three connections is closed; the other two could go on for the 10 s.
    load_server.answer = lambda requests: LoadAnswer(
        close=requests is load_server.connections[0] and len(requests) == 2
    )
    threads_before = threading.enumerate()
    start = time.monotonic()

    with pytest.raises(ConnectionError) as error:
        real_env().http.post_json_load(load_server.url, {}, {}, connections=3, seconds=10.0)

    assert type(error.value) is ConnectionError
    assert str(error.value) == "broken HTTP answer: NotConnected"
    assert time.monotonic() - start < 5.0
    assert client_threads(threads_before) == []
    assert [each.fileno() for each in sockets] == [-1, -1, -1]


def test_a_server_that_does_not_answer_ends_the_load(load_server, monkeypatch):
    monkeypatch.setattr(env, "_HTTP_TIMEOUT_SECONDS", 0.1)
    test_over = threading.Event()

    def answer(requests: list[SentRequest]) -> LoadAnswer:
        test_over.wait(timeout=5)
        return LoadAnswer()

    load_server.answer = answer
    threads_before = threading.enumerate()

    try:
        with pytest.raises(TimeoutError) as error:
            real_env().http.post_json_load(load_server.url, {}, {}, connections=3, seconds=0.2)
    finally:
        test_over.set()

    assert str(error.value) == "timed out"
    assert client_threads(threads_before) == []


def test_a_load_whose_threads_cannot_all_start_ends(load_server, monkeypatch):
    submit = ThreadPoolExecutor.submit
    submitted = []

    def submit_two(self, function, *args):
        submitted.append(args)
        if len(submitted) == 3:
            raise RuntimeError("can't start new thread")
        return submit(self, function, *args)

    monkeypatch.setattr(ThreadPoolExecutor, "submit", submit_two)
    threads_before = threading.enumerate()

    with pytest.raises(RuntimeError) as error:
        real_env().http.post_json_load(load_server.url, {}, {}, connections=3, seconds=0.2)

    assert str(error.value) == "can't start new thread"
    assert client_threads(threads_before) == []
    assert [requests for requests in load_server.connections if requests] == []


@pytest.mark.parametrize(
    ("credential", "failure", "message"),
    [
        (
            "credential-sentinel\n",
            ValueError,
            "POST {url} was not sent: the URL or a header is not valid",
        ),
        ("credential-sentinel", ConnectionError, "broken HTTP answer: BadStatusLine"),
    ],
    ids=["illegal-header", "broken-answer"],
)
def test_a_load_shows_the_credential_in_no_message(credential, failure, message, load_server):
    load_server.answer = lambda requests: LoadAnswer(
        raw=requests[-1].headers["x-toolkit-internal-token"].encode() + b"\r\n\r\n"
    )
    headers = {"X-ToolKit-Internal-Token": credential}

    with pytest.raises(failure) as error:
        real_env().http.post_json_load(load_server.url, {}, headers, connections=3, seconds=0.2)

    assert str(error.value) == message.format(url=load_server.url)
    assert "credential-sentinel" not in "".join(traceback.format_exception(error.value))


def test_real_commands_capture_keeps_non_utf8_output():
    argv = [sys.executable, "-c", "import sys; sys.stdout.buffer.write(b'\\xff')"]

    result = real_env().commands.capture(argv)

    assert result == CommandResult(0, "\udcff", "")


def test_real_commands_capture_keeps_crlf_and_non_utf8_bytes_on_both_streams():
    program = (
        "import sys; sys.stdout.buffer.write(b'a\\r\\n\\xff'); "
        "sys.stderr.buffer.write(b'a\\r\\n\\xff')"
    )

    result = real_env().commands.capture([sys.executable, "-c", program])

    assert result == CommandResult(0, "a\r\n\udcff", "a\r\n\udcff")
