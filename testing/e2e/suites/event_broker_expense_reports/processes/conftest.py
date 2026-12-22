"""The running stacks that tests share or start, and tenants of its own for each test."""

from __future__ import annotations

import os
from pathlib import Path

import pytest

from .stack import BINARIES, Stack

HERE = Path(__file__).resolve().parent
BINARIES_VARIABLE = "EBXR_BIN_DIR"


def pytest_collection_modifyitems(items):
    """Bounds each test body at 60 s, and leaves the start of the stack to its own bounds.

    A test holds several waits of up to 10 s. A single stuck one fails with its own message before
    the 60 s.
    """
    for item in items:
        if HERE in Path(str(item.fspath)).resolve().parents:
            item.add_marker(pytest.mark.timeout(60, func_only=True))


@pytest.fixture(scope="session")
def binaries():
    """The folder of the four programs."""
    folder = os.environ.get(BINARIES_VARIABLE)
    if folder is None:
        pytest.skip(
            f"{BINARIES_VARIABLE} is not set; "
            "run: make e2e-event-broker-expense-reports-processes"
        )
    programs = Path(folder).resolve()
    unusable = [
        name
        for name in BINARIES
        if not ((programs / name).is_file() and os.access(programs / name, os.X_OK))
    ]
    if unusable:
        pytest.fail(
            f"{BINARIES_VARIABLE}={folder} has no executable {', '.join(unusable)}", pytrace=False
        )
    return programs


@pytest.fixture(scope="session")
def stack(binaries, tmp_path_factory):
    stack = Stack(binaries, tmp_path_factory.mktemp("expense-reports-stack"))
    with stack.stopped_at_the_end():
        stack.start()
        yield stack


@pytest.fixture
def new_platform(binaries, tmp_path_factory):
    """A flight-control of its own, with an empty registry; nothing else runs on it."""
    platform = Stack(binaries, tmp_path_factory.mktemp("expense-reports-platform"))
    with platform.stopped_at_the_end():
        platform.start_flight_control()
        yield platform


@pytest.fixture(scope="session")
def pod_platform(binaries, tmp_path_factory):
    """A platform with a broker, for tests that start an api or a worker of their own.

    On the shared stack those would join its Directory, whose whole list a test asserts. This
    broker accepts a token for only 1 s after it expired.
    """
    platform = Stack(binaries, tmp_path_factory.mktemp("expense-reports-pods"))
    with platform.stopped_at_the_end():
        platform.start_platform(clock_skew_leeway="1s")
        yield platform


@pytest.fixture(autouse=True)
def every_server_still_runs(request):
    """After each test on a running stack, names a process that exited, with its last log."""
    # A test that does not use a stack must not start it.
    stacks = [
        request.getfixturevalue(name)
        for name in ("stack", "pod_platform")
        if name in request.fixturenames
    ]
    yield
    for stack in stacks:
        stack.require_every_server_running()


@pytest.fixture
def tenant(stack):
    """A tenant no other test uses."""
    return stack.unused_tenant()


@pytest.fixture
def other_tenant(stack):
    """A second tenant no other test uses."""
    return stack.unused_tenant()
