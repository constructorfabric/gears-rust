#!/usr/bin/env python3
"""Unit tests for the `inventory-review` check in ci.py (see `cmd_inventory_review`).

    python3 -m unittest discover -s tools/scripts/tests -p 'test_ci_inventory_review.py'
"""

from __future__ import annotations

import json
import os
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
SCRIPTS = HERE.parent
sys.path.insert(0, str(SCRIPTS))

import ci  # noqa: E402

SHA = "b" * 40
OTHER = "c" * 40


def _commit_link(sha):
    return f"[`{sha[:8]}`](https://github.com/constructorfabric/gears-rust/commit/{sha})"


class TestDocRecordedCommit(unittest.TestCase):
    """Exercises the pure parser directly - no filesystem, no git."""

    def test_takes_the_commit_link(self):
        text = f"Status: verified against commit {_commit_link(SHA)} (branch `main`).\n"
        self.assertEqual(ci._doc_recorded_commit(text), SHA)

    def test_no_link_is_none(self):
        self.assertIsNone(ci._doc_recorded_commit("no commit links here\n"))

    def test_disagreeing_links_raise(self):
        text = f"one {_commit_link(SHA)}\ntwo {_commit_link(OTHER)}\n"
        with self.assertRaises(ValueError):
            ci._doc_recorded_commit(text)

    def test_repeated_links_must_agree_and_are_fine(self):
        text = f"a {_commit_link(SHA)}\nb {_commit_link(SHA)}\n"
        self.assertEqual(ci._doc_recorded_commit(text), SHA)


class TestLoadManifest(unittest.TestCase):
    def _write(self, obj):
        fh = tempfile.NamedTemporaryFile("w", suffix=".json", delete=False)
        if isinstance(obj, str):
            fh.write(obj)
        else:
            json.dump(obj, fh)
        fh.close()
        self.addCleanup(os.unlink, fh.name)
        return fh.name

    def _manifest(self, **over):
        base = {
            "recorded_commit": SHA,
            "rows": [{"id": "r1", "table": "T", "globs": ["Cargo.toml"]}],
        }
        base.update(over)
        return base

    def test_ok(self):
        manifest, errors = ci._load_manifest(self._write(self._manifest()))
        self.assertEqual(errors, [])
        self.assertEqual(manifest["rows"][0]["globs"], ["Cargo.toml"])

    def test_missing_file(self):
        _, errors = ci._load_manifest("/nonexistent/register.json")
        self.assertEqual(len(errors), 1)
        self.assertIn("missing", errors[0])

    def test_invalid_json(self):
        _, errors = ci._load_manifest(self._write("{not json"))
        self.assertEqual(len(errors), 1)
        self.assertIn("not valid JSON", errors[0])

    def test_bad_recorded_commit(self):
        _, errors = ci._load_manifest(self._write(self._manifest(recorded_commit="nothex")))
        self.assertTrue(any("recorded_commit" in e for e in errors))

    def test_duplicate_row_ids(self):
        rows = [
            {"id": "r1", "table": "T", "globs": ["a"]},
            {"id": "r1", "table": "T", "globs": ["b"]},
        ]
        _, errors = ci._load_manifest(self._write(self._manifest(rows=rows)))
        self.assertTrue(any("duplicate row id" in e for e in errors))

    def test_row_with_empty_globs(self):
        _, errors = ci._load_manifest(
            self._write(self._manifest(rows=[{"id": "r1", "table": "T", "globs": []}]))
        )
        self.assertTrue(any("r1" in e and "globs" in e for e in errors))


class _FakeRun:
    def __init__(self, stdout="", stderr="", returncode=0):
        self.stdout, self.stderr, self.returncode = stdout, stderr, returncode

    def __call__(self, cmd, **_kw):
        return self


class TestCommitsSince(unittest.TestCase):
    """The git wrapper is faked; the error wording is what the CI job relies on."""

    def test_returns_commit_ids(self):
        commits, error = ci._commits_since(SHA, ["Cargo.toml"], run=_FakeRun(stdout=f"{OTHER}\n{SHA[:8]}\n"))
        self.assertIsNone(error)
        self.assertEqual(commits, [OTHER, SHA[:8]])

    def test_bad_revision_names_the_shallow_clone_fix(self):
        commits, error = ci._commits_since(
            SHA, ["Cargo.toml"], run=_FakeRun(returncode=128, stderr="fatal: bad revision 2a0f1c776...\n")
        )
        self.assertEqual(commits, [])
        self.assertIn("fetch-depth: 0", error)

    def test_other_git_failure_keeps_gits_line(self):
        commits, error = ci._commits_since(
            SHA, ["Cargo.toml"], run=_FakeRun(returncode=1, stderr="fatal: not a git repository\n")
        )
        self.assertEqual(commits, [])
        self.assertIn("not a git repository", error)
        self.assertNotIn("fetch-depth", error)


if __name__ == "__main__":
    unittest.main()
