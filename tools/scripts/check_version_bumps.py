#!/usr/bin/env python3
"""
Fail a PR that bumps a crate version by hand: only the release-plz PR may.

`release-plz release` publishes every manifest version that is missing on
crates.io. A feature PR that edits `[package].version` therefore makes the next
push to main try to publish that crate against crates.io dependencies that lack
the unreleased changes, and the "Publish crates" job goes red (#6802, #6838).

For every `Cargo.toml` changed between `--base` and `--head`:
  - `[package].version` changed on a crate release-plz manages (publishable, or
    `git_only = true` in release-plz.toml) -> violation. `version.workspace = true`
    is resolved against the root `[workspace.package]`. A new crate is allowed, and
    so is the first version of a crate that had none (cargo does not publish those).
  - root `Cargo.toml`: a `[workspace.dependencies]` entry of a workspace crate
    (it has a `path` on either side) present on both sides whose `version` changed -> violation.
    A new entry and registry dependencies (dependabot) are allowed.

Exempt: head ref starting with `release-plz-`, or the `release-plz` label. The
label is also the override for a deliberate hand-made bump that fixes a release
(#6128). The workflow does not rerun on `labeled`, so push again after adding it.

Exit codes:
  0 - No hand-made version bump (or exempt)
  1 - One or more violations
"""

import argparse
import subprocess
import sys
import tomllib
from pathlib import Path
from typing import List, Optional

sys.path.insert(0, str(Path(__file__).parent))

from check_packaging_metadata import is_publishable, parse_manifest

RELEASE_PR_PREFIX = "release-plz-"
RELEASE_LABEL = "release-plz"


def git(*args: str) -> str:
    return subprocess.run(
        ["git", *args], check=True, capture_output=True, text=True
    ).stdout


def show(rev: str, path: str) -> Optional[str]:
    """File content at `rev`, or None if the file does not exist there.

    Any other git failure raises: an unreadable manifest must not pass as a new crate.
    """
    if not git("ls-tree", "--name-only", "-z", rev, "--", path):
        return None
    return git("show", f"{rev}:{path}")


def git_only_packages(rev: str) -> set:
    text = show(rev, "release-plz.toml")
    if text is None:
        return set()
    entries = tomllib.loads(text).get("package", [])
    return {e.get("name") for e in entries if e.get("git_only") is True}


def find_violations(base: str, head: str) -> List[str]:
    git_only = git_only_packages(head)
    old_shared, new_shared = _workspace_version(base), _workspace_version(head)
    violations = []
    changed = git("diff", "--name-only", "-z", base, head, "--", "Cargo.toml", "**/Cargo.toml")
    paths = set(filter(None, changed.split("\0")))
    if old_shared != new_shared:
        # Crates that inherit the version change with it, their manifests do not.
        tracked = git("ls-tree", "-r", "--name-only", "-z", head).split("\0")
        paths.update(p for p in tracked if p == "Cargo.toml" or p.endswith("/Cargo.toml"))
    for path in sorted(paths):
        new_text = show(head, path)
        old_text = show(base, path)
        if new_text is None or old_text is None:
            continue  # deleted or new crate
        old, new = parse_manifest(old_text), parse_manifest(new_text)

        old_pkg, new_pkg = old.get("package", {}), new.get("package", {})
        old_ver, new_ver = _package_version(old_pkg, old_shared), _package_version(new_pkg, new_shared)
        if (
            old_ver is not None
            and new_ver is not None
            and old_ver != new_ver
            and (is_publishable(new_pkg) or new_pkg.get("name") in git_only)
        ):
            violations.append(_error(path, new_pkg.get("name", path), old_ver, new_ver))

        if path == "Cargo.toml":
            old_deps = old.get("workspace", {}).get("dependencies", {})
            new_deps = new.get("workspace", {}).get("dependencies", {})
            for name, new_spec in new_deps.items():
                # Only workspace crates (a `path`): registry deps are bumped by
                # dependabot and by people, not by release-plz.
                if name not in old_deps:
                    continue
                if not (_is_path_dep(old_deps[name]) or _is_path_dep(new_spec)):
                    continue
                o, n = _dep_version(old_deps[name]), _dep_version(new_spec)
                if o != n:
                    violations.append(_error(path, name, o, n))
    return violations


def _workspace_version(rev: str) -> Optional[str]:
    """`[workspace.package].version` of the root manifest at `rev`."""
    text = show(rev, "Cargo.toml")
    if text is None:
        return None
    return parse_manifest(text).get("workspace", {}).get("package", {}).get("version")


def _package_version(package: dict, shared: Optional[str]) -> Optional[str]:
    """The crate's version, with `version.workspace = true` resolved to `shared`."""
    version = package.get("version")
    if isinstance(version, dict):
        return shared if version.get("workspace") is True else None
    return version


def _is_path_dep(spec) -> bool:
    return isinstance(spec, dict) and "path" in spec


def _dep_version(spec) -> Optional[str]:
    return spec if isinstance(spec, str) else spec.get("version")


def _error(path: str, name: str, old, new) -> str:
    return (
        f"::error file={path}::{name} version {old} -> {new}: versions are "
        "bumped by the release PR (release-plz); revert this change. If the bump is "
        "a deliberate release fix (like #6128), add the `release-plz` label and push again"
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[1])
    parser.add_argument("--base", default="HEAD^1")
    parser.add_argument("--head", default="HEAD")
    parser.add_argument("--head-ref", default="")
    parser.add_argument("--labels", default="")
    args = parser.parse_args()

    labels = [label.strip() for label in args.labels.split(",") if label.strip()]
    if args.head_ref.startswith(RELEASE_PR_PREFIX) or RELEASE_LABEL in labels:
        print("release-plz PR: version bumps are expected, skipping")
        return 0

    violations = find_violations(args.base, args.head)
    for line in violations:
        print(line)
    if violations:
        return 1
    print(f"No hand-made version bumps between {args.base} and {args.head}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
