# Shared helpers for .githooks/pre-commit, .githooks/pre-push and .githooks/doctor.sh (sourced, POSIX sh).
# Same PATH tweak as .gears-dna/gears.mk: pipx installs cfs into ~/.local/bin.
PATH="$HOME/.local/bin:$PATH"
# Hooks started by an IDE or GUI git client do not read the shell profile, so cargo, `cargo install`
# binaries and Homebrew tools may be missing from PATH. Append their usual places (appending keeps
# whatever is already on PATH first); doctor.sh reports what was added. GEARS_HOOKS_NO_PATH_FALLBACK=1
# turns it off (the hook tests hide tools with a restricted PATH).
path_added=""
[ -n "${GEARS_HOOKS_NO_PATH_FALLBACK:-}" ] ||
for d in "${CARGO_HOME:-$HOME/.cargo}/bin" /opt/homebrew/opt/rustup/bin /usr/local/opt/rustup/bin \
    /opt/homebrew/bin /usr/local/bin; do
    [ -d "$d" ] || continue
    case ":$PATH:" in *":$d:"*) continue ;; esac
    PATH="$PATH:$d"
    path_added="$path_added${path_added:+ }$d"
done
failed=0
# The cargo-gears version CI installs (.gears-dna/gears.mk); empty outside a gears-rust work tree.
gears_min=$(sed -n 's/^CARGO_GEARS_VERSION[[:space:]]*?=[[:space:]]*\([0-9][0-9.]*\).*/\1/p' \
    "$(git rev-parse --show-toplevel 2>/dev/null)/.gears-dna/gears.mk" 2>/dev/null | head -n 1)

# have <tool>: succeeds if the tool works. clippy/rustfmt are probed by running them:
# the rustup proxies exist on PATH even when the component is not installed.
have() (
    tool=$1
    case "$tool" in
        # perl with the JSON::PP core module: minimal Fedora perl (pulled in by git) lacks it
        "perl JSON::PP") perl -MJSON::PP -e 1 >/dev/null 2>&1 ;;
        clippy) cargo clippy --version >/dev/null 2>&1 ;;
        rustfmt) rustfmt --version >/dev/null 2>&1 ;;
        *) command -v "$tool" >/dev/null 2>&1 ;;
    esac
)

# os_kind: macos, windows (Git Bash), apt, dnf, apk, pacman or linux.
os_kind() (
    case $(uname -s) in
        Darwin) echo macos; exit 0 ;;
        MINGW* | MSYS* | CYGWIN*) echo windows; exit 0 ;;
    esac
    for pm in apt-get dnf apk pacman; do
        command -v "$pm" >/dev/null 2>&1 || continue
        case $pm in apt-get) echo apt ;; *) echo "$pm" ;; esac
        exit 0
    done
    echo linux
)

# install_hint <tool>: how to install the tool on this OS.
install_hint() (
    tool=$1
    os=$(os_kind)
    # pkg <package> <winget id>: the OS package manager's install command.
    pkg() {
        case $os in
            macos) echo "brew install $1" ;;
            apt) echo "sudo apt install $1" ;;
            dnf) echo "sudo dnf install $1" ;;
            apk) echo "sudo apk add $1" ;;
            pacman) echo "sudo pacman -S $1" ;;
            windows) echo "winget install $2" ;;
            *) echo "install $1 with your package manager" ;;
        esac
    }
    case $tool in
        cargo) echo "install rustup (https://rustup.rs), then open a new shell" ;;
        rustfmt | clippy) echo "rustup component add $tool" ;;
        cfs) echo "pipx install git+https://github.com/constructorfabric/studio.git" ;;
        cargo-gears) echo "cargo install --locked cargo-gears${gears_min:+@$gears_min}" ;;
        lychee) case $os in macos) echo "brew install lychee" ;; *) echo "cargo install --locked lychee" ;; esac ;;
        jq) pkg jq jqlang.jq ;;
        "perl JSON::PP")
            case $os in
                macos | windows) echo "perl ships with macOS and Git for Windows: make sure the 'perl' on PATH is that one" ;;
                dnf) echo "sudo dnf install perl-JSON-PP" ;;
                *) pkg perl StrawberryPerl.StrawberryPerl ;;
            esac ;;
        *) echo "install $tool" ;;
    esac
)

# version_ge <a> <b>: succeeds if dotted version a >= b (numeric parts; a suffix like -rc1 is ignored).
version_ge() (
    a=$1; b=$2
    while [ -n "$a$b" ]; do
        x=${a%%.*}; y=${b%%.*}
        if [ "$a" = "$x" ]; then a=""; else a=${a#*.}; fi
        if [ "$b" = "$y" ]; then b=""; else b=${b#*.}; fi
        x=${x%%[!0-9]*}; y=${y%%[!0-9]*}
        [ "${x:-0}" -gt "${y:-0}" ] && exit 0
        [ "${x:-0}" -lt "${y:-0}" ] && exit 1
    done
    exit 0
)

# gears_dylint_problem: prints, one per line with its fix, what makes dylint fail here though CI passes:
# cargo-gears older than CARGO_GEARS_VERSION in .gears-dna/gears.mk (CI installs exactly that; cargo-gears
# <= 0.0.9 bundles dylint <= 6.2, whose driver build checks out rust-clippy `master`, now renamed), or a git
# URL rewrite of rust-clippy (the old workaround for that; dylint >= 6.3 checks out `main` and fails through
# it). Prints nothing when all is well. The driver is built once per toolchain, so either may hide until
# the lints bump their nightly.
gears_dylint_problem() (
    v=$(cargo gears --version 2>/dev/null | awk '{print $NF}')
    if [ -n "$gears_min" ] && [ -n "$v" ] && ! version_ge "$v" "$gears_min"; then
        echo "cargo-gears $v is older than $gears_min, the version CI runs; its dylint cannot build its driver -> cargo install --locked cargo-gears@$gears_min"
    fi
    # git < 2.26 has no --show-scope: then name no scope in the hint
    { git config --show-scope --get-regexp '^url\..*\.insteadof$' 2>/dev/null ||
        git config --get-regexp '^url\..*\.insteadof$' 2>/dev/null | sed 's/^/? /'; } |
        # a rule applies when its prefix starts the URL: rust-clippy itself, not e.g. rust-clippy-extra
        awk '$3 ~ /^https:\/\/github\.com\/rust-lang\/rust-clippy(\.git)?\/?$/ {
            s = ($1 == "?") ? "" : "--" $1 " "
            printf "git config rewrites the rust-clippy URL (%s), an old dylint workaround that now breaks the driver build -> git config %s--unset '\''%s'\''\n", $2, s, $2 }'
)

# skipped <check>: succeeds if the user opted out of the check via GEARS_HOOKS_SKIP or git config
# gears.hooksSkip: check names separated by spaces or commas; "all" skips every check.
skipped() (
    list=${GEARS_HOOKS_SKIP:-}
    [ -n "$list" ] || list=$(git config --get gears.hooksSkip 2>/dev/null) || list=""
    IFS=' ,'
    for c in $list; do
        if [ "$c" = "$1" ] || [ "$c" = all ]; then exit 0; fi
    done
    exit 1
)

# need <check> [<tool>]: succeeds if the check should run. An opted-out check prints a notice and is
# not run; a missing tool fails the hook with an install hint, never a silent skip.
need() {
    if skipped "$1"; then
        echo "hook: skipping $1 (opted out via GEARS_HOOKS_SKIP / gears.hooksSkip)"
        return 1
    fi
    [ -n "${2:-}" ] || return 0
    have "$2" && return 0
    echo "hook: $1 needs $2, not found. Install: $(install_hint "$2")"
    echo "hook: or skip the check: GEARS_HOOKS_SKIP=$1 (for good: git config gears.hooksSkip $1); all tools: make doctor"
    fail "$1" "install $2"
    return 1
}

# _mlt_pairs <md>: lychee --dump output on stdin -> "<md>\t<repo path>" per local link (missing_link_targets),
# "<md>\t<path>\tE" for a link that leaves the snapshot root (path as written from the .md, "../.." and all)
_mlt_pairs() {
    # lychee percent-encodes the URL (spaces, non-ASCII, also in the checkout root): decode it byte by
    # byte (LC_ALL=C: %c of a byte > 127 is that byte) after cutting the query and the fragment (a "?" or
    # "#" in a file name is encoded, so the first raw one is a delimiter), collapse "." and ".." (a decoded
    # "%2f" is a separator too) and compare the segments with the root's: not below it is outside
    LC_ALL=C awk -v pre="$mlt_pre" -v f="$1" '
    function dec(s,   o, i, h) {
        o = ""
        while ((i = index(s, "%")) > 0) {
            h = tolower(substr(s, i + 1, 2))
            if (h ~ /^[0-9a-f][0-9a-f]$/ && h != "00") {
                o = o substr(s, 1, i - 1) sprintf("%c", (index(x, substr(h, 1, 1)) - 1) * 16 + index(x, substr(h, 2, 1)) - 1)
                s = substr(s, i + 3)
            } else { o = o substr(s, 1, i); s = substr(s, i + 1) }
        }
        return o s
    }
    # collapse the path s into seg[1..n]; returns n. A Windows drive ("C:") is upper-cased and pinned:
    # ".." never removes it, so a link to another drive stays on that drive
    function segs(s, seg,   a, m, i, n, lo) {
        split("", seg); m = split(s, a, "/"); n = 0; lo = 0; i = 1
        while (i <= m && a[i] == "") i++
        if (win && a[i] ~ /^[A-Za-z]:$/) { seg[++n] = toupper(a[i]); lo = 1; i++ }
        for (; i <= m; i++) {
            if (a[i] == "" || a[i] == ".") continue
            if (a[i] == "..") { if (n > lo) n--; continue }
            seg[++n] = a[i]
        }
        return n
    }
    BEGIN {
        x = "0123456789abcdef"
        win = (pre ~ /^file:\/\/\/[A-Za-z]:/)
        k = segs(substr(pre, 8), root)
        d = gsub(/\//, "/", f)
    }
    # a decoded tab or newline would break the tab-separated records: keep it encoded
    { u = $0; sub(/[?#].*/, "", u); u = dec(u); gsub(/\t/, "%09", u); gsub(/\n/, "%0A", u) }
    index(u, "file://") != 1 { next }
    # file://host/...: not a path on this machine
    substr(u, 8, 1) != "/" { print f "\t" u "\tE"; next }
    {
        if (win) gsub(/\\/, "/", u)
        n = segs(substr(u, 8), seg)
        for (c = 0; c < k && c < n && seg[c + 1] "" == root[c + 1] ""; c++) ;  # "" "": compare as strings, 1 != 01
        if (c == k) {
            if (n == k) next
            p = seg[k + 1]
            for (i = k + 2; i <= n; i++) p = p "/" seg[i]
            print f "\t" p ((u ~ /\/$/) ? "/" : "")
        } else {
            # another drive: as is; else relative to the .md file: up out of its directory (d levels),
            # then up out of the root
            # no path at all (file:///): as is
            if (n == 0) { print f "\t" u "\tE"; next }
            if (win && c == 0) {
                p = seg[1]
                for (i = 2; i <= n; i++) p = p "/" seg[i]
                print f "\t" p "\tE"
                next
            }
            p = ""
            for (i = 0; i < d; i++) p = p "../"
            for (i = c; i < k; i++) p = p "../"
            for (i = c + 1; i <= n; i++) p = p seg[i] (i < n ? "/" : "")
            print f "\t" p "\tE"
        }
    }'
}

# _mlt_missing: "<md>\t<path>[\tE]" pairs on stdin -> "<md>: <path>" for each path not in $mlt_list
# (nor a parent directory of a path in it) and not in a submodule (missing_link_targets); an E pair (a link
# outside the root) is always reported, as "<md>: <path> (outside the repository)", before any exemption
_mlt_missing() {
    while IFS='	' read -r mlt_f mlt_p mlt_e; do
        if [ "$mlt_e" != E ]; then
            for mlt_s in $mlt_subs; do case $mlt_p in "$mlt_s" | "$mlt_s"/*) continue 2 ;; esac; done
        fi
        printf '%s\t%s\t%s\n' "$mlt_f" "$mlt_p" "$mlt_e"
    done | awk -F '\t' '
        # the list: every path and each of its parent directories
        NR == FNR { t[$0] = 1; n = split($0, a, "/"); d = a[1]; for (i = 2; i <= n; i++) { t[d] = 1; d = d "/" a[i] }; next }
        $3 == "E" { if (!seen[$0]++) print $1 ": " $2 " (outside the repository)"; next }
        !(($2 in t) || (($2 "/") in t) || seen[$0]++) { print $1 ": " $2 }' "$mlt_list" -
}

# missing_link_targets <rev> <md...>: reads the paths of <rev> (a commit, or INDEX for the index) on stdin
# and prints "<md>: <path>" for each local link in the .md files to a file that is not in that list, whether
# or not it exists in the working tree. The .md files are read from <rev> too, not from the disk (which
# may differ from what is committed or pushed): they are checked out into a snapshot under the git dir.
# An <md> that is not in the list is skipped. Links into submodules are not checked; links out of the
# repository are always reported. Returns 2, with
# lychee's error on stderr, if the links cannot be listed: an empty result then would read as "all fine".
missing_link_targets() {
    mlt_rev=$1; shift
    mlt_conf="$(git rev-parse --show-toplevel)/lychee.toml"
    # submodules of <rev> itself: the current index may have added or dropped some since
    if [ "$mlt_rev" = INDEX ]; then
        mlt_subs=$(git ls-files -s | awk '$1 == 160000 {print $4}')
    else
        mlt_subs=$(git ls-tree -r --full-tree "$mlt_rev" | awk '$1 == 160000 {print $4}')
    fi
    mlt_tmp=$(mktemp -d "$(git rev-parse --absolute-git-dir)/md-links.XXXXXX") || return 2
    mlt_list="$mlt_tmp/list" mlt_links="$mlt_tmp/links" mlt_err="$mlt_tmp/err" mlt_pairs="$mlt_tmp/pairs"
    cat > "$mlt_list"
    # the .md files of <rev>, at their paths, under $mlt_tmp/t (a temporary index for a commit)
    printf '%s\n' "$@" | awk 'NR == FNR { t[$0] = 1; next } ($0 in t) && !seen[$0]++' "$mlt_list" - > "$mlt_tmp/md"
    if [ "$mlt_rev" = INDEX ]; then
        git checkout-index --prefix="$mlt_tmp/t/" --stdin < "$mlt_tmp/md"
    else
        GIT_INDEX_FILE="$mlt_tmp/index" git read-tree "$mlt_rev" &&
            GIT_INDEX_FILE="$mlt_tmp/index" git checkout-index --prefix="$mlt_tmp/t/" --stdin < "$mlt_tmp/md"
    fi || { echo "hook: could not check out the .md files of $mlt_rev" >&2; rm -rf "$mlt_tmp"; return 2; }
    # lychee prints the snapshot's real path (Git Bash: C:/...)
    mlt_root=$(cd "$mlt_tmp/t" 2>/dev/null && pwd -P) || mlt_root="$mlt_tmp/t"
    ! command -v cygpath >/dev/null 2>&1 || mlt_root=$(cygpath -m "$mlt_root")
    case $mlt_root in /*) mlt_pre="file://$mlt_root/" ;; *) mlt_pre="file:///$mlt_root/" ;; esac
    # Fast path: one lychee call for all the files (--files-from: lychee >= 0.16), then nothing to report
    # in the usual case. Otherwise, or if that fails (older lychee), one call per file to name the source.
    # --files-from reads glob patterns and skips "#" comment lines: not when a name has glob characters or
    # starts with "#" (or with or at the end of blanks, which a line reader may trim).
    if [ -s "$mlt_tmp/md" ] && ! grep -qE '[][*?{}]|^[#[:space:]]|[[:space:]]$' "$mlt_tmp/md" &&
        (cd "$mlt_tmp/t" && lychee --dump --offline --no-progress --config "$mlt_conf" --files-from "$mlt_tmp/md") > "$mlt_links" 2> /dev/null; then
        _mlt_pairs - < "$mlt_links" > "$mlt_pairs"
        if [ -z "$(_mlt_missing < "$mlt_pairs")" ]; then
            rm -rf "$mlt_tmp"
            return 0
        fi
    fi
    : > "$mlt_pairs"
    mlt_rc=0
    # Two processes per .md file and one awk at the end, nothing per link: a doc can have hundreds.
    while IFS= read -r mlt_f; do
        # lychee expands an input with glob characters as a pattern: [x] matches x literally (lychee's
        # glob has no braces); ./ keeps a leading "#" or "-" from reading as anything but a path
        mlt_in=./$(printf '%s\n' "$mlt_f" | sed 's/[][*?]/[&]/g')
        if ! (cd "$mlt_tmp/t" && lychee --dump --offline --no-progress --config "$mlt_conf" "$mlt_in") > "$mlt_links" 2> "$mlt_err"; then
            printf 'hook: lychee --dump failed on %s:\n' "$mlt_f" >&2
            cat "$mlt_err" >&2
            mlt_rc=2
            continue
        fi
        _mlt_pairs "$mlt_f" < "$mlt_links" >> "$mlt_pairs"
    done < "$mlt_tmp/md"
    _mlt_missing < "$mlt_pairs"
    rm -rf "$mlt_tmp"
    return $mlt_rc
}

# step <check>: announces a check; follow with `cmd || fail <check> <fix hint>`.
step() { echo "hook: $1"; }

# fail <check> <fix hint>: records the failure, never aborts.
fail() {
    echo "hook: FAILED $1 -- $2 (bypass: git $HOOK_CMD --no-verify)"
    failed=1
}

# finish: exit non-zero if any check failed.
finish() { exit "$failed"; }
