#!/usr/bin/env python3
"""Split the per-feature clippy pass over several CI runners and join their results.

`plan` prints, for `$GITHUB_OUTPUT`, the packages that the change can affect and
one cargo-hack partition for each runner. With `--workspace` it plans every
package of the workspace and needs no base commit. An error prints nothing on
stdout and exits non-zero, so that it never looks like a plan with nothing to
check.

`report --runners <n> <directory>` reads `<directory>/<m>.log`, the whole output
of `make clippy-features` on runner `m`, and prints one Markdown list of the
failed commands of all runners. A runner without a complete result is reported,
never skipped. The exit status is 0 only when every runner finished without a
failure.
"""
import argparse
import json
import math
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
MAX_RUNNERS = 8
MIN_COMMANDS_PER_RUNNER = 4
FINISHED = "clippy: per-feature pass finished"  # printed by `make clippy-features`
ANSI_RE = re.compile(r"\x1b\[[0-9;]*m")
# cargo-hack's list of the commands that failed under `--keep-going`.
FAILED_RE = re.compile(r"error: failed to run (\d+) commands?")
PACKAGE_RE = re.compile(r"    (\S+):")
COMMAND_RE = re.compile(r"        `[^`]*? clippy (.*) --manifest-path \S+(.*)`")


class PlanError(Exception):
    pass


def output(name, *command):
    """The stdout of a command that must succeed; its stderr reaches the terminal."""
    try:
        result = subprocess.run(command, cwd=ROOT, stdout=subprocess.PIPE)
    except OSError as error:
        raise PlanError(f"{name} did not start: {error}") from None
    if result.returncode != 0:
        raise PlanError(f"{name} failed with exit status {result.returncode}")
    return result.stdout.decode("utf-8", errors="replace")


def runner_count(commands):
    runners = min(MAX_RUNNERS, math.ceil(commands / MIN_COMMANDS_PER_RUNNER))
    # cargo-hack gives each runner a block of ceil(commands / partitions) commands.
    # With fewer partitions of the same block size no runner stays idle.
    return math.ceil(commands / math.ceil(commands / runners))


def plan(workspace):
    """The packages as cargo-hack options, and the partitions."""
    if workspace:
        packages = "--workspace"
    else:
        packages = output("clippy_feature_crates.py --affected",
                          sys.executable, str(ROOT / "tools/scripts/clippy_feature_crates.py"), "--affected").strip()
    if not packages:
        return "", []
    listing = output("make clippy-features",
                     "make", "--no-print-directory", "clippy-features", "CLIPPY_HACK_SELECT=",
                     f"CLIPPY_HACK_CRATES={packages}", "CLIPPY_HACK_ARGS=--print-command-list")
    commands = sum(line.startswith("cargo clippy ") for line in listing.splitlines())
    if not commands:
        raise PlanError(f"make clippy-features listed no command for {packages}")
    runners = runner_count(commands)
    return packages, [f"{runner}/{runners}" for runner in range(1, runners + 1)]


def failed_commands(lines, count):
    """The (package, command) pairs of the list that follows its first line, or None if it cannot be read."""
    if lines[:2] != ["", "failed commands:"]:
        return None
    failures = []
    package = None
    for line in lines[2:]:
        if not line:
            return failures if len(failures) == count else None
        name = PACKAGE_RE.fullmatch(line)
        command = COMMAND_RE.fullmatch(line)
        if name:
            package = name[1]
        elif command and package:
            failures.append((package, f"cargo clippy -p {package} {command[1]}{command[2]}"))
        else:
            return None
    return None


def runner_failures(log):
    """The failures of one runner's log, or None without a complete result."""
    try:
        text = log.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return None
    lines = ANSI_RE.sub("", text).splitlines()
    # The list goes first: code under check can print the closing line itself.
    for number, line in enumerate(lines):
        failed = FAILED_RE.fullmatch(line)
        if failed:
            return failed_commands(lines[number + 1:], int(failed[1]))
    return [] if FINISHED in lines else None


def features(command):
    words = command.partition(" -- ")[0].split()
    if "--features" in words[:-1]:
        return f"`{words[words.index('--features') + 1]}`"
    if "--all-features" in words:
        return "all"
    return "none" if "--no-default-features" in words else "default"


def report(runners, directory):
    """The Markdown list and whether every runner finished without a failure."""
    failures = []
    missing = []
    for runner in range(1, runners + 1):
        found = runner_failures(directory / f"{runner}.log")
        if found is None:
            missing.append(runner)
        else:
            failures += found
    if failures:
        title = f"{len(failures)} failure{'' if len(failures) == 1 else 's'}"
    else:
        title = "incomplete" if missing else "no failures"
    sections = [f"### Per-feature Clippy: {title}"]
    if failures:
        rows = [f"| `{package}` | {features(command)} | `{command}` |" for package, command in sorted(failures)]
        sections.append("\n".join(["| Crate | Features | Command |", "|---|---|---|", *rows]))
        sections.append("Cargo stops at the first broken target of a command, so a fixed command can show another error.")
    sections += [f"**Runner {runner} of {runners} gave no complete result.** "
                 "Its crates are not in this list; see its log." for runner in missing]
    return "\n\n".join(sections), not failures and not missing


def positive(text):
    number = int(text)
    if number < 1:
        raise argparse.ArgumentTypeError("must be at least 1")
    return number


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0], allow_abbrev=False)
    commands = parser.add_subparsers(dest="command", required=True)
    split = commands.add_parser("plan", help="print the packages and partitions for $GITHUB_OUTPUT",
                                allow_abbrev=False)
    split.add_argument("--workspace", action="store_true", help="plan every package, not only the affected ones")
    join = commands.add_parser("report", help="print the failures of all runners", allow_abbrev=False)
    join.add_argument("--runners", type=positive, required=True, help="how many runners the plan asked for")
    join.add_argument("directory", type=Path, help="holds <m>.log of each runner")
    options = parser.parse_args()
    if options.command == "report":
        text, passed = report(options.runners, options.directory)
        print(text)
        return 0 if passed else 1
    try:
        packages, partitions = plan(options.workspace)
    except PlanError as error:
        print(f"clippy: {error}", file=sys.stderr)
        return 1
    print(f"packages={packages}")
    print(f"partitions={json.dumps(partitions)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
