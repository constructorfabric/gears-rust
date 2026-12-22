#!/bin/sh
# Symlinks .githooks/{pre-commit,pre-push} into the git hooks dir (honours core.hooksPath)
# and records the opt-in marker `gears.hooks=true` in this clone's local git config.
# --uninstall records the opt-out `gears.hooks=false`, which --quiet (the auto-install) respects;
# a plain install.sh sets the marker back to true.
# Usage: install.sh [--quiet | --uninstall]
# Installs missing links and refreshes stale copies of our own hooks; never overwrites a foreign
# file. No-op when GEARS_NO_HOOKS=1, in CI, or outside a git work tree. --quiet never fails (the gears-rust.mk auto-install runs it).
mode=${1:-}
case "$mode" in --quiet) quiet=1 ;; *) quiet= ;; esac
[ -z "${GEARS_NO_HOOKS:-}" ] && [ -z "${CI:-}" ] || [ "$mode" = "--uninstall" ] || exit 0
top=$(git rev-parse --show-toplevel 2>/dev/null) || exit 0
cd "$top" || exit 0
hooks=$(git rev-parse --git-path hooks 2>/dev/null) || exit 0
# --git-path is relative to the cwd (the top) unless absolute, incl. Windows drive paths
case "$hooks" in
    /* | [A-Za-z]:/* | [A-Za-z]:\\*) ;;
    *) hooks="$top/$hooks" ;;
esac
[ -f .githooks/lib.sh ] || exit 0
# Explicit opt-out (make uninstall-hooks): the auto-install must not undo it.
[ -z "$quiet" ] || [ "$(git config --local --bool --get gears.hooks 2>/dev/null)" != false ] || exit 0

fail=0
# failed <link>: report (unless --quiet) and remember the failure.
failed() {
    [ -n "$quiet" ] || echo "install.sh: failed to install $1" >&2
    fail=1
}

# is_ours <file>: a regular file carrying our hook markers, current or stale (Git Bash's ln -s copies).
is_ours() ( file=$1; [ -f "$file" ] && [ ! -L "$file" ] && grep -q GEARS_HOOK_SELF "$file" && grep -q '\.githooks/lib\.sh' "$file" )

if [ "$mode" = "--uninstall" ]; then
    git config --local gears.hooks false || failed "gears.hooks marker"
    # A copy serves every clone sharing the hooks dir (core.hooksPath): remove copies only from
    # this clone's own <git-common-dir>/hooks. The false marker already disables hooks here.
    common=$(git rev-parse --git-common-dir)
    case "$common" in
        /* | [A-Za-z]:/* | [A-Za-z]:\\*) ;;
        *) common="$top/$common" ;;
    esac
    own_hooks=$(cd "$common" && pwd -P)/hooks
    [ "$(cd "$hooks" 2>/dev/null && pwd -P)" = "$own_hooks" ] || shared=1
else
    git config --local gears.hooks true || failed "gears.hooks marker"
fi

for h in pre-commit pre-push; do
    link="$hooks/$h"
    if [ "$mode" = "--uninstall" ]; then
        if [ -L "$link" ]; then
            target=$(readlink "$link" 2>/dev/null) || continue
            case "$target" in
                "$top/.githooks/$h") ;;
                */.githooks/"$h") echo "kept $link -> $target (not this clone)"; continue ;;
                *) continue ;;
            esac
        elif ! is_ours "$link"; then
            continue
        elif [ -n "${shared:-}" ]; then
            echo "kept $link (copy in a shared hooks dir; hooks are disabled for this clone)"
            continue
        fi
        if rm "$link"; then echo "removed $link"; else failed "$link"; fi
        continue
    fi
    if [ -e "$link" ] && [ ! -L "$link" ]; then
        if ! is_ours "$link"; then
            [ -n "$quiet" ] || echo "SKIP: $link exists and is not a symlink; call $top/.githooks/$h from it manually"
            continue
        elif cmp -s "$link" "$top/.githooks/$h"; then
            [ -n "$quiet" ] || echo "ok: $link"
            continue
        fi
        # stale copy of an older hook: replace it
        if ln -sf "$top/.githooks/$h" "$link"; then
            [ -n "$quiet" ] || echo "updated $link"
        else
            failed "$link"
        fi
        continue
    fi
    # Present (live) link: leave it; dangling link (clone removed): replace.
    [ -e "$link" ] && { [ -n "$quiet" ] || echo "ok: $link"; continue; }
    if mkdir -p "$hooks" && ln -sf "$top/.githooks/$h" "$link"; then
        installed=1
        [ -n "$quiet" ] || echo "installed $link"
    else
        failed "$link"
    fi
done
if [ -n "$quiet" ] && [ -n "${installed:-}" ]; then
    echo "git hooks installed (.githooks); bypass with --no-verify, opt out with GEARS_NO_HOOKS=1"
    # first install: name missing prerequisites now rather than at the first failing commit
    [ ! -f .githooks/doctor.sh ] || sh .githooks/doctor.sh --brief 2>/dev/null
fi
[ -n "$quiet" ] && exit 0
exit "$fail"
