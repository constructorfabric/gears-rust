#!/usr/bin/env bash
# Build tests/multi_process_test.rs with the resource-group gear of another
# revision, for `interoperates_with_another_release`.
#
# Usage: bash build_multi_process_peer.sh <revision> [<output>]
#   e.g. bash build_multi_process_peer.sh origin/main
#
# Without <output> the peer goes to <target>/tmp/rg-mp-peer, where the test
# looks for it. <target> is the target directory cargo reports, so
# CARGO_TARGET_DIR and `build.target-dir` count: run this script and the test
# from the same directory with the same settings. The old peer is deleted first,
# so after a failed build the test finds none instead of running an old one.
#
# An <output> of your own is never deleted or replaced: it must not exist yet.
#
# Run the script again after a change of multi_process_test.rs, which is part
# of the peer.
#
# The revision's sources are unpacked from `git archive` into
# <target>/rg-mp-peer/<commit>, so neither the index nor the working tree is
# touched. This checkout's version of the test goes on top, because both sides
# must send the same requests:
#   - tests/multi_process_test.rs;
#   - the [dev-dependencies] of the gear's Cargo.toml;
#   - `allow_all_authz` in tests/common/mod.rs, if the revision lacks it.
# The code of the gear and of its SDK and the rest of the manifests stay the
# revision's own. Two things can still differ from a release build of it: the
# dev-dependencies turn on features of shared crates (toolkit's `bootstrap`,
# for one), and cargo may add to the unpacked Cargo.lock. If the peer does not
# compile, the test uses something that revision does not have.
set -euo pipefail

[ $# -ge 1 ] && [ $# -le 2 ] || { echo "usage: $0 <revision> [<output>]" >&2; exit 2; }

gear="gears/system/resource-group/resource-group"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/../../../../.." && pwd)"
target="$(cargo metadata --no-deps --format-version 1 --manifest-path "$root/Cargo.toml" |
  sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')"
[ -n "$target" ] || { echo "cargo reported no target directory" >&2; exit 1; }

if [ $# -eq 2 ]; then
  output="$2"
  if [ -e "$output" ] || [ -L "$output" ]; then
    echo "$output exists; remove it or choose another path" >&2
    exit 2
  fi
else
  # Before anything that can fail for this revision.
  output="$target/tmp/rg-mp-peer"
  rm -f "$output"
fi

commit="$(git -C "$root" rev-parse --verify --end-of-options "$1^{commit}")"
work="$target/rg-mp-peer"
source="$work/$commit"

rm -rf "$source"
mkdir -p "$source" "$(dirname "$output")"
git -C "$root" archive "$commit" | tar -x -C "$source"

cp "$root/$gear/tests/multi_process_test.rs" "$source/$gear/tests/multi_process_test.rs"

# The revision's manifest without its [dev-dependencies], then this checkout's.
manifest="$work/$commit.toml"
awk '/^\[/ { dev = /^\[dev-dependencies[].]/ } !dev' "$source/$gear/Cargo.toml" >"$manifest"
awk '/^\[/ { dev = /^\[dev-dependencies[].]/ } dev' "$root/$gear/Cargo.toml" >>"$manifest"
mv "$manifest" "$source/$gear/Cargo.toml"

if ! grep -q "fn allow_all_authz" "$source/$gear/tests/common/mod.rs"; then
  cat >>"$source/$gear/tests/common/mod.rs" <<'RUST'

/// A PDP that always permits and scopes to the subject's tenant.
pub fn allow_all_authz() -> Arc<dyn AuthZResolverApi> {
    Arc::new(AllowAllAuthZ)
}
RUST
fi

messages="$work/$commit.json"
(
  cd "$source"
  CARGO_TARGET_DIR="$work/target" cargo test -p cf-gears-resource-group \
    --test multi_process_test --no-run --message-format=json-render-diagnostics
) >"$messages"
executable="$(sed -n 's/.*"executable":"\([^"]*multi_process_test-[^"]*\)".*/\1/p' "$messages" | tail -n 1)"
[ -n "$executable" ] || { echo "cargo reported no test executable" >&2; exit 1; }

# Copy inside the work directory, so that an interrupted copy is not a peer.
cp "$executable" "$work/peer"
mv "$work/peer" "$output"
echo "$output: multi_process_test with resource-group of $commit"
