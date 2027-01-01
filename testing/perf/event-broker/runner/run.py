"""Runs a started stack's workload phases with the loadgen containers, and builds their image.

Every docker call goes through the `StackEnv` seam. The loadgen services live in
`loadgen.yaml`, so each loadgen command names both compose files.
"""

import json
import math
import os
import re
import sys
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path

import yaml

from keycloak.realm import user_logins, worker_logins
from runner.env import CommandResult, StackEnv
from runner.phases import PhaseTimes, phase_document, phase_times
from runner.stack import StackError, built_images

STOP_GRACE_SECONDS = 30
# Past the drain deadline, the time a loadgen has left to write its report and exit.
REPORT_GRACE_SECONDS = 60
# How long `timeout` waits after its TERM before it kills a `docker wait` that ignored it.
WAIT_KILL_AFTER_SECONDS = 5
# How long the wait after a stop may take: the stop's grace, plus time for docker to kill and
# reap the container.
POST_STOP_WAIT_SECONDS = STOP_GRACE_SECONDS + 10
# `timeout`'s exit codes when the command outlived its bound: 124 when its TERM ended the command,
# 137 (128 + SIGKILL) when `--kill-after` had to kill it.
_TIMED_OUT = (124, 137)


@dataclass(frozen=True)
class RunEnv:
    stack: StackEnv
    wall_ns: Callable[[], int]


@dataclass(frozen=True)
class _Started:
    replica: int
    container: str


def run_phases(run_dir: Path, profile: dict, run_id: str, env: RunEnv) -> None:
    """Runs every workload phase in order: writes its phase file, starts every loadgen
    replica, waits for each and collects its exit code and logs into `phases/phase-<i>/`.

    Any exception, a `KeyboardInterrupt` included, first stops every started loadgen not yet
    waited, with time to write its report, and saves its logs. It then force-removes every
    loadgen container the phase may have created and not yet removed, and propagates.
    """
    for index in range(len(profile["workload"])):
        _run_phase(run_dir, profile, run_id, index, env)


def collect_inspect(run_dir: Path, env: StackEnv) -> None:
    """Saves `docker inspect` of every project container to `inspect.json`; a failure is
    logged and saves `[]`."""
    ps = env.commands.capture(_compose_prefix(run_dir) + ["ps", "--all", "--quiet"])
    if ps.returncode != 0:
        _collect_failed(run_dir, "docker compose ps", ps)
        return
    containers = ps.stdout.split()
    if not containers:
        (run_dir / "inspect.json").write_text("[]\n")
        return
    inspected = env.commands.capture(["docker", "inspect", *containers])
    if inspected.returncode != 0:
        _collect_failed(run_dir, "docker inspect", inspected)
        return
    logins = _login_env_names(run_dir)
    (run_dir / "inspect.json").write_bytes(redacted_inspect(inspected.stdout, logins))


def build_loadgen_images(run_dir: Path, env: StackEnv) -> list[str]:
    """Builds the loadgen image when it is missing; returns the images it built."""
    loadgen = yaml.safe_load((run_dir / "loadgen.yaml").read_text())
    # Every replica's service names the same image.
    images = list(dict.fromkeys(built_images(loadgen)))
    missing = [image for image in images if not _image_exists(image, env)]
    if not missing:
        return []
    code = env.commands.stream(_loadgen_prefix(run_dir) + ["build", "loadgen-0"])
    if code != 0:
        raise StackError(f"docker compose build failed with exit code {code}")
    return missing


def _run_phase(run_dir: Path, profile: dict, run_id: str, index: int, env: RunEnv) -> None:
    phases = run_dir / "phases"
    phase_dir = phases / f"phase-{index}"
    # The loadgen reads its phase file and writes its report here as its own uid, whatever uid
    # runs the suite; each explicit chmod is needed because the umask applies on creation.
    for directory in (phases, phase_dir):
        directory.mkdir(parents=True, exist_ok=True)
        os.chmod(directory, 0o777)
    times = phase_times(env.wall_ns(), profile, index)
    phase_file = phases / f"phase-{index}.json"
    _write_json(phase_file, phase_document(profile, run_id, index, times))
    os.chmod(phase_file, 0o644)
    replicas = profile["topology"]["loadgen"]["replicas"]
    commands = env.stack.commands
    project = _project(run_dir)
    # Started and not yet waited: the handler stops these and saves their logs.
    pending: list[_Started] = []
    # May exist and not yet removed: the handler removes these.
    created: list[_Started] = []
    exits: list[dict] = []
    try:
        for replica in range(replicas):
            started = _Started(replica, f"{project}-loadgen-{replica}-phase-{index}")
            argv = _loadgen_prefix(run_dir) + [
                "run",
                "--detach",
                "--no-deps",
                "--name",
                started.container,
                f"loadgen-{replica}",
                "--phase",
                f"/phases/phase-{index}.json",
                "--replica",
                str(replica),
                "--replicas",
                str(replicas),
                "--report",
                f"/phases/phase-{index}/loadgen-{replica}.report.json",
            ]
            # Added before the start: compose can create the named container and still fail,
            # or be interrupted.
            created.append(started)
            result = commands.capture(argv)
            if result.returncode != 0:
                _log(index, f"loadgen-{replica} did not start: {result.stderr.strip()}")
                _remove(index, started, created, env.stack)
                continue
            pending.append(started)
        while pending:
            started = pending[0]
            exit_code = _wait(index, started, times, env)
            pending.pop(0)
            exits.append({"replica": started.replica, "exit_code": exit_code})
            _save_loadgen_logs(phase_dir, started, env.stack)
            _remove(index, started, created, env.stack)
    except BaseException:
        _clean_up_phase(index, phase_dir, pending, created, env.stack)
        raise
    finally:
        # Verify reads this file for every phase, so it is written whatever happened.
        _write_json(phase_dir / "loadgens.json", exits)


def _remove(index: int, started: _Started, created: list[_Started], env: StackEnv) -> None:
    """Force-removes a loadgen's container. A failure is logged and leaves it in `created`, so
    a later failure of the phase removes it again."""
    removed = env.commands.capture(["docker", "rm", "--force", started.container])
    if removed.returncode != 0:
        _log(index, _failed(f"docker rm for loadgen-{started.replica}", removed))
        return
    created.remove(started)


def _clean_up_phase(
    index: int, phase_dir: Path, pending: list[_Started], created: list[_Started], env: StackEnv
) -> None:
    """Stops and saves the logs of every loadgen not yet waited, then force-removes every
    container in `created`. Each step is best effort: its failure is logged and never replaces
    the exception being handled."""
    if pending:
        containers = [started.container for started in pending]
        names = _names(pending)
        stop = ["docker", "stop", "--time", str(STOP_GRACE_SECONDS), *containers]
        _best_effort(index, f"docker stop for {names}", lambda: env.commands.capture(stop))
        for started in pending:
            _best_effort(
                index,
                f"docker logs for loadgen-{started.replica}",
                lambda started=started: _save_loadgen_logs(phase_dir, started, env),
            )
    if created:
        rm = ["docker", "rm", "--force", *(started.container for started in created)]
        _best_effort(index, f"docker rm for {_names(created)}", lambda: env.commands.capture(rm))


def _names(loadgens: list[_Started]) -> str:
    return ", ".join(f"loadgen-{started.replica}" for started in loadgens)


def _best_effort(index: int, what: str, step: Callable[[], CommandResult]) -> None:
    try:
        result = step()
    except BaseException as failure:
        _log(index, f"{what} raised {type(failure).__name__}: {failure}")
        return
    if result.returncode != 0:
        _log(index, _failed(what, result))


def _save_loadgen_logs(phase_dir: Path, started: _Started, env: StackEnv) -> CommandResult:
    logs = env.commands.capture(["docker", "logs", started.container])
    name = f"loadgen-{started.replica}"
    (phase_dir / f"{name}.log").write_bytes(_raw(logs.stdout))
    (phase_dir / f"{name}.stderr.log").write_bytes(_raw(logs.stderr))
    return logs


def _wait(index: int, started: _Started, times: PhaseTimes, env: RunEnv) -> int:
    """The loadgen's exit code, or -1 when `docker wait` does not give one. A loadgen still
    running `REPORT_GRACE_SECONDS` past the drain deadline is stopped, then waited for at most
    `POST_STOP_WAIT_SECONDS`."""
    name = f"loadgen-{started.replica}"
    commands = env.stack.commands
    left_ns = times.drain_deadline_unix_ns - env.wall_ns()
    bound = max(1, math.ceil(left_ns / 10**9)) + REPORT_GRACE_SECONDS
    result = commands.capture(_bounded_wait(started, bound))
    if result.returncode in _TIMED_OUT:
        _log(
            index,
            f"{name} still running {REPORT_GRACE_SECONDS}s past the drain deadline; stopping it",
        )
        stop = ["docker", "stop", "--time", str(STOP_GRACE_SECONDS), started.container]
        stopped = commands.capture(stop)
        if stopped.returncode != 0:
            _log(index, _failed(f"docker stop for {name}", stopped))
        # Waited even after a failed stop, which may still have delivered its signal.
        result = commands.capture(_bounded_wait(started, POST_STOP_WAIT_SECONDS))
    if result.returncode != 0:
        _log(index, _failed(f"docker wait for {name}", result))
        return -1
    answer = result.stdout.strip()
    try:
        return int(answer)
    except ValueError:
        _log(index, f"docker wait for {name} answered '{answer}'")
        return -1


def _bounded_wait(started: _Started, seconds: int) -> list[str]:
    return [
        "timeout",
        f"--kill-after={WAIT_KILL_AFTER_SECONDS}",
        str(seconds),
        "docker",
        "wait",
        started.container,
    ]


def _image_exists(image: str, env: StackEnv) -> bool:
    argv = ["docker", "image", "inspect", "--format", "{{.Id}}", image]
    result = env.commands.capture(argv)
    if result.returncode == 0:
        return True
    if "No such image" in result.stderr:
        return False
    raise StackError(
        f"docker image inspect {image} failed with exit code {result.returncode}: "
        f"{result.stderr.strip()}"
    )


def _project(run_dir: Path) -> str:
    return yaml.safe_load((run_dir / "compose.yaml").read_text())["name"]


def _compose_prefix(run_dir: Path) -> list[str]:
    compose_file = os.path.abspath(run_dir / "compose.yaml")
    return ["docker", "compose", "--project-name", _project(run_dir), "--file", compose_file]


def _loadgen_prefix(run_dir: Path) -> list[str]:
    return _compose_prefix(run_dir) + ["--file", os.path.abspath(run_dir / "loadgen.yaml")]


def _failed(what: str, result: CommandResult) -> str:
    return f"{what} failed with exit code {result.returncode}: {result.stderr.strip()}"


def _log(index: int, message: str) -> None:
    print(f"phase {index}: {message}", file=sys.stderr)


def _collect_failed(run_dir: Path, what: str, result: CommandResult) -> None:
    print(f"inspect collect failed: {_failed(what, result)}", file=sys.stderr)
    (run_dir / "inspect.json").write_text("[]\n")


def _raw(text: str) -> bytes:
    """The bytes `text` was decoded from; `capture` keeps undecodable bytes as surrogates."""
    return text.encode("utf-8", "surrogateescape")


SENSITIVE_ENV = re.compile(r"SECRET|PASSWORD|TOKEN|KEY", re.IGNORECASE)
REDACTED = "<redacted>"


def _login_env_names(run_dir: Path) -> set[str]:
    """The variables that carry the run's client secrets and user passwords. The profile names
    them, so `SENSITIVE_ENV` need not match."""
    auth = yaml.safe_load((run_dir / "profile.resolved.yaml").read_text())["auth"]
    return {login["secret_env"] for login in worker_logins(auth)} | {
        login["password_env"] for login in user_logins(auth)
    }


def redacted_inspect(text: str, logins: set[str]) -> bytes:
    """The `docker inspect` JSON with every secret-bearing `Config.Env` value replaced: each
    variable of `logins`, and each whose name matches `SENSITIVE_ENV`.

    The compose services read the platform secret from an `env_file`, so `docker inspect`
    shows it under `Config.Env`, as it shows the logins of a loadgen container that could not
    be removed; `inspect.json` is a debugging artifact, so each variable name stays and its
    value becomes `<redacted>`, and every other field is kept.
    """
    documents = json.loads(text)
    if isinstance(documents, list):
        for document in documents:
            _redact_config_env(document, logins)
    return (json.dumps(documents, indent=2) + "\n").encode("utf-8", "surrogateescape")


def _redact_config_env(document: object, logins: set[str]) -> None:
    if not isinstance(document, dict):
        return
    config = document.get("Config")
    if not isinstance(config, dict):
        return
    entries = config.get("Env")
    if not isinstance(entries, list):
        return
    config["Env"] = [_redacted_env_entry(entry, logins) for entry in entries]


def _redacted_env_entry(entry: object, logins: set[str]) -> object:
    if not isinstance(entry, str):
        return entry
    name, separator, _value = entry.partition("=")
    if separator and (name in logins or SENSITIVE_ENV.search(name)):
        return f"{name}={REDACTED}"
    return entry


def _write_json(path: Path, document: object) -> None:
    path.write_text(json.dumps(document, indent=2) + "\n")
