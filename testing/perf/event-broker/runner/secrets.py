"""The run's platform secret: generated once, stored 0600, handed out by environment name."""

import os
import secrets as random_secrets
import stat
from pathlib import Path

SECRET_FILE = "toolkit_internal_secret"
PROCESS_SECRET_ENV = {
    "event-broker": ("APP__OOP_HTTP__INTERNAL_AUTH__SECRET",),
    "flight-control": (
        "APP__GEARS__GRPC_HUB__CONFIG__INTERNAL_AUTH__SECRET",
        "APP__GEARS__API_GATEWAY__CONFIG__INTERNAL_AUTH__SECRET",
    ),
    "policy": ("APP__OOP_HTTP__INTERNAL_AUTH__SECRET",),
}


class SecretError(Exception):
    """A secret the suite refuses to create or hand out; the message is the refusal text."""


def ensure_run_secret(run_dir: Path) -> Path:
    """Create `run_dir` and its 0600 `toolkit_internal_secret` if absent; return the path."""
    run_dir.mkdir(parents=True, exist_ok=True, mode=0o700)
    path = run_dir / SECRET_FILE
    if not path.exists():
        descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(descriptor, "w") as handle:
            handle.write(random_secrets.token_hex(32) + "\n")
    _check_mode(path)
    return path


def _check_mode(path: Path) -> None:
    mode = stat.S_IMODE(path.stat().st_mode)
    if mode != 0o600:
        raise SecretError(f"{path} is mode {mode:04o}; the run secret must be 0600")


def read_run_secret(run_dir: Path) -> str:
    """The secret without its trailing newline; refuse a missing, empty or non-0600 file."""
    path = run_dir / SECRET_FILE
    if not path.exists():
        raise SecretError(f"{path} is missing; run ensure_run_secret first")
    _check_mode(path)
    value = path.read_text().removesuffix("\n")
    if value == "":
        raise SecretError(f"{path} is empty; an empty platform secret is refused")
    return value


def secret_environment(process: str, run_dir: Path) -> dict[str, str]:
    """Every variable `process` carries the one platform secret in, all with the same value."""
    if process not in PROCESS_SECRET_ENV:
        known = ", ".join(sorted(PROCESS_SECRET_ENV))
        raise SecretError(f"unknown process {process!r}; known: {known}")
    secret = read_run_secret(run_dir)
    return {name: secret for name in PROCESS_SECRET_ENV[process]}


def write_environment(path: Path, environment: dict[str, str]) -> Path:
    """Replace `path` with one `NAME=value` line per entry; the file is 0600 and a new
    parent directory is 0700."""
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(descriptor, "w") as handle:
        for name, value in environment.items():
            handle.write(f"{name}={value}\n")
    os.chmod(path, 0o600)
    return path
