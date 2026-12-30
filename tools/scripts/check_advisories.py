#!/usr/bin/env python3
"""Check RustSec advisories, optionally discounting the same crate versions on the base."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import tomllib


def package(node):
    crate = node["Krate"]
    name = f'{crate["name"]} {crate["version"]}'
    if not re.fullmatch(r"[\w.-]+ [\w.+-]+", name):
        raise ValueError("invalid crate in dependency path")
    return name


def dependency_path(node):
    path = [package(node)]
    while node.get("parents"):
        node = node["parents"][0]
        kind = node["Krate"].get("kind")
        path.append(package(node) + (f" ({kind})" if kind in ("dev", "build") else ""))
        # A crate's dependents do not inherit its dev-dependencies.
        if kind == "dev":
            break
    return " -> ".join(reversed(path))


def findings(report, status):
    """A scan must account for every error in exactly one summary."""
    records = [json.loads(line) for line in report.splitlines()]
    errors = [r["fields"] for r in records if r["type"] == "diagnostic" and r["fields"]["severity"] == "error"]
    totals = [r["fields"]["advisories"]["errors"] for r in records if r["type"] == "summary"]
    for record in records:
        fields = record["fields"]
        if record["type"] == "log" and fields["level"].upper() == "ERROR":
            raise ValueError(fields["message"])
        if record["type"] == "diagnostic" and fields["severity"] == "warning":
            print(fields["message"], file=sys.stderr)
    if totals != [len(errors)] or status != int(bool(errors)):
        raise ValueError(f"cargo-deny did not finish (exit status {status})")
    found = {}
    for error in errors:
        advisory = "yanked" if error["code"] == "yanked" else error["advisory"]["id"]
        if not re.fullmatch(r"RUSTSEC-\d{4}-\d+|yanked", advisory):
            raise ValueError("invalid advisory ID")
        [graph] = error["graphs"]
        found[f'{advisory} in `{package(graph)}`'] = dependency_path(graph)
    return found


def scan(root, scratch, *, reuse_db=False):
    for name in ("Cargo.toml", "Cargo.lock", "deny.toml"):
        path = root / name
        if path.is_symlink() or not path.is_file():
            raise ValueError(f"missing or indirect {path}")
    command = ["cargo-deny"]
    if reuse_db:
        # cargo-deny's --offline also disables crate downloads.
        subprocess.run([os.environ.get("CARGO", "cargo"), "fetch", "--locked", "--manifest-path",
                        str(root / "Cargo.toml")], cwd=scratch, check=True)
        command.append("--offline")
    command += ["--locked", "--format", "json", "--config", str(Path("deny.toml").resolve()),
               "--manifest-path", str(root / "Cargo.toml"), "check", "advisories"]
    result = subprocess.run(command, cwd=scratch, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    try:
        return findings(result.stdout, result.returncode)
    except (ValueError, TypeError, KeyError):
        print(result.stdout, file=sys.stderr)
        raise


def known(base, scratch):
    """A changed policy or an unreadable base grants no exceptions."""
    try:
        if (base / "deny.toml").read_bytes() != Path("deny.toml").read_bytes():
            print("deny.toml changed, so every advisory counts.", file=sys.stderr)
            return set()
        return set(scan(base, scratch, reuse_db=True))
    except (OSError, subprocess.CalledProcessError, ValueError, TypeError, KeyError) as error:
        print(f"Cannot scan the base, so every advisory counts: {error}", file=sys.stderr)
        return set()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", type=Path, help="checkout of the target branch")
    base = parser.parse_args().base
    # Keep the private database under the checkout so rustup sees rust-toolchain.toml.
    with tempfile.TemporaryDirectory(dir=Path.cwd()) as scratch:
        policy = tomllib.loads(Path("deny.toml").read_text(encoding="utf-8"))["advisories"]
        if (policy["db-path"] != ".cargo/advisory-db" or
                policy["db-urls"] != ["https://github.com/RustSec/advisory-db"]):
            raise ValueError("unexpected RustSec database configuration")
        found = scan(Path.cwd(), scratch)
        blocked = set(found)
        if base and blocked:
            blocked -= known(base.resolve(), scratch)
    if not blocked:
        print("No new blocking advisories." if base else "No blocking advisories.")
    for finding in sorted(blocked):
        print(f"- {finding} via `{found[finding]}`")
    return int(bool(blocked))


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, KeyError, TypeError) as error:
        print(error, file=sys.stderr)
        if "fetch advisory database" in str(error):
            print("RustSec database download failed. See the run log.")
        else:
            print("The advisory scan could not complete. See the run log.")
        sys.exit(2)
