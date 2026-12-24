"""A relay between an api and its broker that records which requests the api sends."""

from __future__ import annotations

import asyncio
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager

import httpx

STREAM = "GET /event-broker/v1/events:stream"
STREAMS_BOUND_SECONDS = 10


class BrokerRelay:
    """Forwards every byte unchanged, and records each request before the broker gets it."""

    def __init__(self, broker_url: str):
        self.url = ""
        # Each as its method and its path, without the query.
        self.calls: list[str] = []
        # What the relay could not forward or read; a test asserts that there is none.
        self.failures: list[str] = []
        self._broker = httpx.URL(broker_url)
        self._connections: set[asyncio.Task] = set()
        self._recorded = asyncio.Condition()

    async def calls_until_both_streams(self, start: int) -> list[str]:
        """The calls from index `start` on, once a feed's two consumers asked for their streams."""
        try:
            async with asyncio.timeout(STREAMS_BOUND_SECONDS), self._recorded:
                await self._recorded.wait_for(lambda: self.calls[start:].count(STREAM) >= 2)
        except TimeoutError:
            raise AssertionError(
                f"no two streams within {STREAMS_BOUND_SECONDS} s: {self.calls[start:]}"
            ) from None
        return self.calls[start:]

    async def close(self) -> None:
        for connection in self._connections:
            connection.cancel()
        await asyncio.gather(*self._connections, return_exceptions=True)

    async def accept(self, api: asyncio.StreamReader, to_api: asyncio.StreamWriter) -> None:
        """Serves one connection of the api, until either side closes it."""
        connection = asyncio.current_task()
        self._connections.add(connection)
        writers = [to_api]
        directions = []
        try:
            broker, to_broker = await asyncio.open_connection(self._broker.host, self._broker.port)
            writers.append(to_broker)
            directions = [
                asyncio.create_task(self._forward_requests(api, to_broker)),
                asyncio.create_task(_forward(broker, to_api)),
            ]
            done, _ = await asyncio.wait(directions, return_when=asyncio.FIRST_COMPLETED)
            for direction in done:
                direction.result()
        except (ConnectionError, asyncio.IncompleteReadError):
            # One side closed; an api that lost its broker shows it in the test's own asserts.
            pass
        except Exception as error:
            self.failures.append(f"{type(error).__name__}: {error}")
        finally:
            for direction in directions:
                direction.cancel()
            for writer in writers:
                writer.close()
            self._connections.discard(connection)

    async def _forward_requests(
        self, api: asyncio.StreamReader, to_broker: asyncio.StreamWriter
    ) -> None:
        while True:
            head = await api.readuntil(b"\r\n\r\n")
            request, *lines = head.decode().rstrip("\r\n").split("\r\n")
            method, target, version = request.split(" ")
            headers = {
                name.lower(): value.strip()
                for name, _, value in (line.partition(":") for line in lines)
            }
            if version != "HTTP/1.1" or "transfer-encoding" in headers:
                raise ValueError(f"cannot tell where this request ends: {request}")
            async with self._recorded:
                self.calls.append(f"{method} {target.partition('?')[0]}")
                self._recorded.notify_all()
            body = await api.readexactly(int(headers.get("content-length", "0")))
            to_broker.write(head + body)
            await to_broker.drain()


async def _forward(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
    while data := await reader.read(65536):
        writer.write(data)
        await writer.drain()


@asynccontextmanager
async def relay_to(broker_url: str) -> AsyncIterator[BrokerRelay]:
    """A running relay; at the end it closes every connection that it holds."""
    relay = BrokerRelay(broker_url)
    server = await asyncio.start_server(relay.accept, "127.0.0.1", 0)
    relay.url = f"http://127.0.0.1:{server.sockets[0].getsockname()[1]}"
    try:
        yield relay
    finally:
        server.close()
        await relay.close()
