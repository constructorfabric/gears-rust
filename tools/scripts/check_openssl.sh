#!/bin/sh
# Check that openssl-sys (pulled in by cargo-geiger) can find OpenSSL on this
# machine, before `make setup` spends minutes compiling cargo-geiger.
#
# Mirrors the discovery order of openssl-sys's build script for a native build:
#   1. <TARGET>_OPENSSL_DIR / OPENSSL_DIR, or the INCLUDE_DIR + LIB_DIR pair
#      (each target-prefixed variable wins over the generic one);
#   2. on macOS, the Homebrew, pkgsrc and MacPorts well-known locations;
#   3. pkg-config.
# Exits 0 when one of them succeeds, 1 with install hints otherwise.
# OPENSSL_CHECK_ROOT prefixes the well-known paths (used by the tests).

root="${OPENSSL_CHECK_ROOT:-}"

# openssl-sys reads "${TARGET}_NAME" first (TARGET upper-cased, '-' -> '_').
openssl_env() {
    if [ -n "$target_prefix" ]; then
        eval "value=\${${target_prefix}_$1:-}"
        if [ -n "$value" ]; then printf '%s' "$value"; return; fi
    fi
    eval "printf '%s' \"\${$1:-}\""
}

host="$(rustc -vV 2>/dev/null | sed -n 's/^host: //p')"
target_prefix="$(printf '%s' "$host" | tr 'a-z-' 'A-Z_')"

if [ -n "$(openssl_env OPENSSL_DIR)" ]; then exit 0; fi
if [ -n "$(openssl_env OPENSSL_INCLUDE_DIR)" ] && [ -n "$(openssl_env OPENSSL_LIB_DIR)" ]; then exit 0; fi

os="$(uname -s)"
if [ "$os" = "Darwin" ]; then
    case "$host" in
        aarch64-apple-darwin) homebrew_dir="$root/opt/homebrew" ;;
        *) homebrew_dir="$root/usr/local" ;;
    esac
    for formula in openssl@4 openssl@3 openssl@3.0; do
        if [ -e "$homebrew_dir/opt/$formula" ]; then exit 0; fi
    done
    if command -v brew >/dev/null 2>&1; then
        for formula in openssl@4 openssl@3 openssl@3.0; do
            prefix="$(brew --prefix "$formula" 2>/dev/null)"
            if [ -n "$prefix" ] && [ -e "$prefix" ]; then exit 0; fi
        done
    fi
    for dir in "$root/opt/pkg" "$root/opt/local"; do  # pkgsrc, MacPorts
        if [ -d "$dir/include/openssl" ]; then exit 0; fi
    done
fi

if pkg-config --exists openssl 2>/dev/null; then exit 0; fi

echo "ERROR: cargo-geiger requires OpenSSL development files, but none were found."
case "$os" in
    Darwin) echo "Install them with: brew install openssl@3 pkg-config" ;;
    Linux)
        echo "Debian/Ubuntu: sudo apt-get install pkg-config libssl-dev"
        echo "Fedora/RHEL: sudo dnf install pkgconf-pkg-config openssl-devel" ;;
    *) echo "Install pkg-config and your platform's OpenSSL development package." ;;
esac
echo "Alternatively, set OPENSSL_DIR to an existing OpenSSL installation."
echo "Then rerun: make setup"
exit 1
