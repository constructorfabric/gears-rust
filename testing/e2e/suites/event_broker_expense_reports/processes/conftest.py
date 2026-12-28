"""The running stacks that tests share or start, and tenants of its own for each test."""

from __future__ import annotations

import os
from pathlib import Path

import pytest

from .stack import BINARIES, Stack

HERE = Path(__file__).resolve().parent
BINARIES_VARIABLE = "EBXR_BIN_DIR"
CRASHED_WORKERS = pytest.StashKey[list[str]]()
# The tests on the shared stack take 13. Its worker serves the whole pool and prepares the tenants
# one after another, so a larger pool takes more of the 30 s that the worker has to start.
SHARED_STACK_TENANTS = 16


def pytest_collection_modifyitems(items):
    """Bounds each test body at 60 s, and leaves what a fixture starts to the bounds of a start.

    A test holds several waits of up to 10 s. A single stuck one fails with its own message before
    the 60 s.
    """
    for item in items:
        if HERE in Path(str(item.fspath)).resolve().parents:
            item.add_marker(pytest.mark.timeout(60, func_only=True))


@pytest.hookimpl(optionalhook=True)
def pytest_testnodedown(node, error):
    """Notes a pytest-xdist worker that died; a worker that finished has no error."""
    if error:
        node.config.stash.setdefault(CRASHED_WORKERS, []).append(node.gateway.id)


def pytest_sessionfinish(session):
    """Fails a run that lost a worker but would pass or report that it found no tests.

    pytest-xdist reports a failed test only for a worker that dies during a test, not for one
    that dies while it collects, or after its last test but before it reports that it finished.
    """
    crashed = session.config.stash.get(CRASHED_WORKERS, [])
    if crashed and session.exitstatus in (
        pytest.ExitCode.OK,
        pytest.ExitCode.NO_TESTS_COLLECTED,
    ):
        session.exitstatus = pytest.ExitCode.TESTS_FAILED
        reporter = session.config.pluginmanager.get_plugin("terminalreporter")
        reporter.write_line(f"The run fails: worker {', '.join(crashed)} crashed", red=True)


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
    stack = Stack(
        binaries,
        tmp_path_factory.mktemp("expense-reports-stack"),
        tenant_pool_size=SHARED_STACK_TENANTS,
    )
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
