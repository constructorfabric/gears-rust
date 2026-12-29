#!/usr/bin/env python3
"""Run clippy_feature_crates.py on a temporary git repository with a stub cargo.

    python3 -m unittest discover -s tools/scripts/tests
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent.parent / "clippy_feature_crates.py"
PACKAGES = {
    "plain": "crates/plain",
    "two": "crates/two",
    "nested": "crates/two/nested",
    "three": "crates/three",
}
DEPENDENTS_LINE = ("clippy: CI also checks the crates that the change affects through a dependency, a root file or "
                   "a Clippy configuration; CLIPPY_AFFECTED=1 does it here\n")
# The dependency graph of the stub cargo. Keys are (name, version); no version: a workspace package.
EXTERNAL = [("ext-a", "1.0.0"), ("ext-b", "1.0.0"), ("other", "1.0.0"), ("other", "2.0.0")]
DEPENDENCIES = {
    ("plain", None): [(("other", "1.0.0"), None)],
    ("two", None): [(("plain", None), None)],
    ("three", None): [(("two", None), "dev")],
    ("nested", None): [(("ext-b", "1.0.0"), None), (("other", "2.0.0"), None)],
    ("ext-b", "1.0.0"): [(("ext-a", "1.0.0"), None)],
}
REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"
ALL_FIVE = "-p nested -p plain -p three -p tool -p two"
BOUND = 60  # seconds; a selection that does not end fails the test


def lock_entry(name, version, checksum=None, dependencies=()):
    lines = ["[[package]]", f'name = "{name}"', f'version = "{version}"']
    if checksum:
        lines += [f'source = "{REGISTRY}"', f'checksum = "{checksum}"']
    if dependencies:
        lines.append("dependencies = [" + ", ".join(f'"{d}"' for d in dependencies) + "]")
    return "\n".join(lines) + "\n"


PLAIN_LOCK = lock_entry("plain", "0.0.0", dependencies=["other"])
EXT_A_OLD = lock_entry("ext-a", "0.9.0", "a09")
EXT_A = lock_entry("ext-a", "1.0.0", "a10")
EXT_B = lock_entry("ext-b", "1.0.0", "b10", ["ext-a"])
OTHER_1 = lock_entry("other", "1.0.0", "o10")
OTHER_2 = lock_entry("other", "2.0.0", "o20")
UNUSED = lock_entry("unused", "1.0.0", "u10")


def lock(*entries):
    return "version = 4\n\n" + "\n".join(entries)


BASE_LOCK = lock(EXT_A_OLD, EXT_B, OTHER_1, PLAIN_LOCK, UNUSED)
BASE_MANIFEST = """\
[workspace]
members = ["crates/plain", "crates/two"]
exclude = ["target"]
default-members = ["crates/plain"]
resolver = "2"

[workspace.package]
edition = "2021"

[workspace.dependencies]
renamed = { package = "ext-a", version = "1" }
other = "1"
two = { path = "crates/two" }
unused = "1"

[workspace.lints.clippy]
all = "warn"

[workspace.metadata.x]
key = "one"

[profile.dev]
debug = 1

[patch.crates-io]
unused = { path = "vendor/unused" }
"""


def manifest(old, new):
    assert BASE_MANIFEST.count(old) == 1, old
    return BASE_MANIFEST.replace(old, new)


def summary(count, base="main"):
    return f"clippy: per-feature pass on {count} changed packages (base {base})\n" + DEPENDENTS_LINE


def affected_summary(count, changed, base="main"):
    return (f"clippy: per-feature pass on {count} packages: {changed} changed, "
            f"{count - changed} affected through a dependency, a root file or a Clippy configuration "
            f"(base {base})\n")


@unittest.skipIf(os.name == "nt", "uses POSIX tool stubs")
class ClippyFeatureCratesTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.temp = Path(temp.name).resolve()
        self.root = self.temp / "repo"
        self.bin = self.temp / "bin"
        self.root.mkdir()
        self.bin.mkdir()
        self.env = {name: value for name, value in os.environ.items()
                    if not name.startswith("GIT_") and name != "GEARS_HOOKS_BASE"}
        self.env.update(
            PATH=str(self.bin) + os.pathsep + self.env["PATH"],
            XDG_CONFIG_HOME=str(self.temp / "config"),
            GIT_CONFIG_GLOBAL=os.devnull,
            GIT_CONFIG_SYSTEM=os.devnull,
            GIT_AUTHOR_NAME="Test",
            GIT_AUTHOR_EMAIL="test@example.com",
            GIT_AUTHOR_DATE="2026-01-02T03:04:05+00:00",
            GIT_COMMITTER_NAME="Test",
            GIT_COMMITTER_EMAIL="test@example.com",
            GIT_COMMITTER_DATE="2026-01-02T03:04:05+00:00",
        )
        self.packages = dict(PACKAGES)
        self.dependencies = dict(DEPENDENCIES)

    def write(self, path, text="one\n"):
        target = self.root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text, encoding="utf-8")

    def git(self, *arguments):
        return subprocess.run(["git", *arguments], cwd=self.root, env=self.env, check=True,
                              capture_output=True, text=True).stdout.strip()

    def commit(self, message):
        self.git("add", "-A")
        self.git("commit", "-q", "-m", message)

    def start_branch(self, files=()):
        """Commit the base on `main`, then switch to the branch that holds the change."""
        self.git("init", "-q", "-b", "main")
        (self.root / "tools/scripts").mkdir(parents=True)
        shutil.copyfile(SCRIPT, self.root / "tools/scripts" / SCRIPT.name)
        self.write(".gitignore", "*.log\n")
        for directory in self.packages.values():
            self.write(f"{directory}/src/lib.rs")
        for path in files:
            self.write(path)
        self.commit("base")
        self.git("checkout", "-q", "-b", "work")

    def stub_cargo(self, status=0):
        workspace = [(name, None) for name in self.packages]

        def package_id(key):
            name, version = key
            if version is None:
                return f"path+file://{self.root / self.packages[name]}#{name}@0.0.0"
            return f"{REGISTRY}#{name}@{version}"

        def package(key):
            name, version = key
            directory = (self.root / self.packages[name] if version is None
                         else self.temp / "registry" / f"{name}-{version}")
            return {"name": name, "version": version or "0.0.0", "id": package_id(key),
                    "manifest_path": str(directory / "Cargo.toml")}

        def node(key):
            return {"id": package_id(key), "deps": [
                {"name": dep[0].replace("-", "_"), "pkg": package_id(dep),
                 "dep_kinds": [{"kind": kind, "target": None}]}
                for dep, kind in self.dependencies.get(key, [])
                if dep[1] is not None or dep[0] in self.packages]}

        common = {"workspace_root": str(self.root), "workspace_members": [package_id(key) for key in workspace]}
        no_deps = {**common, "packages": [package(key) for key in workspace], "resolve": None}
        full = {**common, "packages": [package(key) for key in workspace + EXTERNAL],
                "resolve": {"nodes": [node(key) for key in workspace + EXTERNAL]}}
        (self.bin / "no-deps.json").write_text(json.dumps(no_deps), encoding="utf-8")
        (self.bin / "full.json").write_text(json.dumps(full), encoding="utf-8")
        cargo = self.bin / "cargo"
        cargo.write_text(
            "#!/bin/sh\n"
            'case "$*" in\n'
            f"  'metadata --no-deps --format-version 1') cat '{self.bin / 'no-deps.json'}' ;;\n"
            f"  'metadata --all-features --locked --format-version 1') cat '{self.bin / 'full.json'}' ;;\n"
            "  *) exit 64 ;;\n"
            "esac\n"
            f"exit {status}\n",
            encoding="utf-8",
        )
        cargo.chmod(0o755)

    def select(self, *options, status=0, **env):
        """Run the copied script from outside the repository."""
        self.stub_cargo(status)
        return subprocess.run([sys.executable, str(self.root / "tools/scripts" / SCRIPT.name), *options],
                              cwd=self.temp, env={**self.env, **env}, capture_output=True,
                              text=True, encoding="utf-8", timeout=BOUND)

    def start_affected(self, base_lock=BASE_LOCK):
        """A branch whose base holds the five packages, a root manifest and a lock file."""
        self.packages["tool"] = "crates-extra/tool"
        self.start_branch()
        self.git("checkout", "-q", "main")
        self.write("Cargo.toml", BASE_MANIFEST)
        self.write("Cargo.lock", base_lock)
        self.commit("root files")
        self.git("checkout", "-q", "-B", "work")

    def check_affected(self, files, selected, changed=0, commit=True):
        """Apply `files` to the base, run `--affected`, go back to the base, then check the result."""
        base = self.git("rev-parse", "HEAD")
        for path, text in files.items():
            self.write(path, text)
        if commit:
            self.commit("change")

        result = self.select("--affected")
        self.git("reset", "-q", "--hard", base)
        self.git("clean", "-q", "-f", "-d")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, selected)
        self.assertEqual(result.stderr, affected_summary(len(selected.split()) // 2, changed))

    def test_committed_staged_unstaged_and_untracked_changes_all_count(self):
        self.start_branch()
        self.write("crates/three/src/é.rs")
        self.commit("committed")
        self.write("crates/two/src/lib.rs", "staged\n")
        self.git("add", "crates/two/src/lib.rs")
        self.write("crates/plain/src/lib.rs", "unstaged\n")
        self.write("crates/two/nested/src/a b.rs")

        result = self.select()

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "-p nested -p plain -p three -p two")
        self.assertEqual(result.stderr, summary(4))

    def test_a_changed_file_belongs_to_the_nearest_package_only(self):
        self.start_branch()
        self.write("crates/two/nested/src/lib.rs", "changed\n")

        result = self.select()

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "-p nested")

    def test_a_file_moved_between_packages_selects_both(self):
        self.start_branch()
        self.git("checkout", "-q", "main")
        self.write("crates/two/src/moved.rs", "".join(f"line {n}\n" for n in range(20)))
        self.commit("file to move")
        self.git("checkout", "-q", "-B", "work")
        self.git("mv", "crates/two/src/moved.rs", "crates/three/src/moved.rs")
        self.commit("move")

        result = self.select()

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "-p three -p two")

    def test_changes_outside_every_package_select_nothing(self):
        self.start_branch(files=["crates/gone/src/lib.rs"])
        self.write("docs/a.md")
        shutil.rmtree(self.root / "crates/gone")
        self.write("crates/plain/ignored.log")

        result = self.select()

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "")
        self.assertEqual(result.stderr, summary(0))

    def test_only_changes_since_the_merge_base_count(self):
        self.start_branch()
        self.write("crates/two/src/lib.rs", "branch\n")
        self.commit("branch")
        self.git("checkout", "-q", "main")
        self.write("crates/three/src/lib.rs", "main moved on\n")
        self.commit("main")
        self.git("checkout", "-q", "work")

        result = self.select()

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "-p two")

    def test_every_changed_package_is_selected_however_many_there_are(self):
        many = [f"p{n:02}" for n in range(60)]
        self.packages.update({name: f"crates/{name}" for name in many})
        self.start_branch()
        for name in many:
            self.write(f"crates/{name}/src/lib.rs", "changed\n")

        result = self.select()

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, " ".join(f"-p {name}" for name in many))
        self.assertEqual(result.stderr, summary(60))

    def test_the_base_ref_follows_the_order_of_the_pre_push_hook(self):
        self.packages["four"] = "crates/four"
        self.start_branch()
        commits = []
        for name in ("plain", "two", "three", "nested", "plain"):
            self.write(f"{self.packages[name]}/src/lib.rs", f"change {len(commits)}\n")
            self.commit(f"change {len(commits)}")
            commits.append(self.git("rev-parse", "HEAD"))
        # `main` is at the base; each stronger source sits one commit later.
        self.git("update-ref", "refs/remotes/origin/main", commits[0])
        self.git("update-ref", "refs/remotes/upstream/main", commits[1])
        self.git("branch", "from-config", commits[2])
        self.git("branch", "from-env", commits[3])
        self.git("config", "gears.hooksBase", "from-config")
        env = {"GEARS_HOOKS_BASE": "from-env"}
        # An empty variable or config value counts as unset.
        cases = [
            ("from-env", "-p plain", lambda: None),
            ("from-config", "-p nested -p plain", lambda: env.update(GEARS_HOOKS_BASE="")),
            ("upstream/main", "-p nested -p plain -p three",
             lambda: self.git("config", "gears.hooksBase", "")),
            ("origin/main", "-p nested -p plain -p three -p two",
             lambda: self.git("update-ref", "-d", "refs/remotes/upstream/main")),
            ("main", "-p nested -p plain -p three -p two",
             lambda: self.git("update-ref", "-d", "refs/remotes/origin/main")),
        ]
        for base, selected, remove_stronger in cases:
            remove_stronger()
            with self.subTest(base=base):
                result = self.select(**env)

                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout, selected)
                self.assertEqual(result.stderr, summary(len(selected.split()) // 2, base))

    def test_a_base_that_cannot_be_used_fails(self):
        self.start_branch()
        self.write("crates/two/src/lib.rs", "changed\n")
        unrelated = self.git("commit-tree", "-m", "unrelated", "HEAD^{tree}")
        self.git("branch", "unrelated", unrelated)

        def check(env, message):
            result = self.select(**env)

            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertEqual(result.stdout, "")
            self.assertEqual(result.stderr, message)

        with self.subTest("unknown GEARS_HOOKS_BASE"):
            check({"GEARS_HOOKS_BASE": "nope"}, "clippy: base ref nope from GEARS_HOOKS_BASE not found\n")
        with self.subTest("no common commit"):
            check({"GEARS_HOOKS_BASE": "unrelated"},
                  "clippy: git merge-base found no common commit of HEAD and unrelated "
                  "(unrelated history or shallow clone)\n")
        with self.subTest("no default ref"):
            self.git("branch", "-m", "main", "trunk")
            check({}, "clippy: no base ref: none of upstream/main, origin/main, main found\n")
        # Last, and in this order: the config value would change the result of "no default ref", and git commands
        # fail once the config file is broken.
        with self.subTest("unknown gears.hooksBase"):
            self.git("config", "gears.hooksBase", "nope")
            check({}, "clippy: base ref nope from git config gears.hooksBase not found\n")
        with self.subTest("unreadable git config"):
            with (self.root / ".git/config").open("a", encoding="utf-8") as config:
                config.write("[broken\n")
            result = self.select()

            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertEqual(result.stdout, "")
            # git reports the bad line itself first.
            self.assertEqual(result.stderr.splitlines()[-1], "clippy: git config failed with exit status 128")

    def test_a_failing_cargo_metadata_fails_the_selection(self):
        self.start_branch()
        self.write("crates/two/src/lib.rs", "changed\n")

        result = self.select(status=101)

        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(result.stdout, "")
        self.assertEqual(result.stderr, "clippy: cargo metadata failed with exit status 101\n")

    def test_affected_adds_every_crate_that_depends_on_a_changed_one(self):
        self.start_affected()
        cases = [
            ("plain", "-p plain -p three -p two"),
            ("two", "-p three -p two"),
            ("three", "-p three"),
        ]
        for name, selected in cases:
            with self.subTest(changed=name):
                self.check_affected({f"crates/{name}/src/lib.rs": "changed\n"}, selected, changed=1)

    def test_affected_follows_a_changed_lock_entry(self):
        self.start_affected()
        cases = [
            ("ext-a", lock(EXT_A, EXT_B, OTHER_1, PLAIN_LOCK, UNUSED), "-p nested", True),
            ("other 2.0.0", lock(EXT_A_OLD, EXT_B, OTHER_1, OTHER_2, PLAIN_LOCK, UNUSED), "-p nested", True),
            ("checksum", lock(EXT_A_OLD, EXT_B, lock_entry("other", "1.0.0", "o11"), PLAIN_LOCK, UNUSED),
             "-p plain -p three -p two", True),
            ("dependencies", lock(EXT_A_OLD, lock_entry("ext-b", "1.0.0", "b10", ["ext-a", "other"]), OTHER_1,
                                  PLAIN_LOCK, UNUSED), "-p nested", False),
            ("removed", lock(EXT_A_OLD, EXT_B, OTHER_1, PLAIN_LOCK), "", True),
            ("not in the graph", lock(EXT_A_OLD, EXT_B, OTHER_1, PLAIN_LOCK, UNUSED,
                                      lock_entry("stray", "1.0.0", "s10")), "", True),
        ]
        for case, text, selected, commit in cases:
            with self.subTest(case=case):
                self.check_affected({"Cargo.lock": text}, selected, commit=commit)

    def test_affected_compares_a_lock_entry_with_the_one_of_the_same_version_and_source(self):
        # Three entries named `other`: two versions, and two sources of one version.
        local = lock_entry("other", "1.0.0")
        self.start_affected(lock(EXT_B, OTHER_1, local, OTHER_2))

        self.check_affected({"Cargo.lock": lock(EXT_B, OTHER_1)}, "")

    def test_affected_ends_on_a_dependency_cycle(self):
        self.dependencies[("plain", None)] = [(("three", None), "dev")]
        self.start_affected()

        self.check_affected({"crates/three/src/lib.rs": "changed\n"}, "-p plain -p three -p two", changed=1)

    def test_affected_follows_a_changed_workspace_dependency(self):
        self.start_affected()
        cases = [
            ("renamed", manifest('version = "1" }', 'version = "1", features = ["x"] }'), "-p nested"),
            ("other", manifest('other = "1"', 'other = "2"'), "-p nested -p plain -p three -p two"),
            ("two", manifest('path = "crates/two" }', 'path = "crates/two", default-features = false }'),
             "-p three -p two"),
            ("removed", manifest('other = "1"\n', ""), ""),
        ]
        for case, text, selected in cases:
            with self.subTest(case=case):
                self.check_affected({"Cargo.toml": text}, selected)

    def test_affected_selects_every_crate_when_a_change_reaches_all_builds(self):
        self.start_affected()
        cases = [
            ("rust-toolchain.toml", "rust-toolchain.toml", '[toolchain]\nchannel = "1.90"\n'),
            (".cargo/config.toml", ".cargo/config.toml", "[build]\njobs = 1\n"),
            ("clippy.toml", "clippy.toml", "msrv = \"1.90\"\n"),
            ("profile", "Cargo.toml", manifest("debug = 1", "debug = 2")),
            ("patch", "Cargo.toml", manifest("vendor/unused", "vendor/other")),
            ("workspace.lints", "Cargo.toml", manifest('all = "warn"', 'all = "deny"')),
            ("workspace.package", "Cargo.toml", manifest('edition = "2021"', 'edition = "2024"')),
            ("workspace.resolver", "Cargo.toml", manifest('resolver = "2"', 'resolver = "3"')),
        ]
        for case, path, text in cases:
            with self.subTest(case=case):
                self.check_affected({path: text}, ALL_FIVE)

    def test_affected_ignores_root_manifest_changes_that_no_build_reads(self):
        self.start_affected()
        cases = [
            ("members", manifest('"crates/plain", "crates/two"]', '"crates/plain", "crates/two", "crates/x"]')),
            ("exclude", manifest('["target"]', '["target", "tmp"]')),
            ("default-members", manifest('default-members = ["crates/plain"]', 'default-members = ["crates/two"]')),
            ("metadata", manifest('key = "one"', 'key = "two"')),
            ("comment and order", manifest('other = "1"\ntwo = { path = "crates/two" }',
                                           '# A comment.\ntwo = { path = "crates/two" }\nother = "1"')),
        ]
        for case, text in cases:
            with self.subTest(case=case):
                self.check_affected({"Cargo.toml": text}, "")

    def test_affected_selects_the_crates_below_a_clippy_config(self):
        self.start_affected()
        below_crates = "-p nested -p plain -p three -p two"
        cases = [
            ("crates/.clippy.toml", below_crates, 0),
            ("crates/clippy.toml", below_crates, 0),
            ("crates-extra/clippy.toml", "-p tool", 0),
            ("crates/two/clippy.toml", "-p nested -p three -p two", 1),
        ]
        for path, selected, changed in cases:
            with self.subTest(path=path):
                self.check_affected({path: "msrv = \"1.90\"\n"}, selected, changed)

    def test_affected_ignores_other_files_outside_every_package(self):
        self.start_affected()
        cases = [
            ("README.md", "changed\n"),
            ("tools/fuzz/rust-toolchain.toml", '[toolchain]\nchannel = "1.90"\n'),
            ("tools/fuzz/.cargo/config.toml", "[build]\njobs = 1\n"),
            ("tools/fuzz/Cargo.lock", lock(EXT_A, EXT_B, OTHER_1, PLAIN_LOCK, UNUSED)),
            ("tools/fuzz/Cargo.toml", manifest("debug = 1", "debug = 2")),
        ]
        for path, text in cases:
            with self.subTest(path=path):
                self.check_affected({path: text}, "")

    def test_only_a_changed_root_file_needs_python_3_11(self):
        # Shadows the standard module, which Python below 3.11 does not have.
        old_python = self.temp / "old-python"
        old_python.mkdir()
        (old_python / "tomllib.py").write_text(
            "raise ModuleNotFoundError(\"No module named 'tomllib'\", name=\"tomllib\")\n", encoding="utf-8")
        self.start_affected()
        source = {"crates/plain/src/lib.rs": "changed\n"}
        new_lock = {"Cargo.lock": lock(EXT_A, EXT_B, OTHER_1, PLAIN_LOCK, UNUSED)}
        new_manifest = {"Cargo.toml": manifest("debug = 1", "debug = 2")}
        cases = [
            ("default", [], {**source, **new_lock}, 0, "-p plain", summary(1)),
            ("affected, no root file", ["--affected"], source, 0, "-p plain -p three -p two", affected_summary(3, 1)),
            ("affected, Cargo.lock", ["--affected"], new_lock, 1, "",
             "clippy: comparing Cargo.lock with the base needs Python 3.11 or newer\n"),
            ("affected, Cargo.toml", ["--affected"], new_manifest, 1, "",
             "clippy: comparing Cargo.toml with the base needs Python 3.11 or newer\n"),
        ]
        for case, options, files, status, selected, message in cases:
            with self.subTest(case=case):
                self.git("reset", "-q", "--hard")
                for path, text in files.items():
                    self.write(path, text)

                result = self.select(*options, PYTHONPATH=str(old_python))

                self.assertEqual(result.returncode, status, result.stderr)
                self.assertEqual(result.stdout, selected)
                self.assertEqual(result.stderr, message)

    def test_affected_compares_root_files_with_the_merge_base(self):
        self.start_affected()
        self.write("Cargo.lock", lock(EXT_A, EXT_B, OTHER_1, PLAIN_LOCK, UNUSED))
        self.commit("branch")
        self.git("checkout", "-q", "main")
        self.write("Cargo.lock", lock(EXT_A_OLD, EXT_B, lock_entry("other", "1.0.0", "o11"), PLAIN_LOCK, UNUSED))
        self.commit("main")
        self.git("checkout", "-q", "work")

        result = self.select("--affected")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "-p nested")
        self.assertEqual(result.stderr, affected_summary(1, 0))

    def test_affected_fails_when_an_input_cannot_be_read(self):
        self.start_branch()
        self.write("Cargo.lock", lock(EXT_A))

        with self.subTest("cargo metadata"):
            result = self.select("--affected", status=101)

            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertEqual(result.stdout, "")
            self.assertEqual(result.stderr, "clippy: cargo metadata failed with exit status 101\n")
        with self.subTest("git show"):
            result = self.select("--affected")

            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertEqual(result.stdout, "")
            # git reports the missing path itself first.
            self.assertEqual(result.stderr.splitlines()[-1], "clippy: git show failed with exit status 128")

    def test_the_default_selection_leaves_dependents_and_root_changes_out(self):
        self.start_affected()
        self.write("crates/plain/src/lib.rs", "changed\n")
        self.write("Cargo.lock", lock(EXT_A, EXT_B, OTHER_1, PLAIN_LOCK, UNUSED))
        self.write("rust-toolchain.toml")
        self.write("clippy.toml")

        result = self.select()

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "-p plain")

    def test_an_unknown_option_selects_nothing_and_fails(self):
        self.start_branch()
        self.write("crates/two/src/lib.rs", "changed\n")

        # `--affect` is a shortened `--affected`, which is as unknown as a typo.
        for option in ("--afected", "--affect"):
            with self.subTest(option=option):
                result = self.select(option)

                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertEqual(result.stdout, "")


if __name__ == "__main__":
    unittest.main()
