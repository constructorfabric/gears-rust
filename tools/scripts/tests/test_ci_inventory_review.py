#!/usr/bin/env python3
"""Unit tests for the `inventory-review` check in ci.py (see `cmd_inventory_review`).

    python3 -m unittest discover -s tools/scripts/tests -p 'test_ci_inventory_review.py'
"""

from __future__ import annotations

import argparse
import contextlib
import io
import json
import os
import posixpath
import re
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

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

    def test_blob_links_must_agree_in_this_repository(self):
        text = f"Status: {_commit_link(SHA)}\n"
        blob = f"[CI](https://github.com/constructorfabric/gears-rust/blob/{OTHER}/.github/workflows/ci.yml)"
        self.assertEqual(ci._doc_recorded_commit(text + blob.replace("gears-rust", "other")), SHA)
        with self.assertRaises(ValueError):
            ci._doc_recorded_commit(text + blob)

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

    def test_row_without_table(self):
        _, errors = ci._load_manifest(
            self._write(self._manifest(rows=[{"id": "r1", "globs": ["Cargo.toml"]}]))
        )
        self.assertTrue(any("r1" in e and "table" in e for e in errors))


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


class TestCommandOutput(unittest.TestCase):
    """Runs the command on a temporary register; git is faked."""

    def _run(self, register, commits=(), git_error=None, doc=None, as_json=True, strict=False):
        out, err, code = io.StringIO(), io.StringIO(), 0
        with tempfile.TemporaryDirectory() as root:
            for name, text in (
                (ci.INVENTORY_DOC, _commit_link(SHA) if doc is None else doc),
                (ci.INVENTORY_MANIFEST, json.dumps(register)),
            ):
                path = Path(root, name)
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(text, encoding="utf-8")
            with (
                mock.patch.object(ci, "PROJECT_ROOT", root),
                mock.patch.object(ci, "_tracked", lambda glob: glob != "gone"),
                mock.patch.object(ci, "_commits_since", lambda *_: (list(commits), git_error)),
                contextlib.redirect_stdout(out),
                contextlib.redirect_stderr(err),
            ):
                try:
                    ci.cmd_inventory_review(argparse.Namespace(json=as_json, strict=strict))
                except SystemExit as exc:
                    code = exc.code
        return code, out.getvalue(), err.getvalue()

    def _register(self, **row):
        return {"recorded_commit": SHA, "rows": [{"id": "r1", "table": "T", "globs": ["a"], **row}]}

    def test_json_stdout_is_one_object(self):
        for commits, strict, want in (((), False, 0), ((OTHER,), False, 0), ((OTHER,), True, 1)):
            with self.subTest(commits=commits, strict=strict):
                code, out, _ = self._run(self._register(), commits=commits, strict=strict)
                self.assertEqual(code, want)
                self.assertEqual(json.loads(out)["stale"], bool(commits))

    def test_json_failures_leave_stdout_empty(self):
        no_table = {"recorded_commit": SHA, "rows": [{"id": "r1", "globs": ["a"]}]}
        for name, kwargs in {
            "missing path": {"register": self._register(globs=["gone"])},
            "missing table": {"register": no_table},
            "not an object": {"register": []},
            "git failure": {"register": self._register(), "git_error": "fatal: x"},
            "no commit link": {"register": self._register(), "doc": "none"},
            "links disagree": {"register": self._register(), "doc": _commit_link(SHA) + _commit_link(OTHER)},
        }.items():
            with self.subTest(name):
                code, out, err = self._run(**kwargs)
                self.assertEqual((code, out), (1, ""))
                self.assertIn("ERROR", err)

    def test_text_report_goes_to_stdout(self):
        code, out, err = self._run(self._register(), as_json=False)
        self.assertEqual((code, err), (0, ""))
        self.assertIn("up to date: T (r1)", out)


class TestRegisterCoversTheDocument(unittest.TestCase):
    """Every repository file a section of the inventory links is a source of its row group."""

    def test_linked_files_are_in_the_paths(self):
        doc = Path(ci.PROJECT_ROOT, ci.INVENTORY_DOC).read_text(encoding="utf-8")
        rows = json.loads(Path(ci.PROJECT_ROOT, ci.INVENTORY_MANIFEST).read_text(encoding="utf-8"))["rows"]
        sections = dict(re.findall(r"^## (.+?)\n(.*?)(?=^## |\Z)", doc, re.S | re.M))
        base = posixpath.dirname(ci.INVENTORY_DOC)
        for row in rows:
            links = re.findall(r"\]\((\.[^)#]*)", sections[row["table"]])
            self.assertTrue(links, row["id"])
            for path in sorted({posixpath.normpath(posixpath.join(base, link)) for link in links}):
                with self.subTest(row=row["id"], path=path):
                    self.assertTrue(any(path == g or path.startswith(g + "/") for g in row["globs"]))


if __name__ == "__main__":
    unittest.main()
