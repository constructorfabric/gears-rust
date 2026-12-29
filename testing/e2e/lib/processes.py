"""Start, check and stop a program under test, from an edited copy of its committed
configuration."""

from __future__ import annotations

import ctypes
import os
import signal
import subprocess
import sys
import time
from pathlib import Path

SHUTDOWN_TIMEOUT = 5.0
KILL_TIMEOUT = 3.0
# Far above the few milliseconds for which a new child was seen to read as the harness's own.
EXECUTABLE_TIMEOUT = 5.0
EXECUTABLE_RECHECK = 0.001


def replace_once(text: str, old: str, new: str) -> str:
    if text.count(old) != 1:
        raise ValueError(f"expected one configuration anchor: {old.splitlines()[0]}")
    return text.replace(old, new, 1)


def _process_executable(pid: int) -> Path:
    if sys.platform == "darwin":
        buffer = ctypes.create_string_buffer(4096)
        if ctypes.CDLL("/usr/lib/libproc.dylib").proc_pidpath(pid, buffer, len(buffer)) <= 0:
            raise ProcessLookupError(f"cannot read executable for child {pid}")
        return Path(os.fsdecode(buffer.value))
    return Path(os.readlink(f"/proc/{pid}/exe"))


class Child:
    def __init__(self, binary: Path, config: Path, log: Path, args: list[str], env: dict[str, str]):
        self.binary = binary
        self.log = log
        self.started = time.monotonic()
        argv = [str(binary), "--config", str(config), *args]
        child_env = {
            name: os.environ[name]
            for name in ("PATH", "SystemRoot", "TMPDIR", "TEMP", "TMP")
            if name in os.environ
        }
        with log.open("xb") as stream:
            self.proc = subprocess.Popen(
                argv, cwd=config.parent, env={**child_env, **env}, stdout=stream,
                stderr=subprocess.STDOUT, start_new_session=os.name == "posix",
            )
        print(f"started pid={self.proc.pid} argv={argv!r} log={log}", flush=True)

    @property
    def pid(self) -> int:
        return self.proc.pid

    def owns_process(self) -> bool:
        if os.name != "posix":
            return self.proc.poll() is None
        harness = _process_executable(os.getpid())
        deadline = time.monotonic() + EXECUTABLE_TIMEOUT
        while self.proc.poll() is None:
            try:
                group = os.getpgid(self.pid)
                executable = _process_executable(self.pid)
            except (FileNotFoundError, ProcessLookupError):
                if self.proc.poll() is not None:
                    return False
                raise RuntimeError(f"cannot verify child identity for pid={self.pid}") from None
            if group == self.pid and executable == self.binary:
                return True
            if group != self.pid or executable != harness or time.monotonic() >= deadline:
                raise RuntimeError(
                    f"unexpected process group or executable for child pid={self.pid}: "
                    f"found process group {group} and executable {executable}; "
                    f"expected process group {self.pid} (the pid) and executable {self.binary}; "
                    f"started {time.monotonic() - self.started:.3f}s ago"
                )
            time.sleep(EXECUTABLE_RECHECK)
        return False

    def require_live(self) -> None:
        if not self.owns_process():
            raise RuntimeError(f"{self.binary.name} pid={self.pid} exited {self.proc.returncode}")

    def _signal(self, signum: int) -> None:
        if not self.owns_process():
            return
        try:
            if os.name == "posix":
                os.killpg(self.pid, signum)
            elif signum == signal.SIGTERM:
                self.proc.terminate()
            else:
                self.proc.kill()
        except ProcessLookupError:
            pass  # It ended since the check above.

    def wait(self, timeout: float) -> int:
        return self.proc.wait(timeout=timeout)

    def stop(self, force: bool = False) -> None:
        started = time.monotonic()
        running = self.proc.poll() is None
        kill = getattr(signal, "SIGKILL", signal.SIGTERM)
        self._signal(kill if force else signal.SIGTERM)
        try:
            status = self.wait(KILL_TIMEOUT if force else SHUTDOWN_TIMEOUT)
        except subprocess.TimeoutExpired:
            self._signal(kill)
            status = self.wait(KILL_TIMEOUT)
            raise RuntimeError(
                f"child pid={self.pid} needed forced shutdown (exit={status})"
            ) from None
        finally:
            print(
                f"cleanup pid={self.pid} exe={self.binary} status={self.proc.returncode} "
                f"elapsed={time.monotonic() - started:.3f}s",
                flush=True,
            )
        if os.name == "posix" and running and not force and status != 0:
            raise RuntimeError(f"child pid={self.pid} exited {status} during graceful shutdown")
