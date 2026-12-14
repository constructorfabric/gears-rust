#!/usr/bin/env python3
"""Stop `#[toolkit::gear(deps = [...])]` entries from growing (#6285).

`deps` is being replaced by `#[toolkit::consumes]` and `after = [...]`
(contract-binding ADR-0004, amendment of 2026-12-13). It raises no compiler
warning, because `-D warnings` would fail every gear not yet migrated, so this
ratchet counts the entries in gear code instead: one per gear named in a
`deps = [...]` list inside a `#[gear(...)]` / `#[toolkit::gear(...)]` attribute,
comments and string literals excluded. The count must equal BASELINE: a higher
count fails, and so does a lower one until BASELINE is lowered in the same
change, so freed headroom cannot be reused.

Run: python3 tools/scripts/check_deps_ratchet.py [--list]
"""
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[2]
# Gear code. `libs/` holds the macro, its docs and its own test gears.
SCOPES = ("apps", "examples", "gears", "testing")
BASELINE = 44

RUST_RAW_STRING = r'r(?P<hashes>#{0,255})".*?"(?P=hashes)'
RUST_STRING = r'"(?:\\.|[^"\\])*"'
RUST_CHAR = r"'(?:\\.|[^'\\])'"
RUST_COMMENT = r"//[^\n]*|/\*.*?\*/"
RUST_TOKENS = re.compile("|".join((RUST_RAW_STRING, RUST_STRING, RUST_CHAR, RUST_COMMENT)), re.S)
DEPS = re.compile(r"\bdeps\s*=\s*\[([^\]]*)\]")
# `#[gear(`, `#[toolkit::gear(`, `#[toolkit_macros::gear(`.
GEAR_ATTR = re.compile(r"#\s*\[\s*(?:\w+\s*::\s*)*gear\s*\(")


def strip(source):
    """Blank comments and string literals, keeping newlines for line numbers."""
    return RUST_TOKENS.sub(lambda m: re.sub(r"[^\n]", " ", m.group(0)), source)


def gear_attributes(code):
    """(start, end) of the argument list of every gear attribute in `code`."""
    spans = []
    for match in GEAR_ATTR.finditer(code):
        depth, i = 1, match.end()
        while i < len(code) and depth:
            depth += {"(": 1, ")": -1}.get(code[i], 0)
            i += 1
        spans.append((match.end(), i))
    return spans


def entries(source):
    """(line, entry) for every entry of every `deps = [...]` list of a gear
    attribute in `source`."""
    code = strip(source)
    found = []
    for start, end in gear_attributes(code):
        for match in DEPS.finditer(code, start, end):
            line = code.count("\n", 0, match.start()) + 1
            for item in match.group(1).split(","):
                if item.strip():
                    found.append((line, item.strip()))
    return found


def scan(root):
    found = []
    for scope in SCOPES:
        for path in sorted((root / scope).rglob("*.rs")):
            if "target" in path.relative_to(root).parts:
                continue
            text = path.read_text(encoding="utf-8", errors="replace")
            if "deps" not in text:
                continue
            for line, item in entries(text):
                found.append((str(path.relative_to(root)), line, item))
    return found


def main(argv):
    found = scan(ROOT)
    if "--list" in argv:
        for path, line, item in found:
            print(f"{path}:{line}: {item}")
    count = len(found)
    if count > BASELINE:
        print(
            f"error: {count} `deps = [...]` entries in gear code, baseline {BASELINE}. "
            "New code declares `#[toolkit::consumes]` for each contract it uses and "
            "`after = [\"gear-name\"]` for order without a contract (contract-binding ADR-0004, "
            "amendment of 2026-12-13). Run with --list to see every entry.",
            file=sys.stderr,
        )
        return 1
    if count < BASELINE:
        print(
            f"error: {count} `deps = [...]` entries in gear code, below the baseline {BASELINE}. "
            f"Lower BASELINE in tools/scripts/check_deps_ratchet.py to {count} in this change, "
            "so the freed entries cannot be reused.",
            file=sys.stderr,
        )
        return 1
    print(f"deps ratchet: {count} entries (baseline {BASELINE}).")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
