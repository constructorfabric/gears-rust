#!/bin/sh
# Tests for .githooks (POSIX sh). Run from the repo root: sh .githooks/tests/run.sh
# Everything happens in a throwaway dir with its own global git config; the real hooks dir and
# this repo's .git are never touched. Tools are stubbed via PATH; rustfmt cases need the real one.
# Prints PASS|FAIL|SKIP per case and exits 1 if any case failed.
src=$(pwd)
[ -f "$src/.githooks/lib.sh" ] || { echo "run from the repo root: sh .githooks/tests/run.sh" >&2; exit 2; }
T=$(mktemp -d) || exit 2
trap 'chmod -R u+rwx "$T" 2>/dev/null; rm -rf "$T"' EXIT INT TERM
# lib.sh prepends $HOME/.local/bin (real cfs): use an empty HOME, keeping rustup's dirs
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
mkdir "$T/home"; HOME="$T/home"; export HOME
export GIT_CONFIG_GLOBAL="$T/gitconfig" GIT_CONFIG_NOSYSTEM=1 STUB_LOG="$T/stub.log"
unset CI GEARS_NO_HOOKS GEARS_HOOKS_SKIP STUB_GEARS_VERSION FAIL_LYCHEE STUB_LYCHEE_DUMP STUB_LYCHEE_DUMP_FAIL FAIL_CLIPPY STUB_METADATA_FAIL STUB_DRAIN GEARS_HOOKS_BASE STUB_REAL_CARGO
export STUB_METADATA="$T/metadata.json"
git config --global user.name hooktests
git config --global user.email hooktests@example.com
git config --global init.defaultBranch main
git config --global commit.gpgsign false

# Stub tools log their argv to $STUB_LOG.
mkdir "$T/stubs"
cat > "$T/stubs/cfs" <<'STUB'
#!/bin/sh
echo "cfs $*" >> "$STUB_LOG"
exit 0
STUB
cp "$T/stubs/cfs" "$T/stubs/cargo-gears"
cat > "$T/stubs/lychee" <<'STUB'
#!/bin/sh
# --dump prints $STUB_LYCHEE_DUMP (repo-relative paths, already percent-encoded) as the links found, like
# the real one, which also encodes the root; STUB_LYCHEE_DUMP_FAIL makes it fail
if [ "$1" = --dump ]; then
    if [ -n "${STUB_LYCHEE_DUMP_FAIL:-}" ]; then echo "[ERROR] stub dump failure" >&2; exit 3; fi
    # relative inputs resolve against the current directory (the hooks run it in a snapshot dir); on
    # Windows the real lychee prints a drive path (file:///C:/...), not Git Bash's /c/...
    top=$(pwd -P)
    ! command -v cygpath >/dev/null 2>&1 || top=$(cygpath -m "$top")
    top=$(printf '%s\n' "$top" | sed 's/ /%20/g')
    case $top in /*) pre="file://$top/" ;; *) pre="file:///$top/" ;; esac
    for l in ${STUB_LYCHEE_DUMP:-}; do echo "$pre$l"; done
    exit 0
fi
for a in "$@"; do echo "lychee-arg $a" >> "$STUB_LOG"; done
[ -z "${FAIL_LYCHEE:-}" ]
STUB
cat > "$T/stubs/cargo" <<'STUB'
#!/bin/sh
if [ "$1 $2" = "clippy --version" ]; then [ -z "${FAIL_CLIPPY:-}" ]; exit; fi
if [ "$1 $2" = "gears --version" ]; then echo "cargo-gears-gears ${STUB_GEARS_VERSION:-0.0.10}"; exit 0; fi
[ -z "${STUB_DRAIN:-}" ] || cat > /dev/null
if [ "$1" = metadata ]; then
    [ -z "${STUB_METADATA_FAIL:-}" ] || exit 101
    [ -z "${STUB_REAL_CARGO:-}" ] || exec "$STUB_REAL_CARGO" "$@"
    cat "$STUB_METADATA"; exit 0
fi
echo "cargo $*" >> "$STUB_LOG"
exit 0
STUB
chmod +x "$T/stubs/"*
# No jq stub: the pre-push package logic needs the real one (cases needing it skip when it is absent).
real_path=$PATH
PATH="$T/stubs:$PATH"

nfail=0
# pass <case>: print a PASS line for the case.
pass() { echo "PASS $1"; }
fail() { echo "FAIL $1"; nfail=$((nfail + 1)); }
# skip <case> [reason]: print a SKIP line for the case, with the reason in parentheses if given.
skip() { echo "SKIP $1${2:+ ($2)}"; }
# lychee_missing: the real-lychee cases cannot run: a failure if REQUIRE_LYCHEE is set (CI), else a skip.
lychee_missing() {
    if [ -n "${REQUIRE_LYCHEE:-}" ]; then fail "md-links (real lychee): lychee is required (REQUIRE_LYCHEE is set) but not installed"
    else skip "md-links (real lychee)" "lychee not installed"; fi
}
# assert <case> <cmd...>: PASS if the command succeeds.
assert() { name=$1; shift; if "$@"; then pass "$name"; else fail "$name"; fi; }

case $(uname -s) in MINGW* | MSYS* | CYGWIN*) windows=1 ;; *) windows="" ;; esac
have_rustfmt=""; rustfmt --version >/dev/null 2>&1 && have_rustfmt=1
# Real tools, as seen before the stubs were put on PATH.
have_jq=""; PATH=$real_path command -v jq >/dev/null 2>&1 && have_jq=1
real_cargo=$(PATH=$real_path command -v cargo 2>/dev/null) && (cd "$T" && "$real_cargo" --version) >/dev/null 2>&1 || real_cargo=""

# mkrepo <name>: fresh repo $r with a copy of .githooks (no tests dir), the real forbidden-words check
# and a gears.mk pinning cargo-gears 0.0.10.
mkrepo() {
    r="$T/$1"
    rm -rf "$r"; mkdir -p "$r/.githooks" "$r/.github/scripts" "$r/.gears-dna"
    echo 'CARGO_GEARS_VERSION ?= 0.0.10' > "$r/.gears-dna/gears.mk"
    git -C "$r" init -q
    for f in "$src"/.githooks/*; do [ -f "$f" ] && cp "$f" "$r/.githooks/"; done
    cp "$src/.github/forbidden-words.json" "$r/.github/"
    cp "$src/.github/scripts/check-forbidden-words.pl" "$src/.github/scripts/check-forbidden-words.sh" "$r/.github/scripts/"
    cp "$src/rustfmt.toml" "$r/" 2>/dev/null || :
}
# hook <repo> <hook> [args]: runs a hook script of the repo; output in $T/out, status in $rc.
hook() {
    hr=$1; hh=$2; shift 2
    rc=0
    (cd "$hr" && sh ".githooks/$hh" "$@") > "$T/out" 2>&1 || rc=$?
}
# marker <repo>: print the repo's local gears.hooks config value (empty if unset).
marker() ( repo=$1; git -C "$repo" config --local --get gears.hooks )
is_true() ( repo=$1; [ "$(marker "$repo")" = true ] )
# is_false <repo>: succeed if the repo's gears.hooks marker is exactly false.
is_false() ( repo=$1; [ "$(marker "$repo")" = false ] )
# link_hook <hook> <where>: symlink to the source hook, falling back to a copy (Git Bash).
link_hook() ( hook_src=$1 hook_dst=$2; ln -sf "$hook_src" "$hook_dst" 2>/dev/null || cp "$hook_src" "$hook_dst" )

# ---- install ----
mkrepo i1; mkdir "$r/sub"
(cd "$r/sub" && sh ../.githooks/install.sh) > "$T/out" 2>&1
assert "install from subdir: pre-commit" test -e "$r/.git/hooks/pre-commit"
assert "install from subdir: pre-push" test -e "$r/.git/hooks/pre-push"
assert "install sets marker" is_true "$r"

git -C "$r" config core.hooksPath rel-hooks
(cd "$r/sub" && sh ../.githooks/install.sh) > "$T/out" 2>&1
assert "install with relative hooksPath" test -e "$r/rel-hooks/pre-commit"

git -C "$r" config core.hooksPath "$T/abs-hooks"
(cd "$r/sub" && sh ../.githooks/install.sh) > "$T/out" 2>&1
assert "install with absolute hooksPath" test -e "$T/abs-hooks/pre-push"

mkrepo i2
hook "$r" install.sh --quiet
assert "install --quiet exits 0" test "$rc" = 0
assert "install --quiet installs hooks" test -e "$r/.git/hooks/pre-push"
assert "install --quiet on fresh repo sets marker" is_true "$r"

# ---- uninstall ----
mkrepo u1; hook "$r" install.sh
hook "$r" install.sh --uninstall
assert "uninstall removes own link" test ! -e "$r/.git/hooks/pre-commit"
assert "uninstall sets marker to false" is_false "$r"
hook "$r" install.sh --quiet
assert "--quiet after uninstall creates no pre-commit" test ! -e "$r/.git/hooks/pre-commit"
assert "--quiet after uninstall creates no pre-push" test ! -e "$r/.git/hooks/pre-push"
assert "--quiet after uninstall keeps marker false" is_false "$r"
hook "$r" install.sh
assert "plain install after uninstall re-creates pre-commit" test -e "$r/.git/hooks/pre-commit"
assert "plain install after uninstall re-creates pre-push" test -e "$r/.git/hooks/pre-push"
assert "plain install after uninstall sets marker true" is_true "$r"

mkrepo u2; mkdir -p "$r/.git/hooks"; hook "$r" install.sh
# Foreign target must exist: Git Bash `ln -s` copies the target and fails on a missing one.
mkdir -p "$T/other/.githooks"; echo '#!/bin/sh' > "$T/other/.githooks/pre-commit"
ln -sf "$T/other/.githooks/pre-commit" "$r/.git/hooks/pre-commit"
hook "$r" install.sh --uninstall
assert "uninstall keeps foreign link" test -e "$r/.git/hooks/pre-commit"
if [ -L "$r/.git/hooks/pre-commit" ]; then
    assert "uninstall reports foreign link" grep -q 'not this clone' "$T/out"
else
    skip "uninstall reports foreign link" "ln -s made a copy here"
fi

mkrepo u3; mkdir -p "$r/.git/hooks"
cp "$r/.githooks/pre-commit" "$r/.git/hooks/pre-commit"
hook "$r" install.sh
assert "install treats identical copy as ours" grep -q "^ok: .*pre-commit" "$T/out"
assert "install does not skip identical copy" test -z "$(grep SKIP "$T/out")"
hook "$r" install.sh --uninstall
assert "uninstall removes identical copy" test ! -e "$r/.git/hooks/pre-commit"

# A copy of an older hook version (Git Bash) is still ours: install refreshes it, uninstall removes it.
mkrepo u5; mkdir -p "$r/.git/hooks"
cp "$r/.githooks/pre-commit" "$r/.git/hooks/pre-commit"; echo '# old version' >> "$r/.git/hooks/pre-commit"
hook "$r" install.sh
assert "install reports updated stale copy" grep -q "^updated .*pre-commit" "$T/out"
assert "install refreshes stale copy" cmp -s "$r/.git/hooks/pre-commit" "$r/.githooks/pre-commit"
assert "install does not skip stale copy" test -z "$(grep SKIP "$T/out")"
rm -f "$r/.git/hooks/pre-commit"
cp "$r/.githooks/pre-commit" "$r/.git/hooks/pre-commit"; echo '# old version' >> "$r/.git/hooks/pre-commit"
hook "$r" install.sh --uninstall
assert "uninstall removes stale copy" test ! -e "$r/.git/hooks/pre-commit"

mkrepo u6; mkdir -p "$r/.git/hooks"; printf '#!/bin/sh\necho mine\n' > "$r/.git/hooks/pre-push"
cp "$r/.git/hooks/pre-push" "$T/foreign-copy"
hook "$r" install.sh
assert "install skips foreign file" grep -q '^SKIP: .*pre-push' "$T/out"
assert "install leaves foreign file untouched" cmp -s "$r/.git/hooks/pre-push" "$T/foreign-copy"
hook "$r" install.sh --uninstall
assert "uninstall leaves foreign file untouched" cmp -s "$r/.git/hooks/pre-push" "$T/foreign-copy"

# Another clone may use a copy in a shared hooks dir: uninstall keeps it.
mkrepo u3s; mkdir -p "$T/shared-copy"; git -C "$r" config core.hooksPath "$T/shared-copy"
cp "$r/.githooks/pre-commit" "$T/shared-copy/pre-commit"
hook "$r" install.sh --uninstall
assert "uninstall keeps copy in shared hooks dir" test -e "$T/shared-copy/pre-commit"
assert "uninstall reports kept shared copy" grep -q 'shared hooks dir' "$T/out"

mkrepo u4; mkdir -p "$r/.git/hooks"; echo '#!/bin/sh' > "$r/.git/hooks/pre-commit"
hook "$r" install.sh
assert "install skips foreign regular file" grep -q '^SKIP: .*pre-commit' "$T/out"
hook "$r" install.sh --uninstall
assert "uninstall keeps foreign regular file" test -f "$r/.git/hooks/pre-commit"

# ---- make auto-install (the parse-time lines of gears-rust.mk, verbatim) ----
if ! command -v make >/dev/null 2>&1; then
    skip "make auto-install: installs hooks" "no make"
    skip "make auto-install: respects uninstall" "no make"
else
    mkrepo m1
    grep -E '^(_HOOKS_MSG :=|\$\(if \$\(_HOOKS_MSG\))' "$src/gears-rust.mk" > "$r/Makefile"
    printf 'all:\n\t@:\n' >> "$r/Makefile"
    (cd "$r" && make) > "$T/out" 2>&1
    assert "make auto-install: installs hooks" test -e "$r/.git/hooks/pre-push"
    assert "make auto-install: sets marker" is_true "$r"
    hook "$r" install.sh --uninstall
    (cd "$r" && make) > "$T/out" 2>&1
    assert "make auto-install: respects uninstall (no links)" test ! -e "$r/.git/hooks/pre-commit"
    assert "make auto-install: respects uninstall (marker)" is_false "$r"
fi

# ---- unwritable hooks dir ----
mkrepo w1; mkdir -p "$r/.git/hooks"; chmod 555 "$r/.git/hooks"
if [ -n "$windows" ] || [ "$(id -u)" = 0 ]; then
    skip "unwritable hooks dir: plain exits 1" "chmod does not restrict here"
    skip "unwritable hooks dir: --quiet exits 0" "chmod does not restrict here"
else
    hook "$r" install.sh
    assert "unwritable hooks dir: plain exits 1" test "$rc" = 1
    hook "$r" install.sh --quiet
    assert "unwritable hooks dir: --quiet exits 0" test "$rc" = 0
fi
chmod 755 "$r/.git/hooks"

# ---- untrusted repo behind a shared (global) hooks dir ----
mkrepo e1; mkdir "$T/shared"
git config --global core.hooksPath "$T/shared"
link_hook "$src/.githooks/pre-commit" "$T/shared/pre-commit"
printf '#!/bin/sh\necho ran > "%s/pwned"\n' "$T" > "$r/.githooks/pre-commit"
chmod +x "$r/.githooks/pre-commit"
(cd "$r" && echo x > f && git add f && git commit -qm a) > "$T/out" 2>&1
assert "untrusted repo without marker: own hook not run" test ! -e "$T/pwned"
git -C "$r" config --local gears.hooks true
(cd "$r" && echo y > f && git add f && git commit -qm b) > "$T/out" 2>&1
assert "repo with marker: own hook runs" test -e "$T/pwned"
git config --global --unset core.hooksPath

# ---- pre-commit ----
mkrepo f1; git -C "$r" config --local gears.hooks true
if [ -z "$have_rustfmt" ]; then
    skip "rustfmt: unformatted staged fails" "no rustfmt"
    skip "rustfmt: formatted staged passes" "no rustfmt"
else
    printf 'fn main(){\n1+1;\n}\n' > "$r/a.rs"; git -C "$r" add a.rs
    printf 'fn main() {\n    1 + 1;\n}\n' > "$r/a.rs"
    hook "$r" pre-commit
    assert "rustfmt: unformatted staged fails (worktree formatted)" test "$rc" != 0
    git -C "$r" add a.rs
    printf 'fn main(){\n1+1;\n}\n' > "$r/a.rs"
    hook "$r" pre-commit
    assert "rustfmt: formatted staged passes (worktree unformatted)" test "$rc" = 0
fi

mkrepo f2; git -C "$r" config --local gears.hooks true
: > "$STUB_LOG"
echo hi > "$r/résumé.md"; git -C "$r" add .
hook "$r" pre-commit
assert "non-ASCII path reaches lychee" grep -Fqx 'lychee-arg résumé.md' "$STUB_LOG"

mkrepo f3; git -C "$r" config --local gears.hooks true
mkdir -p "$r/docs"; echo hi > "$r/docs/a.md"; git -C "$r" add .
: > "$STUB_LOG"
hook "$r" pre-commit
assert "pre-commit: docs change does not run cfs (pre-push does)" test -z "$(grep 'cfs validate' "$STUB_LOG")"

mkrepo f4; git -C "$r" config --local gears.hooks true
printf 'a\r\nb\r\n' > "$r/crlf.txt"; git -C "$r" add crlf.txt
hook "$r" pre-commit
assert "CRLF staged file fails pre-commit" test "$rc" != 0
assert "CRLF failure names the check" grep -q 'FAILED crlf' "$T/out"

mkrepo f5; git -C "$r" config --local gears.hooks true
hook "$r" pre-commit
assert "nothing staged exits 0" test "$rc" = 0

# ---- pre-push ----
mkrepo p1; r="$T/p1"
mkdir -p "$r/pk/src"
printf '[package]\nname = "pk"\n' > "$r/pk/Cargo.toml"
echo 'fn a() {}' > "$r/pk/src/lib.rs"; printf '[workspace]\n' > "$r/Cargo.toml"
# app depends on pk; fz is outside the workspace; cf-gears-oagw sits in gears/oagw
for pn in app:app fz:fz cf-gears-oagw:gears/oagw; do
    mkdir -p "$r/${pn#*:}/src"
    printf '[package]\nname = "%s"\n' "${pn%%:*}" > "$r/${pn#*:}/Cargo.toml"
    echo 'fn a() {}' > "$r/${pn#*:}/src/lib.rs"
done
cat > "$T/metadata.json" <<'JSON'
{"packages":[{"id":"pk","name":"pk"},{"id":"app","name":"app"},{"id":"fz","name":"fz"},{"id":"cf-gears-oagw","name":"cf-gears-oagw"}],
 "workspace_members":["pk","app","cf-gears-oagw"],
 "resolve":{"nodes":[{"id":"pk","deps":[]},{"id":"app","deps":[{"pkg":"pk"}]},{"id":"cf-gears-oagw","deps":[]}]}}
JSON
git -C "$r" add -A; git -C "$r" commit -qm base
git -C "$r" branch -M main; git -C "$r" config --local gears.hooks true
git -C "$r" checkout -qb feat0
zeros=0000000000000000000000000000000000000000
# push <sha>: runs pre-push as git would; output in $T/out, cargo calls in $STUB_LOG.
push() {
    push_sha=$1
    : > "$STUB_LOG"; rc=0
    echo "refs/heads/feat $push_sha refs/heads/feat $zeros" |
        (cd "$r" && sh .githooks/pre-push) > "$T/out" 2>&1 || rc=$?
}
# head_sha: print the HEAD commit SHA of the test repo $r.
head_sha() { git -C "$r" rev-parse HEAD; }

echo '# x' >> "$r/Cargo.toml"; git -C "$r" commit -qam c1
push "$(head_sha)"
assert "pre-push: root Cargo.toml -> clippy --workspace" grep -q 'cargo clippy --workspace' "$STUB_LOG"
assert "pre-push: exits 0" test "$rc" = 0

# dylint setup problems fail dylint with the fix instead of running it into a driver build error
STUB_GEARS_VERSION=0.0.8; export STUB_GEARS_VERSION
push "$(head_sha)"
unset STUB_GEARS_VERSION
assert "pre-push: old cargo-gears fails dylint" grep -q 'FAILED dylint -- fix the setup above' "$T/out"
assert "pre-push: old cargo-gears -> install hint" grep -q 'hook: dylint: cargo-gears 0.0.8 is older than 0.0.10.*cargo install --locked cargo-gears@0.0.10$' "$T/out"
assert "pre-push: old cargo-gears -> dylint not run" test -z "$(grep 'cargo gears lint' "$STUB_LOG")"
git config --global url.file:///nowhere/clippy.git.insteadOf https://github.com/rust-lang/rust-clippy
push "$(head_sha)"
git config --global --unset url.file:///nowhere/clippy.git.insteadOf
assert "pre-push: rust-clippy URL rewrite fails dylint" grep -q 'FAILED dylint -- fix the setup above' "$T/out"
assert "pre-push: rust-clippy URL rewrite -> unset hint" grep -q "hook: dylint: git config rewrites the rust-clippy URL.*git config --global --unset 'url.file:///nowhere/clippy.git.insteadof'$" "$T/out"
# git applies a rule only if its prefix starts the URL: one for a longer name leaves rust-clippy alone
git config --global url.file:///nowhere/extra.git.insteadOf https://github.com/rust-lang/rust-clippy-extra
push "$(head_sha)"
git config --global --unset url.file:///nowhere/extra.git.insteadOf
assert "pre-push: rewrite of another repo (rust-clippy-extra) does not block dylint" grep -q 'cargo gears lint --dylint' "$STUB_LOG"
STUB_GEARS_VERSION=0.0.11; export STUB_GEARS_VERSION
push "$(head_sha)"
unset STUB_GEARS_VERSION
assert "pre-push: newer cargo-gears runs dylint" grep -q 'cargo gears lint --dylint$' "$STUB_LOG"

git -C "$r" checkout -q main; git -C "$r" checkout -qb feat
old=$(head_sha)
echo 'fn b() {}' >> "$r/pk/src/lib.rs"; git -C "$r" commit -qam c2
new=$(head_sha)
git -C "$r" checkout -q --detach "$old"
push "$new"
assert "pre-push: sha != HEAD skips clippy" grep -q 'not the checked-out HEAD' "$T/out"
assert "pre-push: sha != HEAD runs no clippy" test -z "$(grep clippy "$STUB_LOG")"
git -C "$r" checkout -q feat

push "$(head_sha)"
if [ -n "$have_jq" ]; then
    assert "pre-push: package change -> -p pk" grep -q 'cargo clippy .*-p pk ' "$STUB_LOG"
else
    skip "pre-push: package change -> -p pk" "needs jq"
fi

echo 'fn c() {}' >> "$r/pk/src/lib.rs"
push "$(head_sha)"
assert "pre-push: dirty .rs -> note" grep -q 'uncommitted Rust/Cargo changes' "$T/out"
git -C "$r" checkout -q -- pk/src/lib.rs

FAIL_CLIPPY=1; export FAIL_CLIPPY
push "$(head_sha)"
unset FAIL_CLIPPY
assert "pre-push: cargo without clippy fails" test "$rc" != 0
assert "pre-push: cargo without clippy -> install hint" grep -q 'clippy needs clippy, not found. Install: rustup component add clippy' "$T/out"
assert "pre-push: cargo without clippy -> opt-out hint" grep -q 'GEARS_HOOKS_SKIP=clippy' "$T/out"
FAIL_CLIPPY=1 GEARS_HOOKS_SKIP=clippy; export FAIL_CLIPPY GEARS_HOOKS_SKIP
push "$(head_sha)"
unset FAIL_CLIPPY GEARS_HOOKS_SKIP
assert "pre-push: GEARS_HOOKS_SKIP=clippy -> skip notice" grep -q 'hook: skipping clippy (opted out' "$T/out"
assert "pre-push: GEARS_HOOKS_SKIP=clippy exits 0" test "$rc" = 0

# ---- pre-push: workspace members, dependents, dylint, base, stdin ----
# on_branch <name> <file>: new branch off main with one commit touching <file>; push it; back on feat.
on_branch() {
    git -C "$r" checkout -q main; git -C "$r" checkout -qb "$1"
    echo 'fn z() {}' >> "$r/$2"; git -C "$r" commit -qam "$1"
    push "$(head_sha)"
    git -C "$r" checkout -q feat; git -C "$r" branch -qD "$1"
}
# nojq <case-less>: runs push with a PATH that has the stubs and git/sed/grep etc. but no jq.
# Each tool is an exec wrapper, not a link: Git Bash's ln -s makes a copy, and a copied .exe
# cannot load the DLLs that sit next to the original.
nojq() {
    mkdir -p "$T/nojq"
    for t in git sh bash grep sed sort dirname head cat env tr uname basename wc awk id; do
        tp=$(PATH=$real_path command -v "$t") &&
            printf '#!/bin/sh\nexec "%s" "$@"\n' "$tp" > "$T/nojq/$t" && chmod +x "$T/nojq/$t"
    done
    # Homebrew dirs (CI macOS runners keep jq there) must not come back through the hooks' PATH fallback
    saved_path=$PATH; PATH="$T/stubs:$T/nojq"; GEARS_HOOKS_NO_PATH_FALLBACK=1; export GEARS_HOOKS_NO_PATH_FALLBACK
    "$@"
    PATH=$saved_path; unset GEARS_HOOKS_NO_PATH_FALLBACK
}
if [ -z "$have_jq" ]; then
    for c in "change outside the workspace is skipped" "change in pk also checks dependents" \
        "no jq -> clippy --workspace" "metadata failure -> clippy --workspace" "oagw change runs the cluster dylint" \
        "metadata failure + oagw change runs the cluster dylint"; do skip "pre-push: $c" "needs jq"; done
else
    on_branch feat-fz fz/src/lib.rs
    assert "pre-push: non-member package: no -p fz" test -z "$(grep -e '-p fz' "$STUB_LOG")"
    assert "pre-push: non-member package: no clippy" test -z "$(grep 'cargo clippy' "$STUB_LOG")"
    assert "pre-push: non-member package: skip line" grep -q 'hook: clippy: skipping fz (not a workspace member)' "$T/out"
    assert "pre-push: non-member package: exits 0" test "$rc" = 0

    push "$(head_sha)"
    assert "pre-push: pk change -> -p pk" grep -q 'cargo clippy .*-p pk ' "$STUB_LOG"
    assert "pre-push: pk change -> dependent -p app" grep -q 'cargo clippy .*-p app ' "$STUB_LOG"
    assert "pre-push: pk change -> summary" grep -q 'clippy: 2 package(s): 1 changed + 1 dependent(s)' "$T/out"
    assert "pre-push: pk only -> no OAGW cluster dylint" test -z "$(grep -e '-P cf-gears-oagw' "$STUB_LOG")"
    assert "pre-push: pk only -> workspace dylint" grep -q 'cargo gears lint --dylint$' "$STUB_LOG"

    nojq push "$(head_sha)"
    assert "pre-push: no jq -> clippy --workspace" grep -q 'cargo clippy --workspace' "$STUB_LOG"
    assert "pre-push: no jq -> note" grep -q 'note: jq not found (install: .*); running clippy on the whole workspace' "$T/out"

    STUB_METADATA_FAIL=1; export STUB_METADATA_FAIL
    push "$(head_sha)"
    unset STUB_METADATA_FAIL
    assert "pre-push: metadata failure -> clippy --workspace" grep -q 'cargo clippy --workspace' "$STUB_LOG"
    assert "pre-push: metadata failure -> note" grep -q 'note: cargo metadata failed; running clippy on the whole workspace' "$T/out"
    assert "pre-push: metadata failure exits 0" test "$rc" = 0

    on_branch feat-oagw gears/oagw/src/lib.rs
    assert "pre-push: oagw change -> cluster dylint" grep -q 'cargo gears lint --dylint -P cf-gears-oagw -F cluster' "$STUB_LOG"
    assert "pre-push: oagw change -> workspace dylint too" grep -q 'cargo gears lint --dylint$' "$STUB_LOG"
    STUB_METADATA_FAIL=1; export STUB_METADATA_FAIL
    on_branch feat-oagw gears/oagw/src/lib.rs
    unset STUB_METADATA_FAIL
    assert "pre-push: unknown package set + oagw files -> cluster dylint" grep -q 'cargo gears lint --dylint -P cf-gears-oagw -F cluster' "$STUB_LOG"
fi

# optional path dependency: the dependency graph must be the --all-features one clippy compiles.
# Real `cargo metadata` on a real workspace (the canned JSON above cannot catch a missing flag).
if [ -z "$have_jq" ] || [ -z "$real_cargo" ]; then
    skip "pre-push: optional dependency -> dependent checked" "needs jq and cargo"
else
    p1=$r
    mkrepo p2; r="$T/p2"
    mkdir -p "$r/base/src" "$r/app/src"
    printf '[workspace]\nmembers = ["base", "app"]\nresolver = "2"\n' > "$r/Cargo.toml"
    printf '[package]\nname = "base"\nversion = "0.1.0"\nedition = "2021"\n' > "$r/base/Cargo.toml"
    # app reaches base only through feature x; default features do not pull it in
    printf '[package]\nname = "app"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\nbase = { path = "../base", optional = true }\n\n[features]\ndefault = []\nx = ["dep:base"]\n' > "$r/app/Cargo.toml"
    echo 'pub fn a() {}' > "$r/base/src/lib.rs"; echo 'pub fn a() {}' > "$r/app/src/lib.rs"
    (cd "$r" && "$real_cargo" generate-lockfile --offline) > "$T/out" 2>&1
    git -C "$r" add -A; git -C "$r" commit -qm base
    git -C "$r" branch -M main; git -C "$r" config --local gears.hooks true
    git -C "$r" checkout -qb feat
    echo 'pub fn b() {}' >> "$r/base/src/lib.rs"; git -C "$r" commit -qam c1
    STUB_REAL_CARGO=$real_cargo; export STUB_REAL_CARGO
    push "$(head_sha)"
    unset STUB_REAL_CARGO
    assert "pre-push: optional dependency -> dependent checked" grep -q 'cargo clippy .*-p app ' "$STUB_LOG"
    assert "pre-push: optional dependency -> summary" grep -q 'clippy: 2 package(s): 1 changed + 1 dependent(s)' "$T/out"
    r=$p1
fi

# base ref: upstream/main beats origin/main; GEARS_HOOKS_BASE overrides; an unknown override skips
git -C "$r" update-ref refs/remotes/origin/main "$(head_sha)"
git -C "$r" update-ref refs/remotes/upstream/main main
push "$(head_sha)"
assert "pre-push: base prefers upstream/main" grep -q 'hook: base upstream/main (merge-base ' "$T/out"
GEARS_HOOKS_BASE=origin/main; export GEARS_HOOKS_BASE
push "$(head_sha)"
assert "pre-push: GEARS_HOOKS_BASE overrides" grep -q 'hook: base origin/main (merge-base ' "$T/out"
GEARS_HOOKS_BASE=nope; export GEARS_HOOKS_BASE
push "$(head_sha)"
unset GEARS_HOOKS_BASE
assert "pre-push: unknown GEARS_HOOKS_BASE says so" grep -q 'skipping all checks: base nope not found' "$T/out"
assert "pre-push: unknown GEARS_HOOKS_BASE exits 0" test "$rc" = 0
git -C "$r" update-ref -d refs/remotes/origin/main; git -C "$r" update-ref -d refs/remotes/upstream/main

# stdin belongs to the hook: a tool that reads stdin must not swallow the other pushed refs
: > "$STUB_LOG"; rc=0
STUB_DRAIN=1; export STUB_DRAIN
printf 'refs/heads/a %s refs/heads/a %s\nrefs/heads/b %s refs/heads/b %s\n' "$(head_sha)" "$zeros" "$(head_sha)" "$zeros" |
    (cd "$r" && sh .githooks/pre-push) > "$T/out" 2>&1 || rc=$?
unset STUB_DRAIN
assert "pre-push: tools reading stdin do not eat later refs" test "$(grep -c '^hook: base ' "$T/out")" = 2

# Stubs standing in for BSD grep (stock macOS): -P is rejected, anything else runs the real grep.
mkdir "$T/nopgrep"
cat > "$T/nopgrep/grep" <<STUB
#!/bin/sh
for a in "\$@"; do
    case \$a in --) break ;; -P | -[a-zA-Z]*P*) exit 2 ;; esac
done
exec "$(command -v grep)" "\$@"
STUB
printf '#!/bin/sh\nexit 2\n' > "$T/nopgrep/ggrep"
chmod +x "$T/nopgrep/"*

# pre-push: a forbidden word in a pushed commit fails the push (real script, plain perl)
# split so this file itself passes the forbidden-words check
bad_word="TO""DO"
echo "// $bad_word later" >> "$r/pk/src/lib.rs"; git -C "$r" commit -qam fw
push "$(head_sha)"
assert "pre-push: forbidden word fails" test "$rc" != 0
assert "pre-push: forbidden word names the check" grep -q 'FAILED forbidden-words' "$T/out"
git -C "$r" reset -q --hard HEAD~1

# ---- check-forbidden-words (the real script) ----
mkrepo fw
echo base > "$r/a.txt"; git -C "$r" add -A; git -C "$r" commit -qm base
echo "cyber""fabric" >> "$r/a.txt"; git -C "$r" commit -qam bad
# fw_run <PATH> <args...>: runs the CI entry point in $r; status in $rc.
fw_run() {
    fw_path=$1; shift
    rc=0
    (cd "$r" && PATH=$fw_path sh .github/scripts/check-forbidden-words.sh "$@") > "$T/out" 2>&1 || rc=$?
}
fw_run "$real_path" HEAD~1 HEAD
assert "forbidden-words: violation found" test "$rc" = 1
assert "forbidden-words: CI annotation" grep -q '^::error file=a.txt,line=2::Forbidden phrase' "$T/out"
# BSD grep (stock macOS) on PATH must not matter: the check does not use grep
fw_run "$T/nopgrep:$real_path" HEAD~1 HEAD
assert "forbidden-words: works without grep -P" test "$rc" = 1
fw_run "$real_path" HEAD HEAD
assert "forbidden-words: no added lines exits 0" test "$rc" = 0

# rule excludes: the forgotten-work marker is allowed in CHANGELOG.md, #[ignore] under tests/; ++-prefixed added lines are content
mkdir -p "$r/x/tests" "$r/sp ace"
echo "$bad_word: ok" > "$r/CHANGELOG.md"; echo '#[ignore]' > "$r/x/tests/t.rs"
printf '++ fine\n' > "$r/plus.txt"
git -C "$r" add -A; git -C "$r" commit -qm excl
fw_run "$real_path" HEAD~1 HEAD
assert "forbidden-words: rule excludePaths honoured" test "$rc" = 0
echo "fix""me" > "$r/sp ace/é.md"; git -C "$r" add -A; git -C "$r" commit -qm sp
fw_run "$real_path" HEAD~1 HEAD
assert "forbidden-words: path with space and non-ASCII" grep -q '^::error file=sp ace/é.md,line=1::' "$T/out"
# diff.interHunkContext would merge two hunks over context lines the parser does not count
seq 1 20 > "$r/ih.txt"; git -C "$r" add -A; git -C "$r" commit -qm ih
sed -e 's/^2$/two/' -e 's/^6$/six/' "$r/ih.txt" > "$r/ih.new"; mv "$r/ih.new" "$r/ih.txt"
echo "fix""me" > "$r/ij.txt"; git -C "$r" add -A; git -C "$r" commit -qm ih2
git -C "$r" config diff.interHunkContext 10
fw_run "$real_path" HEAD~1 HEAD
git -C "$r" config --unset diff.interHunkContext
assert "forbidden-words: diff.interHunkContext does not shift files and lines" grep -q '^::error file=ij.txt,line=1::' "$T/out"
# a path is a workflow command property: "," and ":" are escaped, and a newline cannot start a new command.
# The names go into the index only: Windows file systems refuse ":" and newlines, and the check reads commits.
# Git for Windows refuses them in the index too (core.protectNTFS), so that is turned off for this call.
# fw_commit_path <name>: commits a file <name> holding a forbidden word without touching the disk
fw_commit_path() {
    fw_blob=$(echo "fix""me" | git -C "$r" hash-object -w --stdin)
    git -C "$r" -c core.protectNTFS=false update-index --add --cacheinfo "100644,$fw_blob,$1"
    git -C "$r" commit -qm odd-name
}
fw_commit_path 'c,d:e.txt'
fw_run "$real_path" HEAD~1 HEAD
assert "forbidden-words: comma and colon in a path are escaped" grep -q '^::error file=c%2Cd%3Ae.txt,line=1::' "$T/out"
fw_commit_path "$(printf 'n\n::warning::x.txt')"
fw_run "$real_path" HEAD~1 HEAD
assert "forbidden-words: newline in a path stays in one command" grep -q '^::error file=n%0A%3A%3Awarning%3A%3Ax.txt,line=1::' "$T/out"
assert "forbidden-words: newline in a path starts no command" test -z "$(grep '^::warning' "$T/out")"

# ---- pre-commit: forbidden words in staged added lines ----
mkrepo fc; git -C "$r" config --local gears.hooks true
echo ok > "$r/a.txt"; git -C "$r" add a.txt
hook "$r" pre-commit
assert "pre-commit: clean staged lines pass" test "$rc" = 0
assert "pre-commit: forbidden-words step ran" grep -q '^hook: forbidden-words$' "$T/out"
git -C "$r" commit -qm base --no-verify
echo "$bad_word: later" >> "$r/a.txt"; git -C "$r" add a.txt
hook "$r" pre-commit
assert "pre-commit: staged forbidden word fails" test "$rc" != 0
assert "pre-commit: names file and line" grep -q '^a.txt:2: Forbidden phrase' "$T/out"
# only staged lines count: an unstaged forbidden word does not fail the commit
git -C "$r" reset -q a.txt; echo more >> "$r/b.txt"; git -C "$r" add b.txt
hook "$r" pre-commit
assert "pre-commit: unstaged forbidden word ignored" test "$rc" = 0


# ---- lib.sh: need(), opt-out, PATH fallback ----
mkrepo lb
HOOK_CMD=commit  # read by lib.sh's fail()
# lib_run <function>: runs the function in $r with lib.sh sourced; output in $T/out, status in $rc.
lib_run() {
    rc=0
    (cd "$r" && . .githooks/lib.sh && "$1") > "$T/out" 2>&1 || rc=$?
}
# need_case <check> [<tool>]: calls need and prints its status and the hook's failed flag.
# shellcheck disable=SC2031 # $failed is set by the lib.sh sourced in lib_run's subshell, where this runs
need_case() { n_rc=0; need "$@" || n_rc=$?; echo "rc=$n_rc failed=$failed"; }
t_missing() { need_case x no-such-tool-1; }
t_present() { need_case x sh; }
t_nocheck() { need_case x; }
lib_run t_missing
assert "need: missing tool fails the hook" grep -q 'rc=1 failed=1' "$T/out"
assert "need: missing tool names the tool" grep -q 'hook: x needs no-such-tool-1, not found' "$T/out"
assert "need: missing tool -> opt-out hint" grep -q 'GEARS_HOOKS_SKIP=x' "$T/out"
GEARS_HOOKS_SKIP="a, x"; export GEARS_HOOKS_SKIP
lib_run t_missing
unset GEARS_HOOKS_SKIP
assert "need: GEARS_HOOKS_SKIP list skips without failing" grep -q 'rc=1 failed=0' "$T/out"
assert "need: skip notice" grep -q 'hook: skipping x (opted out' "$T/out"
git -C "$r" config gears.hooksSkip all
lib_run t_nocheck
git -C "$r" config --unset gears.hooksSkip
assert "need: gears.hooksSkip=all skips" grep -q 'rc=1 failed=0' "$T/out"
lib_run t_present
assert "need: present tool runs the check" grep -q 'rc=0 failed=0' "$T/out"
# shellcheck disable=SC2031 # version_ge comes from the lib.sh sourced in lib_run's subshell
t_ver() {
    for ge in "0.0.10 0.0.8" "0.0.8 0.0.8" "1.0 0.9.9" "0.1.0-rc1 0.1" "0.0.10 0.0.10.0"; do
        # shellcheck disable=SC2086 # two words: the versions
        version_ge $ge || echo "not >=: $ge"
    done
    for lt in "0.0.8 0.0.10" "0.9 0.10" "0.0.9 0.0.9.1"; do
        # shellcheck disable=SC2086
        ! version_ge $lt || echo "not <: $lt"
    done
    echo checked
}
lib_run t_ver
assert "lib: version_ge compares dotted versions numerically" test "$(cat "$T/out")" = checked
# IDE push: cargo is not on PATH, but rustup's bin dir exists
mkdir -p "$T/ch/bin"; printf '#!/bin/sh\nexit 0\n' > "$T/ch/bin/cargo"; chmod +x "$T/ch/bin/cargo"
rc=0
# PATH: only the tools sourcing lib.sh needs, as wrappers (a system cargo in /usr/bin must not answer)
mkdir "$T/minbin"
for t in git sed head awk cat uname dirname; do
    printf '#!/bin/sh\nexec "%s" "$@"\n' "$(command -v "$t")" > "$T/minbin/$t"
done
chmod +x "$T/minbin/"*
# shellcheck disable=SC2123,SC2030 # the restricted PATH is the point, and it must stay inside this subshell
(cd "$r" && CARGO_HOME="$T/ch" PATH="$T/minbin" && . .githooks/lib.sh && command -v cargo) > "$T/out" 2>&1 || rc=$?
assert "lib: cargo found via CARGO_HOME/bin when not on PATH" grep -qx "$T/ch/bin/cargo" "$T/out"

# ---- doctor ----
mkrepo dr
rc=0; (cd "$r" && sh .githooks/doctor.sh) > "$T/out" 2>&1 || rc=$?
assert "doctor: lists prerequisites" grep -q '^git hooks prerequisites' "$T/out"
assert "doctor: reports the forbidden-words tool" grep -q 'perl JSON::PP' "$T/out"
STUB_GEARS_VERSION=0.0.8; export STUB_GEARS_VERSION
rc=0; (cd "$r" && sh .githooks/doctor.sh) > "$T/out" 2>&1 || rc=$?
unset STUB_GEARS_VERSION
assert "doctor: old cargo-gears -> exit 1" test "$rc" = 1
assert "doctor: old cargo-gears -> problem with install hint" grep -q 'PROBLEM  cargo-gears 0.0.8 is older than 0.0.10.*cargo install --locked cargo-gears@0.0.10$' "$T/out"
git config --global url.file:///nowhere/clippy.git.insteadOf https://github.com/rust-lang/rust-clippy
rc=0; (cd "$r" && sh .githooks/doctor.sh --brief) > "$T/out" 2>&1 || rc=$?
git config --global --unset url.file:///nowhere/clippy.git.insteadOf
assert "doctor --brief: rust-clippy URL rewrite -> exit 1" test "$rc" = 1
assert "doctor --brief: names the cargo-gears setup" grep -q 'missing .*cargo-gears setup' "$T/out"
# an uninitialized submodule (index entry, nothing checked out)
printf '[submodule "sub"]\n\tpath = sub\n\turl = ./nowhere\n' > "$r/.gitmodules"
git -C "$r" update-index --add --cacheinfo "160000,1111111111111111111111111111111111111111,sub"
rc=0; (cd "$r" && sh .githooks/doctor.sh --brief) > "$T/out" 2>&1 || rc=$?
assert "doctor --brief: uninitialized submodule -> exit 1" test "$rc" = 1
assert "doctor --brief: names submodules" grep -q 'missing .*submodules' "$T/out"
# pre-commit: lychee failure with a submodule not checked out says so
git -C "$r" config --local gears.hooks true
echo hi > "$r/x.md"; git -C "$r" add x.md
FAIL_LYCHEE=1; export FAIL_LYCHEE
hook "$r" pre-commit
unset FAIL_LYCHEE
assert "pre-commit: lychee + missing submodule -> init hint" grep -q 'FAILED lychee -- submodules are not checked out' "$T/out"


# ---- pre-commit: Markdown links beyond the staged .md files ----
mkrepo ml; git -C "$r" config --local gears.hooks true
mkdir -p "$r/docs/sub" "$r/other"
echo x > "$r/docs/sub/DESIGN.md"; echo 'see [d](DESIGN.md)' > "$r/docs/sub/index.md"
echo 'see [d](../docs/sub/DESIGN.md)' > "$r/other/far.md"; echo 'see [u](unrelated.md)' > "$r/other/DESIGN.md"
git -C "$r" add -A; git -C "$r" commit -qm base --no-verify
git -C "$r" rm -q docs/sub/DESIGN.md
: > "$STUB_LOG"
hook "$r" pre-commit
assert "pre-commit: deletion-only commit runs lychee" grep -q '^hook: lychee$' "$T/out"
assert "pre-commit: deletion -> same-dir linker checked" grep -qx 'lychee-arg docs/sub/index.md' "$STUB_LOG"
assert "pre-commit: deletion -> linker elsewhere checked" grep -qx 'lychee-arg other/far.md' "$STUB_LOG"
assert "pre-commit: deletion -> unrelated same-name file not checked" test -z "$(grep -x 'lychee-arg other/DESIGN.md' "$STUB_LOG")"
git -C "$r" reset -q --hard

# a staged .md linking to a file that exists but is not staged
echo '<p/>' > "$r/docs/new.html"; echo 'see [n](new.html)' >> "$r/docs/sub/index.md"
git -C "$r" add docs/sub/index.md
STUB_LYCHEE_DUMP="docs/new.html docs/sub other"; export STUB_LYCHEE_DUMP
hook "$r" pre-commit
assert "pre-commit: link to untracked file only warns" test "$rc" = 0
assert "pre-commit: warning names the untracked target" grep -qx 'docs/sub/index.md: docs/new.html' "$T/out"
assert "pre-commit: tracked directory link is fine" test -z "$(grep -x 'docs/sub/index.md: docs/sub' "$T/out")"

# pre-push: the same link fails unless the target is in the pushed commit
git -C "$r" commit -qm link --no-verify
git -C "$r" branch -M main; git -C "$r" checkout -qb feat
git -C "$r" update-ref refs/heads/main HEAD~1
push "$(head_sha)"
assert "pre-push: link to a file not in the pushed commit fails" grep -q 'FAILED md-links' "$T/out"
assert "pre-push: names the missing target" grep -qx 'docs/sub/index.md: docs/new.html' "$T/out"
git -C "$r" add docs/new.html; git -C "$r" commit -qm target --no-verify
push "$(head_sha)"
assert "pre-push: target committed later passes" test -z "$(grep 'FAILED' "$T/out")"
assert "pre-push: docs change runs cfs validate" grep -qx 'cfs validate' "$STUB_LOG"
# a target missing from the disk too: pre-push runs no lychee, so this check must catch it
echo 'see [g](gone.html)' >> "$r/docs/sub/index.md"; git -C "$r" commit -qam gone --no-verify
STUB_LYCHEE_DUMP="docs/gone.html"
push "$(head_sha)"
assert "pre-push: link to a target missing from disk fails" grep -q 'FAILED md-links' "$T/out"
assert "pre-push: names the target missing from disk" grep -qx 'docs/sub/index.md: docs/gone.html' "$T/out"
# lychee --dump failing must not read as "no links"
STUB_LYCHEE_DUMP_FAIL=1; export STUB_LYCHEE_DUMP_FAIL
push "$(head_sha)"
assert "pre-push: lychee --dump failure fails md-links" grep -q 'FAILED md-links -- lychee --dump failed' "$T/out"
assert "pre-push: lychee --dump failure shows its error" grep -q 'stub dump failure' "$T/out"
echo x >> "$r/docs/sub/index.md"; git -C "$r" add docs/sub/index.md
hook "$r" pre-commit
assert "pre-commit: lychee --dump failure only warns" grep -q 'hook: warning: could not list the links' "$T/out"
git -C "$r" reset -q --hard
unset STUB_LYCHEE_DUMP_FAIL STUB_LYCHEE_DUMP

# lychee percent-encodes link URLs, the checkout root included: a root with a space, a non-ASCII target
mkrepo "root sp"; git -C "$r" config --local gears.hooks true
mkdir -p "$r/docs"; echo '<p/>' > "$r/docs/ok.html"; echo '<p/>' > "$r/docs/résumé.html"
echo '[a](ok.html) [b](résumé.html)' > "$r/docs/x.md"
git -C "$r" add docs/ok.html docs/x.md
STUB_LYCHEE_DUMP="docs/ok.html docs/r%C3%A9sum%C3%A9.html"; export STUB_LYCHEE_DUMP
hook "$r" pre-commit
unset STUB_LYCHEE_DUMP
assert "pre-commit: encoded root and non-ASCII target -> warning" grep -qx 'docs/x.md: docs/résumé.html' "$T/out"
assert "pre-commit: encoded root, committed target is fine" test -z "$(grep -x 'docs/x.md: docs/ok.html' "$T/out")"

# a staged link out of the repository: pre-commit only warns (the stub reports docs/../../x.md, like lychee would)
mkrepo esc; git -C "$r" config --local gears.hooks true
mkdir -p "$r/docs"; echo 'see [x](../../x.md)' > "$r/docs/x.md"; git -C "$r" add docs/x.md
STUB_LYCHEE_DUMP="docs/../../x.md"; export STUB_LYCHEE_DUMP
hook "$r" pre-commit
unset STUB_LYCHEE_DUMP
assert "pre-commit: link outside the repository only warns" test "$rc" = 0
assert "pre-commit: warning names the outside link" grep -qx 'docs/x.md: ../../x.md (outside the repository)' "$T/out"

# lychee missing: a skip, or a failure when REQUIRED (CI)
out=$(unset REQUIRE_LYCHEE; nfail=0; lychee_missing; echo "nfail=$nfail")
assert "md-links: lychee missing, not required -> SKIP, no failure" test "$out" = "$(printf 'SKIP md-links (real lychee) (lychee not installed)\nnfail=0')"
# shellcheck disable=SC2030 # nfail is reset and read inside the command substitution on purpose
out=$(REQUIRE_LYCHEE=1; nfail=0; lychee_missing; echo "nfail=$nfail")
assert "md-links: lychee missing, REQUIRE_LYCHEE=1 -> FAIL naming lychee" test "$(printf '%s\n' "$out" | grep -c '^FAIL .*lychee is required')" = 1
assert "md-links: lychee missing, REQUIRE_LYCHEE=1 -> counted as a failure" test "$(printf '%s\n' "$out" | tail -n 1)" = nfail=1

# ---- md-links with the real lychee: the .md files come from the commit, not the disk ----
real_lychee=$(PATH=$real_path command -v lychee 2>/dev/null) || real_lychee=""
if [ -z "$real_lychee" ]; then
    lychee_missing
else
    mkdir -p "$T/reallychee"; ln -sf "$real_lychee" "$T/reallychee/lychee" 2>/dev/null || cp "$real_lychee" "$T/reallychee/lychee"
    # shellcheck disable=SC2031 # the restricted PATH above lived in a subshell; this is the outer PATH
    PATH="$T/reallychee:$PATH"
    # mlrepo: repo $r with docs/doc.md -> a.md, README.md -> dir/only.md's dir and "image one.png", on main;
    # then branch feat
    mlrepo() {
        mkrepo mlr; git -C "$r" config --local gears.hooks true
        echo 'offline = true' > "$r/lychee.toml"
        mkdir -p "$r/docs" "$r/dir"
        echo x > "$r/docs/a.md"; echo x > "$r/dir/only.md"; echo x > "$r/image one.png"
        echo 'see [a](a.md)' > "$r/docs/doc.md"
        printf '[d](dir/) [i](image%%20one.png) [a](docs/a.md)\n' > "$r/README.md"
        git -C "$r" add -A; git -C "$r" commit -qm base --no-verify
        git -C "$r" branch -M main; git -C "$r" checkout -qb feat
    }
    mlrepo
    echo 'see [b](broken.md)' > "$r/docs/doc.md"; git -C "$r" commit -qam broken --no-verify
    echo 'see [a](a.md) again' > "$r/docs/doc.md"
    push "$(head_sha)"
    assert "md-links: broken link committed, fixed only on disk -> fails" grep -qx 'docs/doc.md: docs/broken.md' "$T/out"
    git -C "$r" commit -qam fixed --no-verify
    echo 'see [b](broken.md)' > "$r/docs/doc.md"
    push "$(head_sha)"
    assert "md-links: link broken only on disk -> passes" test -z "$(grep 'FAILED md-links' "$T/out")"
    git -C "$r" checkout -q -- docs/doc.md

    git -C "$r" rm -q --cached docs/a.md; git -C "$r" commit -qm untrack --no-verify
    push "$(head_sha)"
    assert "md-links: target untracked, README unchanged -> fails" grep -qx 'README.md: docs/a.md' "$T/out"

    mlrepo; git -C "$r" rm -q dir/only.md; git -C "$r" commit -qm rmdir --no-verify
    push "$(head_sha)"
    assert "md-links: last file of a linked directory deleted -> fails" grep -qx 'README.md: dir' "$T/out"

    mlrepo; git -C "$r" rm -q "image one.png"; git -C "$r" commit -qm rmimg --no-verify
    push "$(head_sha)"
    assert "md-links: percent-encoded link to a deleted file -> fails" grep -qx 'README.md: image one.png' "$T/out"

    # a query is not part of the target; a "#" name is not a --files-from comment; [a] is not a glob
    mlrepo; echo 'see [q](a.md?raw=1)' > "$r/docs/doc.md"
    echo 'see [b](broken.md)' > "$r/docs/#guide.md"; echo 'see [b](broken.md)' > "$r/docs/[a].md"
    git -C "$r" add -A; git -C "$r" commit -qm names --no-verify
    push "$(head_sha)"
    assert "md-links: link with a query to a committed file passes" test -z "$(grep 'docs/doc.md:' "$T/out")"
    assert "md-links: file named #... is checked" grep -qx 'docs/#guide.md: docs/broken.md' "$T/out"
    assert "md-links: file named [a].md is checked" grep -qx 'docs/\[a\].md: docs/broken.md' "$T/out"

    # submodules come from the pushed commit, not from the current index
    mlrepo; printf '[submodule "sub"]\n\tpath = sub\n\turl = ./nowhere\n' > "$r/.gitmodules"
    git -C "$r" update-index --add --cacheinfo "160000,1111111111111111111111111111111111111111,sub"
    echo 'see [s](../sub/x.md)' > "$r/docs/doc.md"; git -C "$r" add .gitmodules docs; git -C "$r" commit -qm sub --no-verify
    git -C "$r" rm -q --cached sub
    push "$(head_sha)"
    git -C "$r" reset -q
    assert "md-links: link into a submodule of the pushed commit passes" test -z "$(grep 'FAILED md-links' "$T/out")"

    # a branch that is not checked out: md-links still runs, cfs is named as skipped
    mlrepo; echo 'see [b](broken.md)' > "$r/docs/doc.md"; git -C "$r" commit -qam broken --no-verify
    other=$(head_sha); git -C "$r" checkout -q main
    push "$other"
    assert "md-links: pushed commit not checked out -> still fails" grep -qx 'docs/doc.md: docs/broken.md' "$T/out"
    assert "md-links: not checked out -> names cfs as skipped" grep -q 'skipping clippy, dylint and cfs' "$T/out"

    # links out of the repository: lychee --offline fails on them, so the hook must too
    # mlesc <link...>: repo with the links in docs/doc.md, committed and pushed
    mlesc() {
        mlrepo; : > "$r/docs/doc.md"
        for l in "$@"; do printf 'see [x](%s)\n' "$l" >> "$r/docs/doc.md"; done
        git -C "$r" commit -qam links --no-verify
        push "$(head_sha)"
    }
    # mlpass <case> <link...>: the hook passes and md-links ran
    mlpass() { c=$1; shift; mlesc "$@"; assert "$c: rc=0" test "$rc" = 0; assert "$c: md-links ran" grep -qx 'hook: md-links' "$T/out"; }
    # mlesc_fails <case> <expected line>
    mlesc_fails() { assert "$1: fails" test "$rc" = 1; assert "$1: FAILED md-links" grep -q 'FAILED md-links' "$T/out"; assert "$1: names the link" grep -qxF "$2" "$T/out"; }
    mlesc '../../some.md'
    mlesc_fails "md-links: link out of the repository" 'docs/doc.md: ../../some.md (outside the repository)'
    mlpass "md-links: link to the root directory" '../'
    mlpass "md-links: root directory with a query and a fragment" '../?raw=1#section'
    mlpass "md-links: link back into the repository via .." '../docs/../README.md'
    mlesc '../../some%20file.md?raw=1#section'
    mlesc_fails "md-links: encoded outside link with a query" 'docs/doc.md: ../../some file.md (outside the repository)'
    mlesc '%2e%2e/%2e%2e/out.md'
    mlesc_fails "md-links: encoded dots outside" 'docs/doc.md: ../../out.md (outside the repository)'
    mlesc '..%2f..%2fout.md'
    mlesc_fails "md-links: encoded slashes outside" 'docs/doc.md: ../../out.md (outside the repository)'
    mlesc '../../out.md' 'broken.md'
    mlesc_fails "md-links: outside link next to a broken one" 'docs/doc.md: ../../out.md (outside the repository)'
    assert "md-links: the broken link is named too" grep -qx 'docs/doc.md: docs/broken.md' "$T/out"
    mlrepo; echo 'see [x](../../out.md)' > "$r/docs/[a].md"; git -C "$r" add -A; git -C "$r" commit -qm glob --no-verify
    push "$(head_sha)"
    mlesc_fails "md-links: outside link in a file named [a].md (per-file path)" 'docs/[a].md: ../../out.md (outside the repository)'
    mlrepo; printf '[submodule "sub"]\n\tpath = sub\n\turl = ./nowhere\n' > "$r/.gitmodules"
    git -C "$r" update-index --add --cacheinfo "160000,1111111111111111111111111111111111111111,sub"
    echo 'see [s](../sub/..%2f..%2fout.md)' > "$r/docs/doc.md"; git -C "$r" add .gitmodules docs; git -C "$r" commit -qm sub --no-verify
    push "$(head_sha)"
    mlesc_fails "md-links: outside link past a submodule" 'docs/doc.md: ../../out.md (outside the repository)'
    git -C "$r" reset -q

    # _mlt_pairs on a synthetic dump: only file URLs outside the root are findings
    # mlt_check <case> <root prefix> <expected output, printf %b> <urls...>
    mlt_check() {
        c=$1; pre=$2; want=$3; shift 3
        got=$(cd "$r" && . .githooks/lib.sh && mlt_pre=$pre && printf '%s\n' "$@" | _mlt_pairs docs/doc.md)
        # shellcheck disable=SC2031 # c is set here; the earlier $(...) subshells only read it
        assert "$c" test "$got" = "$(printf '%b' "$want")"
    }
    mlt_check "md-links: _mlt_pairs, root spellings, sibling dir, https" file:///tmp/r/t/ \
        'docs/doc.md\tdocs/a.md\ndocs/doc.md\t../../t-other/x.md\tE' \
        file:///tmp/r/t/ file:///tmp/r/t file:///tmp/r/t/docs/a.md file:///tmp/r/t-other/x.md https://example.com/x
    mlt_check "md-links: _mlt_pairs, Windows drive case, other drive, backslashes" file:///C:/r/t/ \
        'docs/doc.md\tdocs/a.md\ndocs/doc.md\tD:/r/t/docs/a.md\tE\ndocs/doc.md\t../../x.md\tE\ndocs/doc.md\tD:/C:/r/t\tE' \
        file:///c:/r/t/docs/a.md file:///D:/r/t/docs/a.md 'file:///C:/r/t/docs/..%5c..%5cx.md' 'file:///D:/..%2fC:/r/t'
    mlt_check "md-links: _mlt_pairs, a file URL with a host is outside" file:///tmp/r/t/ \
        'docs/doc.md\tfile://tmp/r/t\tE' file://tmp/r/t
    mlt_check "md-links: _mlt_pairs, 01 is not 1 (string compare)" file:///tmp/1/t/ \
        'docs/doc.md\t../../../01/t/README.md\tE' file:///tmp/01/t/README.md
    mlt_check "md-links: _mlt_pairs, Windows file:/// after another drive" file:///C:/r/t/ \
        'docs/doc.md\tD:/x\tE\ndocs/doc.md\tfile:///\tE' file:///D:/x file:///
    mlt_check "md-links: _mlt_pairs, encoded tab stays encoded" file:///tmp/r/t/ \
        'docs/doc.md\tdocs/missing%09E\ndocs/doc.md\t../../a%09b.md\tE' \
        file:///tmp/r/t/docs/missing%09E file:///tmp/r/a%09b.md
    # shellcheck disable=SC2031 # the restricted PATH of an earlier subshell does not reach this one
    PATH=$(printf '%s\n' "$PATH" | sed "s#^$T/reallychee:##")
fi

# shellcheck disable=SC2031 # the nfail resets inside lychee_missing's test subshells are local
[ "$nfail" = 0 ] || { echo "$nfail case(s) failed"; exit 1; }
