"""Runs one of the example's programs to its end, apart from the shared stack."""

from __future__ import annotations

import os
import subprocess
from pathlib import Path

from .stack import SECRETS, START_BOUND_SECONDS


def run_to_end(
    program: Path, config: Path, *args: str, home: Path, env: dict[str, str]
) -> tuple[int, str]:
    """The exit status and the output; fails when the program does not end or prints a secret."""
    log = home / "output.log"
    with log.open("wb") as stream:
        try:
            status = subprocess.run(
                [program, "--config", config, *args],
                cwd=home,
                env={"PATH": os.environ["PATH"], "HOME": str(home), **env},
                stdout=stream,
                stderr=subprocess.STDOUT,
                timeout=START_BOUND_SECONDS,
            ).returncode
        except subprocess.TimeoutExpired:
            status = None
    output = log.read_text(encoding="utf-8", errors="replace")
    printed = [name for name, secret in SECRETS.items() if secret in output]
    assert printed == [], f"{program.name} printed a secret"
    assert status is not None, (
        f"{program.name} did not end within {START_BOUND_SECONDS} s; it printed:\n{output}"
    )
    return status, output
