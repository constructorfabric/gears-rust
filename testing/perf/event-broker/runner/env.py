"""The stack's only access to docker, HTTP and the clock, so tests can script all three."""

import http.client
import json
import ssl
import subprocess
import time
import urllib.error
import urllib.parse
import urllib.request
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


class Commands(Protocol):
    def capture(self, argv: list[str]) -> CommandResult:
        """Runs `argv` with its output captured as text."""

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
        done = subprocess.run(
            argv, capture_output=True, encoding="utf-8", errors="surrogateescape", check=False
        )
        return CommandResult(done.returncode, done.stdout, done.stderr)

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
        # A non-2xx answer is a response, not a connection failure. A broken HTTP answer is a
        # connection failure, which the broker polls retry like a refused connection.
        try:
            with opener.open(request, timeout=_HTTP_TIMEOUT_SECONDS) as response:
                return HttpResponse(response.status, response.read())
        except urllib.error.HTTPError as error:
            return HttpResponse(error.code, error.read())
        except http.client.HTTPException as error:
            raise ConnectionError(f"{type(error).__name__}: {error}") from error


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
