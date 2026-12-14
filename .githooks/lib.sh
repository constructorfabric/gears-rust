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
        cargo-gears) echo "cargo install --locked cargo-gears" ;;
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

# missing_link_targets <md...>: reads the paths of a commit (or the index) on stdin and prints
# "<md>: <path>" for each local link in the .md files to a file that exists in the working tree but not in
# that list. lychee checks the working tree, CI the pushed commit: a forgotten `git add` passes lychee here.
# Links into submodules are not checked.
missing_link_targets() {
    mlt_root=$(git rev-parse --show-toplevel)
    case $mlt_root in /*) mlt_pre="file://$mlt_root/" ;; *) mlt_pre="file:///$mlt_root/" ;; esac  # Git Bash: C:/...
    mlt_subs=$(git ls-files -s | awk '$1 == 160000 {print $4}')
    mlt_list=$(mktemp) || return 0
    cat > "$mlt_list"
    # One process per .md file and one awk at the end, nothing per link: a doc can have hundreds.
    for mlt_f in "$@"; do
        lychee --dump --offline --no-progress --config lychee.toml "$mlt_f" 2>/dev/null |
            awk -v pre="$mlt_pre" -v f="$mlt_f" 'index($0, pre) == 1 {
                p = substr($0, length(pre) + 1); sub(/#.*/, "", p); gsub(/%20/, " ", p); print f "\t" p }'
    done | while IFS='	' read -r mlt_f mlt_p; do
        [ -e "$mlt_p" ] || continue  # missing altogether: lychee reports it
        for mlt_s in $mlt_subs; do case $mlt_p in "$mlt_s" | "$mlt_s"/*) continue 2 ;; esac; done
        printf '%s\t%s\n' "$mlt_f" "$mlt_p"
    done | awk -F '\t' '
        # the list: every path and each of its parent directories
        NR == FNR { t[$0] = 1; n = split($0, a, "/"); d = a[1]; for (i = 2; i <= n; i++) { t[d] = 1; d = d "/" a[i] }; next }
        !(($2 in t) || (($2 "/") in t) || seen[$0]++) { print $1 ": " $2 }' "$mlt_list" -
    rm -f "$mlt_list"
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
