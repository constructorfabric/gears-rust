"""Event broker performance suite runner."""

import argparse
import functools
import json
import os
import sys
import time
import uuid
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path

import yaml

from runner.build import BrokerBuild, check_build
from runner.env import StackEnv, real_env
from runner.phases import check_phases
from runner.preflight import AUTH_EVIDENCE, PreflightError, preflight, probe
from runner.profile import ProfileError, load_profile
from runner.render import (
    RenderError,
    RenderRequest,
    render,
    write_rendered,
    write_run_secret_envs,
)
from runner.report import render_summary, write_summary
from runner.run import RunEnv, build_loadgen_images, collect_inspect, run_phases
from runner.stack import (
    StackError,
    bring_up,
    build_images,
    check_images,
    image_tag,
    save_logs,
    tear_down,
)
from runner.validate import validate_profile
from runner.verify import VerifyError, verify_run, write_verdict

REPO_ROOT = Path(__file__).resolve().parents[3]
BUILD = BrokerBuild.SINGLE_PROCESS
CERTS_SCRIPT = Path(__file__).resolve().parent / "keycloak" / "certs.sh"
# `validate` renders in memory only, so this id names no run.
VALIDATE_RUN_ID = str(uuid.UUID(int=0))


def _run_id(value: str) -> str:
    try:
        return str(uuid.UUID(value))
    except ValueError as error:
        raise argparse.ArgumentTypeError(f"not a UUID: {value}") from error


def _checked_profile(path: Path) -> dict:
    profile = load_profile(path)
    validate_profile(profile)
    check_build(profile, BUILD)
    return profile


@dataclass(frozen=True)
class _Run:
    run_id: str
    out_dir: Path
    files: dict[str, str]


def _default_out(run_id: str) -> Path:
    return REPO_ROOT / "target" / "eb-perf" / run_id


def _rendered(args: argparse.Namespace, tag: str) -> _Run:
    """Checks the profile and renders the run its options name, in memory."""
    run_id = args.run_id or str(uuid.uuid4())
    out_dir = Path(os.path.abspath(args.out or _default_out(run_id)))
    return _render_run(args.profile, run_id, out_dir, tag)


def _render_run(profile: Path, run_id: str, out_dir: Path, tag: str) -> _Run:
    files = render(
        RenderRequest(
            profile=_checked_profile(profile),
            build=BUILD,
            run_id=run_id,
            image_tag=tag,
            out_dir=out_dir,
            repo_root=REPO_ROOT,
        )
    )
    return _Run(run_id=run_id, out_dir=out_dir, files=files)


def _validate(args: argparse.Namespace, env: StackEnv) -> int:
    run = _render_run(args.profile, VALIDATE_RUN_ID, _default_out(VALIDATE_RUN_ID), "validate")
    profile = yaml.safe_load(run.files["profile.resolved.yaml"])
    check_phases(profile, run.run_id)
    print(f"profile ok: {profile['name']}")
    return 0


def _write_run(run: _Run) -> None:
    """Write the run secret and its env files first, so `ensure_run_secret` creates the run
    dir 0700; then the rendered files, in that 0700 dir."""
    write_run_secret_envs(run.out_dir)
    write_rendered(run.files, run.out_dir)


def _remove_old_evidence(out_dir: Path) -> None:
    """Removes what an earlier run in `out_dir` left for `verify` and `report`: a preflight that
    fails would otherwise leave that run's evidence to be judged as this one's. Only these files,
    by name and never behind a symlinked directory, because `--out` may be any folder."""
    names = (AUTH_EVIDENCE, "policy.resolved.capacity", "verdict.json", "summary.md")
    evidence = [out_dir / name for name in names]
    phases = out_dir / "phases"
    phase_dirs = [] if phases.is_symlink() else phases.glob("phase-*")
    for phase_dir in phase_dirs:
        if not phase_dir.is_symlink():
            evidence += [phase_dir / "loadgens.json", *phase_dir.glob("loadgen-*.report.json")]
    for path in evidence:
        if path.is_file():
            path.unlink()


def _render(args: argparse.Namespace, env: StackEnv) -> int:
    run = _rendered(args, args.image_tag)
    _write_run(run)
    print(run.out_dir)
    return 0


def _stack_tag(args: argparse.Namespace, env: StackEnv) -> str:
    return args.image_tag or image_tag(REPO_ROOT, env)


def _generate_certs(run_dir: Path, env: StackEnv) -> None:
    """Writes the run dir's Keycloak certs; the keycloak service mounts them at boot."""
    answer = env.commands.capture([str(CERTS_SCRIPT), str(run_dir / "keycloak" / "certs")])
    if answer.returncode != 0:
        raise StackError(
            f"keycloak/certs.sh failed with exit code {answer.returncode}: "
            f"{answer.stderr.strip()}"
        )


def _build(args: argparse.Namespace, env: StackEnv) -> int:
    tag = _stack_tag(args, env)
    run = _rendered(args, tag)
    _write_run(run)
    built = build_images(run.out_dir, env) + build_loadgen_images(run.out_dir, env)
    for image in built:
        print(f"image {image} built")
    if not built:
        print(f"images up to date: {tag}")
    return 0


def _up(args: argparse.Namespace, env: StackEnv) -> int:
    run = _rendered(args, _stack_tag(args, env))
    # A refused image leaves nothing on disk.
    check_images(yaml.safe_load(run.files["compose.yaml"]), env)
    _write_run(run)
    _generate_certs(run.out_dir, env)
    try:
        bring_up(run.out_dir, run.run_id, env)
    except StackError as failure:
        _clean_up_failed(args, run, env, str(failure))
        return 1
    except Exception as failure:
        _clean_up_failed(args, run, env, f"unexpected {type(failure).__name__}: {failure}")
        return 1
    except KeyboardInterrupt:
        _clean_up_failed(args, run, env, "interrupted")
        return 130
    print(run.out_dir)
    return 0


def _preflight(args: argparse.Namespace, env: StackEnv) -> int:
    run = _rendered(args, _stack_tag(args, env))
    _write_run(run)
    _remove_old_evidence(run.out_dir)
    _generate_certs(run.out_dir, env)
    try:
        preflight(run.out_dir, run.run_id, env, teardown=False)
    finally:
        _save_logs_reported(run.out_dir, env)
        tear_down(run.out_dir, env)
    print(run.out_dir)
    return 0


def _run(args: argparse.Namespace, env: StackEnv, wall_ns: Callable[[], int]) -> int:
    run = _rendered(args, _stack_tag(args, env))
    profile = yaml.safe_load(run.files["profile.resolved.yaml"])
    # A refused phase or image leaves nothing on disk, and a refused phase runs no docker.
    check_phases(profile, run.run_id)
    check_images(yaml.safe_load(run.files["compose.yaml"]), env)
    check_images(_one_service_per_image(yaml.safe_load(run.files["loadgen.yaml"])), env)
    _write_run(run)
    _remove_old_evidence(run.out_dir)
    _generate_certs(run.out_dir, env)
    try:
        bring_up(run.out_dir, run.run_id, env)
        probe(run.out_dir, env)
        run_phases(run.out_dir, profile, run.run_id, RunEnv(stack=env, wall_ns=wall_ns))
        collect_inspect(run.out_dir, env)
    except StackError as failure:
        _clean_up_failed(args, run, env, str(failure))
        return 1
    except PreflightError as failure:
        _clean_up_failed(args, run, env, f"preflight failed: {failure}")
        return 1
    except Exception as failure:
        _clean_up_failed(args, run, env, f"unexpected {type(failure).__name__}: {failure}")
        return 1
    except KeyboardInterrupt:
        _clean_up_failed(args, run, env, "interrupted")
        return 130
    try:
        _save_logs_reported(run.out_dir, env)
    finally:
        if not args.keep:
            tear_down(run.out_dir, env)
    # A `VerifyError` reaches `main`, which reports it after the teardown above.
    verdict = verify_run(run.out_dir)
    write_verdict(verdict, run.out_dir)
    write_summary(render_summary(verdict), run.out_dir)
    print(f"verdict: {verdict['verdict']}")
    print(run.out_dir / "summary.md")
    return 0 if verdict["verdict"] == "pass" else 1


def _one_service_per_image(compose: dict) -> dict:
    """`compose` with only the first service of each image, so each image is checked once."""
    services: dict[str, tuple[str, dict]] = {}
    for name, service in compose["services"].items():
        services.setdefault(service["image"], (name, service))
    return {**compose, "services": dict(services.values())}


def _clean_up_failed(args: argparse.Namespace, run: _Run, env: StackEnv, reason: str) -> None:
    """Serves every `up` and `run` failure from the stack's start on: reports it, saves the
    logs, then removes the stack unless `--keep`, even when saving the logs fails or is
    interrupted."""
    print(f"stack failed: {reason}", file=sys.stderr)
    try:
        _save_logs_reported(run.out_dir, env)
    finally:
        if not args.keep:
            tear_down(run.out_dir, env)


def _save_logs_reported(run_dir: Path, env: StackEnv) -> bool:
    """Saves the logs; a failure is reported and returns `False`, so the teardown after it
    still runs."""
    try:
        save_logs(run_dir, env)
    except Exception as failure:
        print(
            f"stack failed: saving logs failed: {type(failure).__name__}: {failure}",
            file=sys.stderr,
        )
        return False
    return True


def _down(args: argparse.Namespace, env: StackEnv) -> int:
    run_dir = Path(os.path.abspath(args.run_dir))
    compose_file = run_dir / "compose.yaml"
    if not compose_file.exists():
        raise StackError(f"no compose.yaml in {run_dir}")
    try:
        ok = _save_logs_reported(run_dir, env)
    finally:
        tear_down(run_dir, env)
    print(f"down: {yaml.safe_load(compose_file.read_text())['name']}")
    return 0 if ok else 1


def _verify(args: argparse.Namespace, env: StackEnv) -> int:
    run_dir = Path(os.path.abspath(args.run_dir))
    verdict = verify_run(run_dir)
    write_verdict(verdict, run_dir)
    print(f"verdict: {verdict['verdict']}")
    return 0 if verdict["verdict"] == "pass" else 1


def _report(args: argparse.Namespace, env: StackEnv) -> int:
    run_dir = Path(os.path.abspath(args.run_dir))
    verdict_file = run_dir / "verdict.json"
    if not verdict_file.exists():
        print(f"report refused: no verdict.json in {run_dir}", file=sys.stderr)
        return 2
    write_summary(render_summary(json.loads(verdict_file.read_text())), run_dir)
    print(run_dir / "summary.md")
    return 0


def _add_run_options(command: argparse.ArgumentParser, image_tag_help: str) -> None:
    command.add_argument("profile", type=Path)
    command.add_argument("--run-id", type=_run_id, help="default: a fresh UUID")
    command.add_argument("--image-tag", help=image_tag_help)
    command.add_argument("--out", type=Path, help="default: <repo>/target/eb-perf/<run-id>")


def _parser(wall_ns: Callable[[], int]) -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="perf.py", description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)

    validate = commands.add_parser("validate", help="check a profile and exit")
    validate.add_argument("profile", type=Path)
    validate.set_defaults(handler=_validate)

    stack_tag_help = "default: the git HEAD sha, plus a hash of uncommitted changes"
    preflight_cmd = commands.add_parser(
        "preflight",
        help=(
            "boot the stack, prove the auth plane and remove it, "
            "leaving nothing behind"
        ),
    )
    _add_run_options(preflight_cmd, stack_tag_help)
    preflight_cmd.set_defaults(handler=_preflight)

    render_cmd = commands.add_parser("render", help="write a run's compose file and configs")
    _add_run_options(render_cmd, "default: local")
    render_cmd.set_defaults(handler=_render, image_tag="local")

    build = commands.add_parser("build", help="render a run and build its missing images")
    _add_run_options(build, stack_tag_help)
    build.set_defaults(handler=_build)

    up = commands.add_parser("up", help="render a run and start its stack until it is ready")
    _add_run_options(up, stack_tag_help)
    up.add_argument("--keep", action="store_true", help="leave a stack that failed running")
    up.set_defaults(handler=_up)

    run_cmd = commands.add_parser(
        "run", help="run a profile end to end: up, every phase, down, verify and report"
    )
    _add_run_options(run_cmd, stack_tag_help)
    run_cmd.add_argument("--keep", action="store_true", help="leave the stack running after")
    run_cmd.set_defaults(handler=functools.partial(_run, wall_ns=wall_ns))

    down = commands.add_parser("down", help="save a run's logs and remove its stack")
    down.add_argument("run_dir", type=Path)
    down.set_defaults(handler=_down)

    verify = commands.add_parser("verify", help="check a finished run and write verdict.json")
    verify.add_argument("run_dir", type=Path)
    verify.set_defaults(handler=_verify)

    report = commands.add_parser("report", help="write summary.md from a run's verdict.json")
    report.add_argument("run_dir", type=Path)
    report.set_defaults(handler=_report)
    return parser


def main(argv: list[str], env: StackEnv, wall_ns: Callable[[], int] = time.time_ns) -> int:
    args = _parser(wall_ns).parse_args(argv)
    try:
        return args.handler(args, env)
    except (ProfileError, RenderError) as refusal:
        print(f"profile refused: {refusal}", file=sys.stderr)
        return 1
    except StackError as failure:
        print(f"stack failed: {failure}", file=sys.stderr)
        return 1
    except PreflightError as refusal:
        print(f"preflight failed: {refusal}", file=sys.stderr)
        return 1
    except VerifyError as refusal:
        print(f"verify refused: {refusal}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:], real_env()))
