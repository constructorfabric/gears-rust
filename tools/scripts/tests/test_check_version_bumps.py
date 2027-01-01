#!/usr/bin/env python3
"""Unit tests for check_version_bumps.py (only the release PR bumps versions).

    python3 -m unittest discover -s tools/scripts/tests -p test_check_version_bumps.py
"""

from __future__ import annotations

import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent.parent / "check_version_bumps.py"

ROOT = '[workspace]\nmembers = ["crates/*"]\n\n[workspace.dependencies]\nserde = {{ version = "{serde}" }}\nlib = {{ path = "crates/lib", version = "{lib}" }}\n{extra}'
CRATE = '[package]\nname = "{name}"\nversion = "{version}"\n{publish}\n[dependencies]\n{deps}\n'
RELEASE_PLZ = '[[package]]\nname = "app"\ngit_only = true\n'


class VersionBumpsTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.repo = Path(tmp.name)
        self.git("init", "-q")

    def git(self, *args):
        env = {
            **os.environ,
            "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@t",
            "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@t",
        }
        subprocess.run(["git", *args], cwd=self.repo, check=True, env=env, capture_output=True)

    def write(self, rel, text):
        path = self.repo / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def commit(self):
        self.git("add", "-A")
        self.git("-c", "commit.gpgsign=false", "commit", "-q", "--no-verify", "-m", "c")

    def crate(self, name, version, publish="", deps=""):
        self.write(f"crates/{name}/Cargo.toml", CRATE.format(name=name, version=version, publish=publish, deps=deps))

    def run_check(self, *extra):
        return subprocess.run(
            [sys.executable, str(SCRIPT), "--base", "HEAD^1", "--head", "HEAD", *extra],
            cwd=self.repo, capture_output=True, text=True,
        )

    def base(self):
        self.write("Cargo.toml", ROOT.format(serde="1.0", lib="0.4.9", extra=""))
        self.write("release-plz.toml", RELEASE_PLZ)
        self.crate("lib", "0.4.9")
        self.crate("priv", "0.1.0", publish="publish = false")
        self.crate("app", "0.1.0", publish="publish = false")
        self.commit()

    def test_bump_fails(self):
        self.base()
        self.crate("lib", "0.4.10")
        self.commit()
        res = self.run_check()
        self.assertEqual(res.returncode, 1)
        self.assertIn("::error file=crates/lib/Cargo.toml::lib version 0.4.9 -> 0.4.10", res.stdout)

    def test_settings_service_regression(self):
        self.base()
        self.crate("cf-gears-settings-service", "0.4.9")
        self.commit()
        self.crate("cf-gears-settings-service", "0.4.10")
        self.commit()
        res = self.run_check()
        self.assertEqual(res.returncode, 1)
        self.assertIn("cf-gears-settings-service version 0.4.9 -> 0.4.10", res.stdout)

    def test_release_label_passes(self):
        self.base()
        self.crate("lib", "0.4.10")
        self.commit()
        self.assertEqual(self.run_check("--labels", "bug,release-plz").returncode, 0)

    def test_release_head_ref_passes(self):
        self.base()
        self.crate("lib", "0.4.10")
        self.commit()
        self.assertEqual(self.run_check("--head-ref", "release-plz-2026-12-21").returncode, 0)

    def test_new_crate_passes(self):
        self.base()
        self.crate("fresh", "0.1.0")
        self.commit()
        self.assertEqual(self.run_check().returncode, 0)

    def test_unreadable_base_manifest_is_an_error(self):
        self.base()
        blob = subprocess.run(
            ["git", "rev-parse", "HEAD:crates/lib/Cargo.toml"],
            cwd=self.repo, check=True, capture_output=True, text=True,
        ).stdout.strip()
        self.crate("lib", "0.4.10")
        self.commit()
        obj = self.repo / ".git" / "objects" / blob[:2] / blob[2:]
        obj.chmod(0o644)  # git writes objects read-only; Windows refuses to delete those
        obj.unlink()
        res = self.run_check()
        self.assertNotEqual(res.returncode, 0)
        self.assertNotIn("No hand-made version bumps", res.stdout)

    def test_publish_false_bump_passes(self):
        self.base()
        self.crate("priv", "0.2.0", publish="publish = false")
        self.commit()
        self.assertEqual(self.run_check().returncode, 0)

    def test_git_only_bump_fails(self):
        self.base()
        self.crate("app", "0.2.0", publish="publish = false")
        self.commit()
        res = self.run_check()
        self.assertEqual(res.returncode, 1)
        self.assertIn("app version 0.1.0 -> 0.2.0", res.stdout)

    def test_workspace_dependency_bump_fails(self):
        self.base()
        self.write("Cargo.toml", ROOT.format(serde="1.0", lib="0.4.10", extra=""))
        self.commit()
        res = self.run_check()
        self.assertEqual(res.returncode, 1)
        self.assertIn("::error file=Cargo.toml::lib version 0.4.9 -> 0.4.10", res.stdout)

    def test_bump_in_path_with_space_fails(self):
        self.base()
        self.write("crates/my lib/Cargo.toml", CRATE.format(name="mylib", version="0.1.0", publish="", deps=""))
        self.commit()
        self.write("crates/my lib/Cargo.toml", CRATE.format(name="mylib", version="0.2.0", publish="", deps=""))
        self.commit()
        res = self.run_check()
        self.assertEqual(res.returncode, 1)
        self.assertIn("mylib version 0.1.0 -> 0.2.0", res.stdout)

    def test_external_dependency_bump_passes(self):
        # dependabot bumps registry deps in [workspace.dependencies]; only
        # entries with a `path` (workspace crates) are release-plz's to bump.
        self.base()
        self.write("Cargo.toml", ROOT.format(serde="1.1", lib="0.4.9", extra=""))
        self.commit()
        self.assertEqual(self.run_check().returncode, 0)

    def test_workspace_dependency_losing_its_path_with_a_bump_fails(self):
        self.base()
        root = ROOT.format(serde="1.0", lib="0.4.10", extra="")
        self.write("Cargo.toml", root.replace('path = "crates/lib", ', ""))
        self.commit()
        res = self.run_check()
        self.assertEqual(res.returncode, 1)
        self.assertIn("::error file=Cargo.toml::lib version 0.4.9 -> 0.4.10", res.stdout)

    def shared_version(self, version):
        extra = f'\n[workspace.package]\nversion = "{version}"\n'
        self.write("Cargo.toml", ROOT.format(serde="1.0", lib="0.4.9", extra=extra))

    def inherit(self, name, publish=""):
        text = CRATE.format(name=name, version="X", publish=publish, deps="")
        self.write(f"crates/{name}/Cargo.toml", text.replace('version = "X"', "version.workspace = true"))

    def test_bump_through_version_inheritance_fails(self):
        self.base()
        self.shared_version("0.4.10")
        self.inherit("lib")
        self.commit()
        res = self.run_check()
        self.assertEqual(res.returncode, 1)
        self.assertIn("::error file=crates/lib/Cargo.toml::lib version 0.4.9 -> 0.4.10", res.stdout)

    def test_inheriting_the_same_version_passes(self):
        self.base()
        self.shared_version("0.4.9")
        self.inherit("lib")
        self.commit()
        self.assertEqual(self.run_check().returncode, 0)

    def test_shared_version_bump_fails_for_publishable_crates_only(self):
        self.base()
        self.shared_version("0.4.9")
        self.inherit("lib")
        self.inherit("priv", publish="publish = false")
        self.commit()
        self.shared_version("0.4.10")
        self.commit()
        res = self.run_check()
        self.assertEqual(res.returncode, 1)
        self.assertIn("::error file=crates/lib/Cargo.toml::lib version 0.4.9 -> 0.4.10", res.stdout)
        self.assertNotIn("priv", res.stdout)

    def test_first_version_of_a_versionless_crate_passes(self):
        self.base()
        text = CRATE.format(name="sdk", version="X", publish="", deps="")
        self.write("crates/sdk/Cargo.toml", text.replace('version = "X"\n', ""))
        self.commit()
        self.crate("sdk", "0.1.0")
        self.commit()
        self.assertEqual(self.run_check().returncode, 0)

    def test_new_workspace_dependency_passes(self):
        self.base()
        extra = 'anyhow = "1"\nfresh = { path = "crates/fresh", version = "0.1.0" }\n'
        self.write("Cargo.toml", ROOT.format(serde="1.0", lib="0.4.9", extra=extra))
        self.commit()
        self.assertEqual(self.run_check().returncode, 0)

    def test_dependency_only_edit_passes(self):
        self.base()
        self.crate("lib", "0.4.9", deps='serde = { workspace = true }')
        self.commit()
        self.assertEqual(self.run_check().returncode, 0)


if __name__ == "__main__":
    unittest.main()
