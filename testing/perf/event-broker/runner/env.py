"""The stack's only access to docker, HTTP and the clock, so tests can script all three."""

import http.client
import json
import ssl
import subprocess
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from collections import Counter
from collections.abc import Iterator
from concurrent.futures import FIRST_EXCEPTION, ThreadPoolExecutor, wait
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path
from typing import Protocol

_HTTP_TIMEOUT_SECONDS = 5
# The suite only calls the broker on loopback, so no proxy from the environment applies.
_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))


@dataclass(frozen=True)
class CommandResult:
    returncode: int
    stdout: str
    stderr: str


@dataclass(frozen=True)
class HttpResponse:
    status: int
    body: bytes


@dataclass(frozen=True)
class LoadResult:
    """What `post_json_load` got back: each distinct answer with its count, over `seconds`."""

    answers: dict[HttpResponse, int]
    seconds: float


class Commands(Protocol):
    def capture(self, argv: list[str]) -> CommandResult:
        """Runs `argv` with its output captured as text; a byte that is not UTF-8 becomes a
        surrogate."""

    def stream(self, argv: list[str]) -> int:
        """Runs `argv` with its output on the terminal; returns the exit code."""


class Http(Protocol):
    def get(self, url: str, ca_pem: Path | None = None) -> HttpResponse:
        """Raises `OSError` when it cannot connect."""

    def post_json(
        self,
        url: str,
        body: dict,
        headers: dict[str, str] | None = None,
        ca_pem: Path | None = None,
    ) -> HttpResponse:
        """Raises `OSError` when it cannot connect."""

    def post_json_load(
        self, url: str, body: dict, headers: dict[str, str], *, connections: int, seconds: float
    ) -> LoadResult:
        """Posts `body` to an `http` URL for `seconds` over `connections` connections at once;
        each stays open and sends its next request when it has the answer. Raises `OSError` when
        one breaks."""

    def post_form(
        self, url: str, fields: dict[str, str], *, ca_pem: Path | None = None
    ) -> HttpResponse:
        """Raises `OSError` when it cannot connect."""

    def get_query(
        self,
        url: str,
        params: dict[str, str],
        headers: dict[str, str] | None = None,
        *,
        ca_pem: Path | None = None,
    ) -> HttpResponse:
        """Raises `OSError` when it cannot connect."""

    def put_json(
        self,
        url: str,
        body: dict,
        headers: dict[str, str] | None = None,
        *,
        ca_pem: Path | None = None,
    ) -> HttpResponse:
        """Raises `OSError` when it cannot connect."""


class Clock(Protocol):
    def monotonic(self) -> float: ...

    def sleep(self, seconds: float) -> None: ...


@dataclass(frozen=True)
class StackEnv:
    commands: Commands
    http: Http
    clock: Clock


class _RealCommands:
    def capture(self, argv: list[str]) -> CommandResult:
        # Not subprocess's text mode, which turns `\r\n` into `\n`.
        done = subprocess.run(argv, capture_output=True, check=False)
        return CommandResult(
            done.returncode,
            done.stdout.decode("utf-8", "surrogateescape"),
            done.stderr.decode("utf-8", "surrogateescape"),
        )

    def stream(self, argv: list[str]) -> int:
        return subprocess.run(argv, check=False).returncode


class _RealHttp:
    def get(self, url: str, ca_pem: Path | None = None) -> HttpResponse:
        return self._send(urllib.request.Request(url), _opener_for(ca_pem))

    def post_json(
        self,
        url: str,
        body: dict,
        headers: dict[str, str] | None = None,
        ca_pem: Path | None = None,
    ) -> HttpResponse:
        request = urllib.request.Request(
            url,
            data=json.dumps(body).encode(),
            headers={"Content-Type": "application/json", **(headers or {})},
            method="POST",
        )
        return self._send(request, _opener_for(ca_pem))

    def post_json_load(
        self, url: str, body: dict, headers: dict[str, str], *, connections: int, seconds: float
    ) -> LoadResult:
        request = urllib.request.Request(
            url,
            data=json.dumps(body).encode(),
            headers={"Content-Type": "application/json", **headers},
            method="POST",
        )
        opened: list[http.client.HTTPConnection] = []
        with _failures_without_their_text(request):
            try:
                for _ in range(connections):
                    connection = http.client.HTTPConnection(
                        request.host, timeout=_HTTP_TIMEOUT_SECONDS
                    )
                    opened.append(connection)
                    connection.connect()
                    # `http.client` would silently open a new connection for one the server closed.
                    connection.auto_open = 0
                return _load(opened, request, seconds)
            finally:
                for connection in opened:
                    connection.close()

    def post_form(
        self, url: str, fields: dict[str, str], *, ca_pem: Path | None = None
    ) -> HttpResponse:
        request = urllib.request.Request(
            url,
            data=urllib.parse.urlencode(fields).encode(),
            headers={"Content-Type": "application/x-www-form-urlencoded"},
            method="POST",
        )
        return self._send(request, _opener_for(ca_pem))

    def get_query(self, url, params, headers=None, *, ca_pem=None):
        query = urllib.parse.urlencode(params)
        request = urllib.request.Request(f"{url}?{query}", headers=headers or {})
        return self._send(request, _opener_for(ca_pem))

    def put_json(self, url, body, headers=None, *, ca_pem=None):
        request = urllib.request.Request(
            url,
            data=json.dumps(body).encode(),
            headers={"Content-Type": "application/json", **(headers or {})},
            method="PUT",
        )
        return self._send(request, _opener_for(ca_pem))

    def _send(
        self, request: urllib.request.Request, opener: urllib.request.OpenerDirector = _OPENER
    ) -> HttpResponse:
        # A non-2xx answer is a response, not a connection failure.
        with _failures_without_their_text(request):
            try:
                with opener.open(request, timeout=_HTTP_TIMEOUT_SECONDS) as response:
                    return HttpResponse(response.status, response.read())
            except urllib.error.HTTPError as error:
                return HttpResponse(error.code, error.read())


@contextmanager
def _failures_without_their_text(request: urllib.request.Request) -> Iterator[None]:
    """A broken HTTP answer is a connection failure, which the broker polls retry like a refused
    connection. Both raises leave out the original text, even from a traceback: it holds a line of
    the answer, which can echo a secret, or the refused header, which can be the bearer."""
    try:
        yield
    except http.client.HTTPException as error:
        raise ConnectionError(f"broken HTTP answer: {type(error).__name__}") from None
    except ValueError:
        raise ValueError(
            f"{request.get_method()} {request.full_url} was not sent: "
            "the URL or a header is not valid"
        ) from None


def _load(
    opened: list[http.client.HTTPConnection], request: urllib.request.Request, seconds: float
) -> LoadResult:
    """Sends `request` over all `opened` connections at once, one thread each, for `seconds`. The
    time runs from the common start to the last answer. The first failure ends the other threads
    after their request in flight."""
    headers = dict(request.header_items())
    started: list[float] = []
    ready = threading.Barrier(len(opened), action=lambda: started.append(time.monotonic()))
    stop = threading.Event()

    def send_in_turn(
        connection: http.client.HTTPConnection,
    ) -> tuple[Counter[HttpResponse], float]:
        answers: Counter[HttpResponse] = Counter()
        ready.wait()
        now = started[0]
        while now - started[0] < seconds and not stop.is_set():
            connection.request("POST", request.selector, request.data, headers)
            response = connection.getresponse()
            answers[HttpResponse(response.status, response.read())] += 1
            now = time.monotonic()
        return answers, now

    with ThreadPoolExecutor(len(opened)) as pool:
        try:
            threads = [pool.submit(send_in_turn, connection) for connection in opened]
            ended, _ = wait(threads, return_when=FIRST_EXCEPTION)
            results = [thread.result() for thread in ended]
        finally:
            # Leaving the pool joins its threads, so none may go on or stay at the barrier.
            stop.set()
            ready.abort()
    answers = sum((counted for counted, _ in results), Counter())
    return LoadResult(dict(answers), max(end for _, end in results) - started[0])


def _opener_for(ca_pem: Path | None) -> urllib.request.OpenerDirector:
    if ca_pem is None:
        return _OPENER
    context = ssl.create_default_context(cafile=str(ca_pem))
    return urllib.request.build_opener(
        urllib.request.ProxyHandler({}), urllib.request.HTTPSHandler(context=context)
    )


class _RealClock:
    def monotonic(self) -> float:
        return time.monotonic()

    def sleep(self, seconds: float) -> None:
        time.sleep(seconds)


def real_env() -> StackEnv:
    return StackEnv(commands=_RealCommands(), http=_RealHttp(), clock=_RealClock())
