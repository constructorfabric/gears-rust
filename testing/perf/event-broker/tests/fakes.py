"""Scripted stand-ins for the stack's docker, HTTP and clock seam."""

from pathlib import Path

from runner.env import CommandResult, HttpResponse, LoadResult

HttpCall = (
    tuple[str, str, dict | None]
    | tuple[str, str, dict | None, dict[str, str] | Path]
    | tuple[str, str, dict | None, dict[str, str], Path]
    | tuple[str, str, dict, dict[str, str] | None, Path | None]
    | tuple[str, str, dict, dict[str, str], int, float]
)


class FakeCommands:
    def __init__(self, script: list[tuple[list[str], CommandResult | int | BaseException]]):
        self._script = list(script)
        self.calls: list[list[str]] = []

    def capture(self, argv: list[str]) -> CommandResult:
        result = self._next(argv)
        assert isinstance(result, CommandResult), f"stream was scripted for {argv}"
        return result

    def stream(self, argv: list[str]) -> int:
        result = self._next(argv)
        assert isinstance(result, int), f"capture was scripted for {argv}"
        return result

    def assert_done(self) -> None:
        assert self._script == [], f"unused script: {self._script}"

    def _next(self, argv: list[str]) -> CommandResult | int:
        self.calls.append(argv)
        assert self._script, f"unscripted command {argv}"
        expected, result = self._script.pop(0)
        assert argv == expected, f"command {argv} != scripted {expected}"
        if isinstance(result, BaseException):
            raise result
        return result


class FakeHttp:
    def __init__(
        self,
        script: list[tuple[HttpCall, HttpResponse | LoadResult | BaseException]],
    ):
        self._script = list(script)
        self.calls: list[HttpCall] = []

    def get(self, url: str, ca_pem: Path | None = None) -> HttpResponse:
        if ca_pem is None:
            return self._next(("GET", url, None))
        return self._next(("GET", url, None, ca_pem))

    def post_json(
        self,
        url: str,
        body: dict,
        headers: dict[str, str] | None = None,
        ca_pem: Path | None = None,
    ) -> HttpResponse:
        call = ("POST", url, body)
        if headers is not None:
            call += (headers,)
        if ca_pem is not None:
            call += (ca_pem,)
        return self._next(call)

    def post_json_load(
        self, url: str, body: dict, headers: dict[str, str], *, connections: int, seconds: float
    ) -> LoadResult:
        return self._next(("LOAD", url, body, headers, connections, seconds))

    def post_form(
        self, url: str, fields: dict[str, str], *, ca_pem: Path | None = None
    ) -> HttpResponse:
        if ca_pem is None:
            return self._next(("POST", url, fields))
        return self._next(("POST", url, fields, ca_pem))

    def get_query(self, url, params, headers=None, *, ca_pem=None):
        return self._next(("GET", url, params, headers, ca_pem))

    def put_json(self, url, body, headers=None, *, ca_pem=None):
        return self._next(("PUT", url, body, headers, ca_pem))

    def assert_done(self) -> None:
        assert self._script == [], f"unused script: {self._script}"

    def _next(self, call: HttpCall) -> HttpResponse | LoadResult:
        self.calls.append(call)
        assert self._script, f"unscripted request {call}"
        expected, result = self._script.pop(0)
        assert call == expected, f"request {call} != scripted {expected}"
        if isinstance(result, BaseException):
            raise result
        return result


class FakeClock:
    def __init__(self, start: float):
        self.now = start
        self.sleeps: list[float] = []

    def monotonic(self) -> float:
        return self.now

    def sleep(self, seconds: float) -> None:
        self.sleeps.append(seconds)
        self.now += seconds
