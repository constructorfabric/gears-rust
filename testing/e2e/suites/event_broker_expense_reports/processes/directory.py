"""Reads the Directory: which gears run, and in what state."""

from __future__ import annotations

import asyncio
import time

import httpx

HEALTHY_BOUND_SECONDS = 30
POLL_INTERVAL_SECONDS = 0.1


async def gears_once_healthy(
    flight_control_url: str, token: str, gear: str, instances: int
) -> list[dict]:
    """Every listed gear, once `gear` has `instances` instances and all are healthy.

    An instance is listed as `registered` until its process reports it serving, which can be after
    the process is ready.
    """
    deadline = time.monotonic() + HEALTHY_BOUND_SECONDS
    async with httpx.AsyncClient(
        base_url=flight_control_url, timeout=10, trust_env=False
    ) as directory:
        while True:
            response = await directory.get(
                "/service-discovery/v1/gears", headers={"authorization": f"Bearer {token}"}
            )
            assert response.status_code == 200, response.text
            gears = response.json()
            states = [
                instance["state"]
                for listed in gears
                if listed["name"] == gear
                for instance in listed["instances"]
            ]
            if states == ["healthy"] * instances:
                return gears
            assert time.monotonic() < deadline, (
                f"{gear} had not {instances} healthy instances within "
                f"{HEALTHY_BOUND_SECONDS} s; last answer: {gears}"
            )
            await asyncio.sleep(POLL_INTERVAL_SECONDS)
