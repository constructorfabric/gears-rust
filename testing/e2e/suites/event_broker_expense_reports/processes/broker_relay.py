"""A relay between an api and its broker that records which requests the api sends, and as whom."""

from __future__ import annotations

import asyncio
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager

import httpx

STREAM = "GET /event-broker/v1/events:stream"
STREAMS_BOUND_SECONDS = 10


class BrokerRelay:
    """Forwards every byte unchanged, and records each request before the broker gets it."""

    def __init__(self, broker_url: str, users: dict[str, str]):
        """`users` holds each user's name by their token."""
        self.url = ""
        # Each as its user, and its method and path without the query. The user is None when the
        # request carried no token of `users`; the token itself must not reach a failure message.
        self.calls: list[tuple[str | None, str]] = []
        # What the relay could not forward or read; a test asserts that there is none.
        self.failures: list[str] = []
        self._broker = httpx.URL(broker_url)
        self._users = {f"Bearer {token}": user for token, user in users.items()}
        self._connections: set[asyncio.Task] = set()
        self._recorded = asyncio.Condition()

    async def calls_until_streams(self, user: str, streams: int) -> list[str]:
        """The calls of `user`, once their feeds' consumers asked for `streams` streams in all."""
        try:
            async with asyncio.timeout(STREAMS_BOUND_SECONDS), self._recorded:
                await self._recorded.wait_for(lambda: self._calls_of(user).count(STREAM) >= streams)
        except TimeoutError:
            calls = self._calls_of(user)
            raise AssertionError(
                f"{calls.count(STREAM)} of {streams} streams within {STREAMS_BOUND_SECONDS} s: "
                f"{calls}"
            ) from None
        return self._calls_of(user)

    def _calls_of(self, user: str) -> list[str]:
        return [call for caller, call in self.calls if caller == user]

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
            user = self._users.get(headers.get("authorization", ""))
            async with self._recorded:
                self.calls.append((user, f"{method} {target.partition('?')[0]}"))
                self._recorded.notify_all()
            body = await api.readexactly(int(headers.get("content-length", "0")))
            to_broker.write(head + body)
            await to_broker.drain()


async def _forward(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
    while data := await reader.read(65536):
        writer.write(data)
        await writer.drain()


@asynccontextmanager
async def relay_to(broker_url: str, users: dict[str, str]) -> AsyncIterator[BrokerRelay]:
    """A running relay; at the end it closes every connection that it holds."""
    relay = BrokerRelay(broker_url, users)
    server = await asyncio.start_server(relay.accept, "127.0.0.1", 0)
    relay.url = f"http://127.0.0.1:{server.sockets[0].getsockname()[1]}"
    try:
        yield relay
    finally:
        server.close()
        await relay.close()
