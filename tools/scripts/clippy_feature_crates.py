#!/usr/bin/env python3
"""Print the workspace packages to lint as `-p` flags for the per-feature clippy pass.

A package has changed when a file in its directory changed since the merge-base
with the base ref: committed, staged, unstaged or untracked.

By default only the changed packages are selected. With `--affected`, the
selection holds the changed packages, those that a root file or a clippy
configuration reaches, and all that depend on any of these. A package that
reads any other file outside its directory, for example in its build script, is
selected for a change of that file only when it depends on the package that
holds it.

No output means that no package is selected, so a failure must never look like
it: it prints nothing on stdout, says what failed on stderr and exits non-zero.
"""
import argparse
import json
import os
from pathlib import Path, PurePosixPath
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
# The order of `.githooks/pre-push`: in a fork, `origin` is the fork itself.
DEFAULT_REFS = ("upstream/main", "origin/main", "main")


class SelectionError(Exception):
    pass


def run(*command):
    """Run a command; its stderr reaches the terminal."""
    return subprocess.run(command, cwd=ROOT, stdout=subprocess.PIPE)


def output(*command):
    result = run(*command)
    if result.returncode != 0:
        raise SelectionError(f"{command[0]} {command[1]} failed with exit status {result.returncode}")
    return result.stdout


def ref_exists(ref):
    return run("git", "rev-parse", "--verify", "-q", ref).returncode == 0


def configured_base():
    """The base ref the user set, with the name of the setting, or (None, None)."""
    ref = os.environ.get("GEARS_HOOKS_BASE")
    if ref:
        return ref, "GEARS_HOOKS_BASE"
    result = run("git", "config", "--get", "gears.hooksBase")
    if result.returncode not in (0, 1):  # 1: not set
        raise SelectionError(f"git config failed with exit status {result.returncode}")
    ref = os.fsdecode(result.stdout).strip()
    return (ref, "git config gears.hooksBase") if ref else (None, None)


def base_ref():
    ref, setting = configured_base()
    if ref:
        # A wrong setting must not fall through to another base.
        if not ref_exists(ref):
            raise SelectionError(f"base ref {ref} from {setting} not found")
        return ref
    for candidate in DEFAULT_REFS:
        if ref_exists(candidate):
            return candidate
    raise SelectionError(f"no base ref: none of {', '.join(DEFAULT_REFS)} found")


def merge_base(ref):
    result = run("git", "merge-base", "HEAD", ref)
    if result.returncode != 0:
        raise SelectionError(f"git merge-base found no common commit of HEAD and {ref} "
                             "(unrelated history or shallow clone)")
    return os.fsdecode(result.stdout).strip()


def changed_files(commit):
    # --no-renames: a moved file changes the package it left, too.
    names = (output("git", "diff", "--name-only", "--no-renames", "-z", commit)
             + output("git", "ls-files", "--others", "--exclude-standard", "-z"))
    return [os.fsdecode(name) for name in names.split(b"\0") if name]


def cargo_metadata(*options):
    return json.loads(output("cargo", "metadata", *options, "--format-version", "1"))


def package_directories(metadata, packages):
    """Map each package directory, relative to the workspace root, to its package."""
    root = Path(metadata["workspace_root"])
    return {PurePosixPath(Path(package["manifest_path"]).parent.relative_to(root).as_posix()): package
            for package in packages}


def owning_package(file, directories):
    # `parents` goes from the nearest directory outwards.
    for directory in PurePosixPath(file).parents:
        if directory in directories:
            return directories[directory]
    return None


def changed_packages(files, directories):
    owners = (owning_package(file, directories) for file in files)
    return sorted({owner["name"] for owner in owners if owner})


def old_and_new(commit, path):
    """A root TOML file at `commit` and in the working tree, both parsed."""
    # Imported here because the rest of the script also runs on Python 3.9, which has no `tomllib`.
    try:
        import tomllib
    except ModuleNotFoundError:
        raise SelectionError(f"comparing {path} with the base needs Python 3.11 or newer") from None
    old = output("git", "show", f"{commit}:{path}")
    return tomllib.loads(old.decode("utf-8")), tomllib.loads((ROOT / path).read_text(encoding="utf-8"))


def changed_lock_entries(old, new):
    """The (name, version) of each lock entry that is new or differs."""
    def entries(lock):
        return {(e["name"], e["version"], e.get("source")): e for e in lock.get("package", [])}

    before = entries(old)
    return {key[:2] for key, entry in entries(new).items() if before.get(key) != entry}


def changed_workspace_dependencies(old, new):
    """The package name of each `[workspace.dependencies]` entry that is new or differs."""
    before = old.get("workspace", {}).get("dependencies", {})
    return {value.get("package", key) if isinstance(value, dict) else key
            for key, value in new.get("workspace", {}).get("dependencies", {}).items()
            if before.get(key) != value}


def other_manifest_parts(manifest):
    """The root manifest without the parts that do not reach every build."""
    workspace = {key: value for key, value in manifest.get("workspace", {}).items()
                 if key not in ("dependencies", "members", "exclude", "default-members", "metadata")}
    return {**manifest, "workspace": workspace}


def start_packages(commit, files, packages, members):
    """The ids of the packages where the effect of the change starts.

    `packages` is every package of the graph, `members` maps the workspace
    package directories to their packages.
    """
    everything = {package["id"] for package in members.values()}
    start = set()
    for file in files:
        owner = owning_package(file, members)
        path = PurePosixPath(file)
        if path.name in ("clippy.toml", ".clippy.toml"):
            # Clippy walks up from the package directory, so a configuration
            # inside a package also applies to the packages nested below it.
            start.update(package["id"] for directory, package in members.items()
                         if path.parent in directory.parents)
        if owner:
            start.add(owner["id"])
        elif file in ("rust-toolchain.toml", ".cargo/config.toml"):
            start |= everything
        elif file == "Cargo.lock":
            changed = changed_lock_entries(*old_and_new(commit, file))
            start.update(p["id"] for p in packages if (p["name"], p["version"]) in changed)
        elif file == "Cargo.toml":
            old, new = old_and_new(commit, file)
            names = changed_workspace_dependencies(old, new)
            start.update(p["id"] for p in packages if p["name"] in names)
            if other_manifest_parts(old) != other_manifest_parts(new):
                start |= everything
    return start


def with_dependents(nodes, start):
    """`start` and every package of the resolved graph that reaches one of them."""
    dependents = {}
    for node in nodes:
        for dependency in node["deps"]:
            dependents.setdefault(dependency["pkg"], []).append(node["id"])
    reached = set(start)
    pending = list(start)
    while pending:
        for dependent in dependents.get(pending.pop(), ()):
            if dependent not in reached:
                reached.add(dependent)
                pending.append(dependent)
    return reached


def affected_packages(commit, files):
    """The names of the changed packages and of all packages that the change affects."""
    # --locked: a selection must not write Cargo.lock.
    metadata = cargo_metadata("--all-features", "--locked")
    ids = set(metadata["workspace_members"])
    members = package_directories(metadata, [p for p in metadata["packages"] if p["id"] in ids])
    start = start_packages(commit, files, metadata["packages"], members)
    reached = with_dependents(metadata["resolve"]["nodes"], start)
    selected = sorted(package["name"] for package in members.values() if package["id"] in reached)
    return changed_packages(files, members), selected


def main():
    parser = argparse.ArgumentParser(allow_abbrev=False)
    parser.add_argument("--affected", action="store_true",
                        help="select every package that the change can affect, not only the changed ones")
    options = parser.parse_args()
    try:
        ref = base_ref()
        commit = merge_base(ref)
        files = changed_files(commit)
        if options.affected:
            changed, selected = affected_packages(commit, files)
        else:
            metadata = cargo_metadata("--no-deps")
            selected = changed_packages(files, package_directories(metadata, metadata["packages"]))
    except SelectionError as error:
        print(f"clippy: {error}", file=sys.stderr)
        return 1
    if options.affected:
        print(f"clippy: per-feature pass on {len(selected)} packages: {len(changed)} changed, "
              f"{len(selected) - len(changed)} affected through a dependency, a root file or a Clippy configuration "
              f"(base {ref})",
              file=sys.stderr)
    else:
        print(f"clippy: per-feature pass on {len(selected)} changed packages (base {ref})", file=sys.stderr)
        print("clippy: CI also checks the crates that the change affects through a dependency, a root file or "
              "a Clippy configuration; CLIPPY_AFFECTED=1 does it here", file=sys.stderr)
    if selected:
        # No line end: the shell on Windows would keep its `\r` in the last name.
        sys.stdout.write(" ".join(f"-p {name}" for name in selected))
    return 0


if __name__ == "__main__":
    sys.exit(main())
