"""When the harness accepts a child as the process it started, and what it says when it does not."""

from __future__ import annotations

import os
import signal
import sys
from pathlib import Path

import pytest

from lib import processes

HARNESS = Path("/harness/python")
FOREIGN = Path("/somewhere/else")


@pytest.fixture
def child(tmp_path):
    script = tmp_path / "child"
    script.write_text("#!/bin/sh\nwhile :; do sleep 1; done\n", encoding="utf-8")
    script.chmod(0o755)
    child = processes.Child(script, tmp_path / "config.yaml", tmp_path / "child.log", [], {})
    yield child
    if child.proc.poll() is None:
        # The shell's `sleep` shares its process group.
        os.killpg(child.pid, signal.SIGKILL)
        child.proc.wait()


def _script_executables(patch, child, executables):
    """Each look at the child reads the next of `executables`; one look too many fails."""
    unread = list(executables)

    def read(pid):
        if pid == os.getpid():
            return HARNESS
        assert pid == child.pid
        return unread.pop(0)

    patch.setattr(processes, "_process_executable", read)
    return unread


def _script_clock(patch, child, steps=()):
    """The clock stands still except for each sleep, which advances it by the next of `steps`."""
    now = child.started = 100.0
    unused = list(steps)
    sleeps = []

    def sleep(seconds):
        nonlocal now
        sleeps.append(seconds)
        now += unused.pop(0)

    patch.setattr(processes.time, "monotonic", lambda: now)
    patch.setattr(processes.time, "sleep", sleep)
    return sleeps


@pytest.mark.skipif(sys.platform != "linux", reason="the expected text names what /proc reports")
def test_a_child_running_another_executable_fails_with_what_was_found_and_expected(
    child, monkeypatch,
):
    # A script runs as its interpreter, so the running executable is not the file started.
    with monkeypatch.context() as clock:
        clock.setattr(processes.time, "monotonic", lambda: child.started + 12.5)
        with pytest.raises(RuntimeError) as caught:
            child.owns_process()

    assert str(caught.value) == (
        f"unexpected process group or executable for child pid={child.pid}: "
        f"found process group {child.pid} and executable {Path('/bin/sh').resolve()}; "
        f"expected process group {child.pid} (the pid) and executable {child.binary}; "
        "started 12.500s ago"
    )


@pytest.mark.skipif(os.name != "posix", reason="the identity check reads process groups")
def test_a_child_that_reads_as_the_harness_twice_and_then_as_its_binary_is_owned(
    child, monkeypatch,
):
    with monkeypatch.context() as patch:
        unread = _script_executables(patch, child, [HARNESS, HARNESS, child.binary])
        sleeps = _script_clock(patch, child, [0.001, 0.001])
        owned = child.owns_process()

    assert (owned, unread, sleeps) == (True, [], [0.001, 0.001])


@pytest.mark.skipif(os.name != "posix", reason="the identity check reads process groups")
def test_a_child_that_still_reads_as_the_harness_after_five_seconds_fails(child, monkeypatch):
    with monkeypatch.context() as patch:
        unread = _script_executables(patch, child, [HARNESS, HARNESS, HARNESS])
        sleeps = _script_clock(patch, child, [4.75, 0.25])
        with pytest.raises(RuntimeError) as caught:
            child.owns_process()

    assert str(caught.value) == (
        f"unexpected process group or executable for child pid={child.pid}: "
        f"found process group {child.pid} and executable /harness/python; "
        f"expected process group {child.pid} (the pid) and executable {child.binary}; "
        "started 5.000s ago"
    )
    assert (unread, sleeps) == ([], [0.001, 0.001])


@pytest.mark.skipif(os.name != "posix", reason="the identity check reads process groups")
def test_a_child_that_exits_while_it_reads_as_the_harness_is_not_owned(child, monkeypatch):
    sleeps = []

    def exit_during_the_sleep(seconds):
        sleeps.append(seconds)
        os.killpg(child.pid, signal.SIGKILL)
        child.proc.wait()

    with monkeypatch.context() as patch:
        # A check that does not notice the exit would find the right group and executable.
        unread = _script_executables(patch, child, [HARNESS, child.binary])
        patch.setattr(processes.os, "getpgid", lambda pid: pid)
        patch.setattr(processes.time, "sleep", exit_during_the_sleep)
        owned = child.owns_process()

    assert (owned, unread, sleeps) == (False, [child.binary], [0.001])


@pytest.mark.skipif(os.name != "posix", reason="the identity check reads process groups")
def test_a_child_whose_binary_is_the_harness_executable_is_owned_on_the_first_read(
    child, monkeypatch,
):
    child.binary = HARNESS
    with monkeypatch.context() as patch:
        unread = _script_executables(patch, child, [HARNESS])
        sleeps = _script_clock(patch, child)
        owned = child.owns_process()

    assert (owned, unread, sleeps) == (True, [], [])


@pytest.mark.skipif(os.name != "posix", reason="the identity check reads process groups")
@pytest.mark.parametrize(
    ("executable", "group_offset"),
    [(FOREIGN, 0), (HARNESS, 1), (None, 1)],
    ids=["foreign-executable", "wrong-group-as-harness", "wrong-group-as-binary"],
)
def test_a_foreign_executable_or_process_group_fails_on_the_first_read(
    child, monkeypatch, executable, group_offset,
):
    found = executable or child.binary
    group = child.pid + group_offset
    with monkeypatch.context() as patch:
        unread = _script_executables(patch, child, [found])
        sleeps = _script_clock(patch, child)
        patch.setattr(processes.os, "getpgid", lambda pid: group)
        with pytest.raises(RuntimeError) as caught:
            child.owns_process()

    assert str(caught.value) == (
        f"unexpected process group or executable for child pid={child.pid}: "
        f"found process group {group} and executable {found}; "
        f"expected process group {child.pid} (the pid) and executable {child.binary}; "
        "started 0.000s ago"
    )
    assert (unread, sleeps) == ([], [])
