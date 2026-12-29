#!/usr/bin/env python3
"""Run clippy_feature_ci.py as a process: `plan` with stub tools, `report` on written logs.

    python3 -m unittest discover -s tools/scripts/tests
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent.parent / "clippy_feature_ci.py"
BOUND = 60  # seconds; a run that does not end fails the test

SELECTION_STUB = """\
import os
import sys

with open(os.environ["SELECTION_CWD"], "w", encoding="utf-8") as log:
    log.write(os.getcwd())
with open(os.environ["SELECTION_ARGS"], "a", encoding="utf-8") as log:
    log.write("".join(argument + "\\n" for argument in sys.argv[1:]))
sys.stdout.write(os.environ["SELECTION"])
status = int(os.environ["SELECTION_STATUS"])
if status:
    print("stub: selection failed", file=sys.stderr)
sys.exit(status)
"""
MAKE_STUB = """\
#!/bin/sh
pwd -P > "$MAKE_CWD"
printf '%s\\n' "$@" >> "$MAKE_ARGS"
echo 'make clippy-features'
echo 'cargo hack clippy x'
i=0
while [ "$i" -lt "$COMMANDS" ]; do
    echo "cargo clippy --all-targets --features f$i"
    i=$((i + 1))
done
echo 'clippy: per-feature pass finished'
exit "$MAKE_STATUS"
"""


@unittest.skipIf(os.name == "nt", "uses a POSIX make stub")
class PlanTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.temp = Path(temp.name).resolve()
        scripts = self.temp / "tools" / "scripts"
        bin_dir = self.temp / "bin"
        scripts.mkdir(parents=True)
        bin_dir.mkdir()
        self.script = scripts / SCRIPT.name
        shutil.copyfile(SCRIPT, self.script)
        (scripts / "clippy_feature_crates.py").write_text(SELECTION_STUB, encoding="utf-8")
        make = bin_dir / "make"
        make.write_text(MAKE_STUB, encoding="utf-8")
        make.chmod(0o755)
        self.path = str(bin_dir) + os.pathsep + os.environ["PATH"]

    def plan(self, selection="-p a -p b", commands=5, selection_status=0, make_status=0, path=None, options=()):
        """Run `plan`; return the result and the arguments of the selection and of `make`."""
        logs = [self.temp / "selection.args", self.temp / "make.args"]
        for log in logs:
            log.write_text("", encoding="utf-8")
        env = dict(os.environ, PATH=path or self.path, PYTHONDONTWRITEBYTECODE="1", SELECTION=selection,
                   SELECTION_STATUS=str(selection_status), COMMANDS=str(commands), MAKE_STATUS=str(make_status),
                   SELECTION_ARGS=str(logs[0]), MAKE_ARGS=str(logs[1]),
                   SELECTION_CWD=str(self.temp / "selection.cwd"), MAKE_CWD=str(self.temp / "make.cwd"))
        # Not the repository root: the script must start its tools there by itself.
        result = subprocess.run([sys.executable, str(self.script), "plan", *options], cwd=self.temp / "bin", env=env,
                                text=True, capture_output=True, timeout=BOUND)
        return result, *(log.read_text(encoding="utf-8").splitlines() for log in logs)

    def test_plan_prints_the_packages_and_the_partitions(self):
        result, selection_args, make_args = self.plan(selection="-p a -p b", commands=5)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, 'packages=-p a -p b\npartitions=["1/2", "2/2"]\n')
        self.assertEqual(selection_args, ["--affected"])
        self.assertEqual(make_args, ["--no-print-directory", "clippy-features", "CLIPPY_HACK_SELECT=",
                                     "CLIPPY_HACK_CRATES=-p a -p b", "CLIPPY_HACK_ARGS=--print-command-list"])
        self.assertEqual((self.temp / "selection.cwd").read_text(encoding="utf-8"), str(self.temp))
        self.assertEqual((self.temp / "make.cwd").read_text(encoding="utf-8"), f"{self.temp}\n")

    def test_plan_of_the_workspace_does_not_ask_for_a_selection(self):
        result, _, make_args = self.plan(selection_status=1, commands=474, options=["--workspace"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, 'packages=--workspace\n'
                                        'partitions=["1/8", "2/8", "3/8", "4/8", "5/8", "6/8", "7/8", "8/8"]\n')
        self.assertEqual(make_args, ["--no-print-directory", "clippy-features", "CLIPPY_HACK_SELECT=",
                                     "CLIPPY_HACK_CRATES=--workspace", "CLIPPY_HACK_ARGS=--print-command-list"])
        self.assertFalse((self.temp / "selection.cwd").exists(), "the selection script ran")

    def test_plan_gives_each_runner_at_least_four_commands_and_uses_at_most_eight_runners(self):
        for commands, runners in ((1, 1), (4, 1), (5, 2), (8, 2), (9, 3), (28, 7), (32, 8), (33, 7), (62, 8),
                                  (474, 8)):
            with self.subTest(commands=commands):
                result = self.plan(commands=commands)[0]
                self.assertEqual(result.returncode, 0, result.stderr)
                partitions = ", ".join(f'"{m}/{runners}"' for m in range(1, runners + 1))
                self.assertEqual(result.stdout, f"packages=-p a -p b\npartitions=[{partitions}]\n")

    def test_plan_is_empty_when_no_crate_is_affected(self):
        result, _, make_args = self.plan(selection="")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "packages=\npartitions=[]\n")
        self.assertEqual(make_args, [])

    def test_plan_fails_instead_of_printing_an_empty_plan(self):
        cases = {
            "selection fails": (dict(selection="-p a", selection_status=1),
                                "clippy: clippy_feature_crates.py --affected failed with exit status 1"),
            "make fails": (dict(selection="-p a", make_status=2),
                           "clippy: make clippy-features failed with exit status 2"),
            "no command": (dict(selection="-p a", commands=0),
                           "clippy: make clippy-features listed no command for -p a"),
        }
        for name, (arguments, cause) in cases.items():
            with self.subTest(case=name):
                result = self.plan(**arguments)[0]
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertEqual(result.stdout, "")
                self.assertEqual(result.stderr.splitlines()[-1], cause)
                if name == "selection fails":
                    self.assertEqual(result.stderr, f"stub: selection failed\n{cause}\n")
        with self.subTest(case="make does not start"):
            (self.temp / "bin" / "make").unlink()
            result = self.plan(selection="-p a", path=str(self.temp / "bin"))[0]
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertEqual(result.stdout, "")
            self.assertTrue(result.stderr.startswith("clippy: make clippy-features did not start: "), result.stderr)


CARGO = "/home/u/.rustup/toolchains/stable/bin/cargo"
LINTS = "-- -D warnings -D clippy::perf"
FINISHED = "clippy: per-feature pass finished\n"


def command(package, features):
    """One command as cargo-hack lists it; `features` is its feature option, with a leading space."""
    return f"`{CARGO} clippy --all-targets --manifest-path {package}/Cargo.toml{features} {LINTS}`"


def failure_log(commands, count=None):
    """The end of a failed run. `commands` is a list of (package, command)."""
    lines = ["    Checking probe v0.0.0", "error: could not compile `probe` (lib) due to 1 previous error", "",
             f"error: failed to run {len(commands) if count is None else count} commands", "", "failed commands:"]
    for package in dict.fromkeys(package for package, _ in commands):
        lines.append(f"    {package}:")
        lines += [f"        {line}" for owner, line in commands if owner == package]
    lines += ["", "make: *** [.gears-dna/gears.mk:705: clippy-features] Error 1"]
    return "".join(line + "\n" for line in lines)


ONE = [("probe-one", command("probe-one", " --no-default-features --features bad"))]
ONE_ROW = (f"| `probe-one` | `bad` | `cargo clippy -p probe-one --all-targets --no-default-features "
           f"--features bad {LINTS}` |\n")
TABLE = "| Crate | Features | Command |\n|---|---|---|\n"
NOTE = "\nCargo stops at the first broken target of a command, so a fixed command can show another error.\n"


def missing(runner, runners):
    return f"\n**Runner {runner} of {runners} gave no complete result.** Its crates are not in this list; see its log.\n"


class ReportTest(unittest.TestCase):
    def report(self, logs, runners=None):
        """Run `report` on a directory with `<m>.log` for each log that is not None."""
        with tempfile.TemporaryDirectory() as directory:
            for number, log in enumerate(logs, 1):
                if log is not None:
                    # A byte that is not UTF-8, as tool output can hold; first, so the end of the log stays as given.
                    (Path(directory) / f"{number}.log").write_bytes(b"\xff\n" * bool(log) + log.encode("utf-8"))
            runners = len(logs) if runners is None else runners
            return subprocess.run([sys.executable, str(SCRIPT), "report", "--runners", str(runners), directory],
                                  env=dict(os.environ, PYTHONDONTWRITEBYTECODE="1"), encoding="utf-8",
                                  capture_output=True, timeout=BOUND)

    def test_report_lists_every_failure_of_every_runner(self):
        first = failure_log([("probe-two", command("probe-two", " --no-default-features")),
                             ("probe-two", command("probe-two", " --all-features"))])
        # Code under check can print the closing line; the list still counts.
        third = FINISHED + failure_log(ONE + [("probe-three", command("probe-three", ""))])
        result = self.report([first, FINISHED, third])
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(result.stdout, (
            "### Per-feature Clippy: 4 failures\n\n" + TABLE + ONE_ROW
            + f"| `probe-three` | default | `cargo clippy -p probe-three --all-targets {LINTS}` |\n"
            + f"| `probe-two` | all | `cargo clippy -p probe-two --all-targets --all-features {LINTS}` |\n"
            + f"| `probe-two` | none | `cargo clippy -p probe-two --all-targets --no-default-features {LINTS}` |\n"
            + NOTE))

    def test_report_without_failures(self):
        result = self.report([FINISHED, "    Checking probe v0.0.0\n" + FINISHED])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "### Per-feature Clippy: no failures\n")

    def test_report_names_every_runner_without_a_complete_result(self):
        cases = {
            "no file": None,
            "empty file": "",
            "cut log": "    Checking probe v0.0.0\n",
            "traced closing line": "+ echo clippy: per-feature pass finished\n",
            "fewer commands than counted": failure_log(ONE, count=2),
            "list line in another form": failure_log([("probe-one", "cargo clippy")]),
            "list without its end": failure_log(ONE).partition("\n\nmake:")[0],
            "another text after the count": failure_log(ONE).replace("failed commands:", "failed:"),
            "command before its crate": failure_log(ONE).replace("    probe-one:\n", ""),
        }
        for name, log in cases.items():
            with self.subTest(case=name):
                result = self.report([FINISHED, log])
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertEqual(result.stdout, "### Per-feature Clippy: incomplete\n" + missing(2, 2))
        with self.subTest(case="no runner"):
            result = self.report([], runners=0)
            self.assertEqual(result.returncode, 2, result.stdout)
            self.assertEqual(result.stdout, "")

    def test_report_shows_failures_and_missing_runners_together(self):
        first = failure_log(ONE)
        second = failure_log([("probe-two", command("probe-two", " --no-default-features"))], count=1)
        result = self.report([first, second, None])
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(result.stdout, (
            "### Per-feature Clippy: 2 failures\n\n" + TABLE + ONE_ROW
            + f"| `probe-two` | none | `cargo clippy -p probe-two --all-targets --no-default-features {LINTS}` |\n"
            + NOTE + missing(3, 3)))

    def test_report_ignores_colour_codes_and_github_groups(self):
        log = failure_log(ONE).replace("error:", "\x1b[0m\x1b[1m\x1b[38;5;9merror\x1b[0m\x1b[1m:\x1b[0m")
        result = self.report(["::group::running cargo clippy\n::endgroup::\n" + log])
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(result.stdout, "### Per-feature Clippy: 1 failure\n\n" + TABLE + ONE_ROW + NOTE)


if __name__ == "__main__":
    unittest.main()
