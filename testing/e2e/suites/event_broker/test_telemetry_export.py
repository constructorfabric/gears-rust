"""What a broker process still exports when it exits: its last spans and metric points."""

from __future__ import annotations

import json
import socket
import subprocess
import threading
from collections.abc import Iterator
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import httpx
import pytest

from lib.processes import replace_once

from .conftest import API_BASE, patch_backend, public_headers
from .topology import FlightControlBrokerEnv

_TRACES = "/v1/traces"
_METRICS = "/v1/metrics"
_TRACING_FLUSHED = "OpenTelemetry tracing flushed and shut down"
_METRICS_FLUSHED = "OpenTelemetry metrics flushed and shut down"


# ── An OTLP/HTTP receiver ─────────────────────────────────────────────────


class _Receiver(ThreadingHTTPServer):
    # Closing the server joins the request threads.
    daemon_threads = False

    def __init__(self):
        self._lock = threading.Lock()
        self._requests: list[tuple[str, bytes]] = []
        self._failures: list[str] = []
        super().__init__(("127.0.0.1", 0), _Export)

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.server_port}"

    def store(self, path: str, body: bytes) -> None:
        with self._lock:
            self._requests.append((path, body))

    def fail(self, reason: str) -> None:
        with self._lock:
            self._failures.append(reason)

    def handle_error(self, request, client_address) -> None:
        self.fail("a request ended in an exception")

    @property
    def failures(self) -> list[str]:
        with self._lock:
            return list(self._failures)

    def bodies(self, path: str) -> list[bytes]:
        with self._lock:
            return [body for posted, body in self._requests if posted == path]


class _Export(BaseHTTPRequestHandler):
    # Bounds the wait for a peer that connects and then sends too little.
    timeout = 5

    def do_POST(self) -> None:
        length = self.headers.get("content-length", "")
        try:
            body = self.rfile.read(int(length)) if length.isdecimal() else None
        except TimeoutError:
            body = None
        if self.path not in (_TRACES, _METRICS) or body is None or len(body) != int(length):
            self.server.fail(f"unreadable POST to {self.path}, content-length {length!r}")
            self.send_error(400)
            return
        self.server.store(self.path, body)
        self.send_response(200)
        self.send_header("content-type", "application/x-protobuf")
        self.send_header("content-length", "0")
        self.end_headers()

    def log_message(self, format, *args) -> None:
        pass


@contextmanager
def _receiver() -> Iterator[_Receiver]:
    server = _Receiver()
    thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.05})
    thread.start()
    try:
        yield server
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


# ── The protobuf fields the tests read ────────────────────────────────────


def _fields(message: bytes) -> Iterator[tuple[int, int | bytes]]:
    """Each field of a protobuf message as (number, value). Raises on malformed input."""
    offset = 0

    def take(size: int) -> bytes:
        nonlocal offset
        if offset + size > len(message):
            raise ValueError("truncated protobuf message")
        offset += size
        return message[offset - size:offset]

    def varint() -> int:
        value = 0
        for shift in range(0, 70, 7):
            byte = take(1)[0]
            value |= (byte & 0x7F) << shift
            if not byte & 0x80:
                return value
        raise ValueError("protobuf varint longer than ten bytes")

    while offset < len(message):
        number, wire_type = divmod(varint(), 8)
        if wire_type == 0:
            yield number, varint()
        elif wire_type == 1:
            yield number, take(8)
        elif wire_type == 2:
            yield number, take(varint())
        elif wire_type == 5:
            yield number, take(4)
        else:
            raise ValueError(f"unsupported protobuf wire type {wire_type}")


def _nested(message: bytes, number: int) -> list[bytes]:
    """The length-delimited values of one field, after the whole message has parsed."""
    values = [value for found, value in list(_fields(message)) if found == number]
    if not all(isinstance(value, bytes) for value in values):
        raise ValueError(f"protobuf field {number} is not length-delimited")
    return values


def _text(message: bytes, number: int) -> str:
    values = _nested(message, number)
    return values[-1].decode() if values else ""


def _items(bodies: list[bytes]) -> Iterator[bytes]:
    """The spans or the metrics of export requests."""
    for body in bodies:
        for resource in _nested(body, 1):
            for scope in _nested(resource, 2):
                yield from _nested(scope, 2)


def _span_names(receiver: _Receiver) -> list[str]:
    return [_text(span, 5) for span in _items(receiver.bodies(_TRACES))]


def _cache_points(receiver: _Receiver) -> list[dict[str, str]]:
    """The attributes of every `cluster_cache_ops` data point."""
    points = []
    for metric in _items(receiver.bodies(_METRICS)):
        if _text(metric, 1) != "cluster_cache_ops":
            continue
        for total in _nested(metric, 7):
            for point in _nested(total, 1):
                attributes = {}
                for attribute in _nested(point, 7):
                    for value in _nested(attribute, 2):
                        attributes[_text(attribute, 1)] = _text(value, 1)
                points.append(attributes)
    return points


# ── A broker that exports to the receiver ─────────────────────────────────


def _env(root, namespace, receiver, *, edit=lambda text: text, **kwargs) -> FlightControlBrokerEnv:
    exporter = {"kind": "otlp_http", "timeout_ms": 2500}
    telemetry = {
        "resource": {"service_name": "eb-telemetry"},
        "exporter": {**exporter, "endpoint": f"{receiver.url}{_TRACES}"},
        "tracing": {"enabled": True, "sampler": {"always_on": {}}},
        "metrics": {
            "enabled": True,
            "exporter": {**exporter, "endpoint": f"{receiver.url}{_METRICS}"},
        },
    }
    return FlightControlBrokerEnv(
        root,
        broker_config=lambda text, home, sidecars: edit(
            patch_backend(text, sidecars, namespace, home),
        ),
        broker_env={
            # The broker reads its telemetry settings from this variable only.
            "TOOLKIT_MODULE_CONFIG": json.dumps({"opentelemetry": telemetry}),
            # Ten minutes, so no periodic span export runs during a test.
            "OTEL_BSP_SCHEDULE_DELAY": "600000",
        },
        **kwargs,
    )


@pytest.mark.timeout(60, func_only=True)
def test_a_broker_that_cannot_bind_its_port_still_exports_its_spans(tmp_path):
    with _receiver() as receiver, socket.socket() as occupied:
        occupied.bind(("127.0.0.1", 0))
        occupied.listen()
        address = f"127.0.0.1:{occupied.getsockname()[1]}"

        def occupied_port(text: str) -> str:
            return replace_once(
                text, 'listen_addr: "127.0.0.1:0"', f'listen_addr: "{address}"',
            )

        with _env(
            tmp_path, "telemetry_bind", receiver, edit=occupied_port, refusal=True,
        ) as env:
            try:
                exit_code = env.wait_for_broker_exit(30)
            except subprocess.TimeoutExpired:
                pytest.fail("the broker kept running although its port was taken")
            log = env.log()

            assert receiver.failures == []
            spans = _span_names(receiver)
            points = _cache_points(receiver)
            print(f"exported after a failed bind: {len(spans)} spans, names {sorted(set(spans))}")

            assert exit_code == 1, log[-2000:]
            assert "address already in use" in log.lower(), log[-2000:]
            assert spans, "no span arrived"
            assert points == []
            assert _TRACING_FLUSHED in log, log[-2000:]

            occupied.close()
            env.restart_broker()
            # A refusal environment reads no base URL from the log; the port is the released one.
            env.base_url = f"http://{address}"
            env.wait_ready()


@pytest.mark.timeout(60, func_only=True)
def test_a_stopped_broker_exports_its_last_cache_write(tmp_path):
    with _receiver() as receiver:
        with _env(tmp_path, "telemetry_stop", receiver) as env:
            with httpx.Client(
                base_url=f"{env.base_url}{API_BASE}",
                headers=public_headers(),
                timeout=5.0,
                trust_env=False,
            ) as client:
                group = client.post("/consumer-groups")
                assert group.status_code == 201, env.redact(group.text)
                joined = client.post(
                    "/subscriptions",
                    json={
                        "consumer_group": group.json()["id"],
                        "client_agent": "telemetry-test",
                        "interests": [],
                        "session_timeout": "PT120S",
                    },
                )
                assert joined.status_code == 201, env.redact(joined.text)

            # A batch sent before the stop would prove nothing about the shutdown.
            early_spans = _span_names(receiver)
            assert "cluster.cache.put" not in early_spans, "the span left before the stop"
            early_metrics = len(receiver.bodies(_METRICS))
            assert early_metrics == 0, "metrics left before the stop"
            assert env.broker_running(), "the broker exited before the stop"

        log = env.log()
        assert receiver.failures == []
        spans = _span_names(receiver)
        points = _cache_points(receiver)
        print(
            f"exported by a stopped broker: {len(spans)} spans ({len(early_spans)} before the "
            f"stop), names {sorted(set(spans))}; {len(points)} cache points {points}"
        )

        assert "cluster.cache.put" in spans, sorted(set(spans))
        assert {"op": "put", "provider": "eb-memory", "result": "ok"} in points, points
        assert "deregistered from DirectoryService" in log, log[-2000:]
        assert _TRACING_FLUSHED in log, log[-2000:]
        assert _METRICS_FLUSHED in log, log[-2000:]
