#!/usr/bin/env python3
"""Unit tests for check_advisories.py (advisories that a pull request adds).

    python3 -m unittest discover -s tools/scripts/tests
"""
import contextlib
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import check_advisories  # noqa: E402


def diagnostic(version="0.2.3", severity="error", advisory="RUSTSEC-2026-0733"):
    fields = {"message": "test finding", "severity": severity, "code": "vulnerability" if advisory else "yanked",
              "graphs": [{"Krate": {"name": "eventsource-stream", "version": version}}]}
    if advisory:
        fields["advisory"] = {"id": advisory}
    return {"type": "diagnostic", "fields": fields}


def report(*records):
    errors = sum(record["fields"]["severity"] == "error" for record in records)
    summary = {"type": "summary", "fields": {"advisories": {"errors": errors}}}
    return "\n".join(json.dumps(record) for record in (*records, summary))


class ReportTests(unittest.TestCase):
    def test_only_errors_are_findings(self):
        text = report(diagnostic(), diagnostic("0.2.2", "warning"), diagnostic("0.2.4", advisory=None))
        self.assertEqual(set(check_advisories.findings(text, 1)),
                         {"RUSTSEC-2026-0733 in `eventsource-stream 0.2.3`", "yanked in `eventsource-stream 0.2.4`"})
        self.assertEqual(check_advisories.findings(report(), 0), {})

    def test_a_dev_dependency_stops_at_its_owner(self):
        item = diagnostic()
        owner = {"Krate": {"name": "sdk", "version": "1", "kind": "dev"},
                 "parents": [{"Krate": {"name": "app", "version": "1"}}]}
        item["fields"]["graphs"][0]["parents"] = [owner]
        paths = check_advisories.findings(report(item), 1)
        self.assertEqual(list(paths.values()), ["sdk 1 (dev) -> eventsource-stream 0.2.3"])

    def test_two_versions_and_unmaintained(self):
        item = diagnostic("0.2.2")
        item["fields"]["code"] = "unmaintained"
        self.assertEqual(len(check_advisories.findings(report(item, diagnostic()), 1)), 2)

    def test_database_error_even_with_a_summary(self):
        log = {"type": "log", "fields": {"level": "ERROR", "message": "failed to fetch advisory database"}}
        with self.assertRaisesRegex(ValueError, "failed to fetch"):
            check_advisories.findings(json.dumps(log) + "\n" + report(), 0)

    def test_an_incomplete_report_is_an_error(self):
        finding, summary = report(diagnostic()).splitlines()
        for text, status in [("", 0), ("", 1), ("not JSON", 1), (finding, 1), (summary, 1), (report(), 1),
                             (report(diagnostic()), 0), (report(diagnostic()), 2)]:
            with self.subTest(text=text, status=status), self.assertRaises(ValueError):
                check_advisories.findings(text, status)


class BaseTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.addCleanup(os.chdir, os.getcwd())
        os.chdir(directory.name)
        Path("base").mkdir()

        policy = '[advisories]\ndb-path=".cargo/advisory-db"\ndb-urls=["https://github.com/RustSec/advisory-db"]'
        for root in (Path.cwd(), Path("base")):
            (root / "deny.toml").write_text(policy, encoding="utf-8")
            (root / "Cargo.toml").touch()
            (root / "Cargo.lock").touch()

    def check(self, head, base, base_policy="same"):
        """Exit status for the findings of both checkouts. None: cargo-deny did not finish."""
        if base_policy == "same":
            base_policy = Path("deny.toml").read_text(encoding="utf-8")
        Path("base/deny.toml").write_text(base_policy, encoding="utf-8")
        results = [ValueError() if found is None else dict.fromkeys(found, "path") for found in (head, base)]
        with mock.patch.object(check_advisories, "scan", side_effect=results), \
                mock.patch.object(sys, "argv", ["check_advisories.py", "--base", "base"]), \
                contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            return check_advisories.main()

    def run_comparison(self, *, fail_fetch=False):
        def command(args, **kwargs):
            if args[1] == "fetch":
                if fail_fetch:
                    raise subprocess.CalledProcessError(1, args)
                return subprocess.CompletedProcess(args, 0)
            return subprocess.CompletedProcess(args, 1, stdout=report(diagnostic()))

        with mock.patch.object(subprocess, "run", side_effect=command) as run, \
                mock.patch.object(sys, "argv", ["check_advisories.py", "--base", "base"]), \
                contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            return check_advisories.main(), run.call_args_list

    def test_base_fetches_locked_crates_then_reuses_the_head_database(self):
        status, calls = self.run_comparison()
        self.assertEqual(status, 0)
        self.assertEqual(len(calls), 3)
        head, fetch, base = calls
        self.assertNotIn("--offline", head.args[0])
        manifest = str(Path("base/Cargo.toml").resolve())
        self.assertEqual(fetch.args[0][1:], ["fetch", "--locked", "--manifest-path", manifest])
        self.assertTrue(fetch.kwargs["check"])
        self.assertIn("--offline", base.args[0])
        self.assertEqual(head.kwargs["cwd"], base.kwargs["cwd"])

    def test_scratch_inherits_the_repository_toolchain(self):
        _, calls = self.run_comparison()
        for call in calls:
            self.assertEqual(Path(call.kwargs["cwd"]).parent, Path.cwd())

    def test_failed_base_fetch_grants_no_exceptions(self):
        status, calls = self.run_comparison(fail_fetch=True)
        self.assertEqual(status, 1)
        self.assertEqual(len(calls), 2)

    def test_only_a_new_advisory_or_version_fails(self):
        self.assertEqual(self.check({"A in `x 1`"}, {"A in `x 1`", "B in `y 1`"}), 0)
        for base in (set(), {"A in `x 0`"}, {"B in `x 1`"}):
            self.assertEqual(self.check({"A in `x 1`"}, base), 1)

    def test_everything_counts_after_a_policy_change_or_a_failed_base_scan(self):
        self.assertEqual(self.check({"A in `x 1`"}, {"A in `x 1`"}, base_policy="other"), 1)
        self.assertEqual(self.check({"A in `x 1`"}, None), 1)
        self.assertEqual(self.check(set(), None), 0)

    def test_a_failed_scan_of_the_pull_request_is_an_error(self):
        with self.assertRaises(ValueError):
            self.check(None, set())


if __name__ == "__main__":
    unittest.main()
