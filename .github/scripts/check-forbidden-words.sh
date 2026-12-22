#!/bin/sh
# Scans the lines added by a pull request for forbidden words/phrases (rules: .github/forbidden-words.json).
# Kept as the CI entry point; the check itself is check-forbidden-words.pl (plain perl, no jq / bash 4 / grep -P),
# which the git hooks call directly.
#
# Usage:
#   check-forbidden-words.sh <base_sha> <head_sha>
exec perl "$(dirname "$0")/check-forbidden-words.pl" "$@"
