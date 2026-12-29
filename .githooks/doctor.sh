#!/bin/sh
# `make doctor`: what the git hooks need on this machine, with install commands for this OS.
# Exits 1 if a required tool is missing or a submodule is not checked out.
# Usage: doctor.sh [--brief]   --brief: one line naming what is missing, nothing when all is well
#                              (printed by the hooks auto-install on its first run).
brief=""
[ "${1:-}" != "--brief" ] || brief=1
top=$(git rev-parse --show-toplevel 2>/dev/null) || { echo "doctor: not in a git work tree" >&2; exit 2; }
cd "$top" || exit 2
# shellcheck source=.githooks/lib.sh
. "$top/.githooks/lib.sh"

missing=""
# say <text>: print unless --brief.
say() { [ -n "$brief" ] || echo "$1"; }
# tool <tool> <checks> [optional]: report the tool; a missing required tool is added to $missing.
tool() {
    if have "$1"; then
        say "  ok       $1 ($2)"
    elif [ -n "${3:-}" ]; then
        say "  missing  $1 ($2; optional) -> $(install_hint "$1")"
    else
        say "  MISSING  $1 ($2) -> $(install_hint "$1")"
        missing="$missing${missing:+, }$1"
    fi
}

say "git hooks prerequisites ($(os_kind)):"
tool cargo "pre-push: clippy, dylint"
tool rustfmt "pre-commit: rustfmt"
tool clippy "pre-push: clippy"
tool cargo-gears "pre-push: dylint"
tool lychee "pre-commit: Markdown links"
tool cfs "pre-push: CFS artifacts"
tool "perl JSON::PP" "pre-commit, pre-push: forbidden words"
tool jq "pre-push: clippy only on changed packages; without it the whole workspace" optional

# cargo-gears is there but dylint would fail on its driver build (old version, rust-clippy URL rewrite)
if have cargo-gears && problem=$(gears_dylint_problem) && [ -n "$problem" ]; then
    [ -n "$brief" ] || printf '%s\n' "$problem" | sed 's/^/  PROBLEM  /'
    missing="$missing${missing:+, }cargo-gears setup"
fi
if [ -n "$path_added" ]; then
    say "  note     not on this shell's PATH, the hooks add: $path_added"
fi
if git submodule status --recursive 2>/dev/null | grep -q '^-'; then
    say "  MISSING  submodules (Markdown links into guidelines/DNA) -> git submodule update --init --recursive"
    missing="$missing${missing:+, }submodules"
fi

if [ -z "$brief" ]; then
    case $(git config --local --bool --get gears.hooks 2>/dev/null) in
        true) echo "hooks: enabled in this clone" ;;
        false) echo "hooks: disabled in this clone (make install-hooks turns them on)" ;;
        *) echo "hooks: not installed in this clone (make install-hooks)" ;;
    esac
    list=${GEARS_HOOKS_SKIP:-}
    [ -n "$list" ] || list=$(git config --get gears.hooksSkip 2>/dev/null) || list=""
    [ -z "$list" ] || echo "skipped checks (GEARS_HOOKS_SKIP / gears.hooksSkip): $list"
fi

[ -n "$missing" ] || { say "all set"; exit 0; }
if [ -n "$brief" ]; then
    echo "git hooks: missing $missing; the checks that need them fail until installed (details: make doctor)"
else
    echo "missing: $missing. Hooks fail the checks that need them; to skip a check: GEARS_HOOKS_SKIP=<check> or git config gears.hooksSkip <check>"
fi
exit 1
