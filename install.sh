#!/bin/sh
# Install the verso CLI from a GitHub Release.
#
#   curl -fsSL https://vso.pub/install.sh | sh
#   curl -fsSL https://vso.pub/install.sh | sh -s -- --prefix /usr/local --version v0.1.0
#
# Downloads the release archive for this OS and CPU, checks it against the
# release's SHA256SUMS, and copies `verso` into <prefix>/bin. The default
# prefix is ~/.local, so no sudo is needed.
#
# Environment overrides (mainly for testing):
#   VERSO_INSTALL_BASE_URL  release download base, default
#                           https://github.com/verso-md/verso/releases
#                           (a file:// URL to a directory holding
#                           download/<tag>/<asset> also works)
#
# Source: install.sh in the verso repository.

set -eu
# An exported CDPATH makes `cd` print the directory and resolve relative
# paths against CDPATH entries, which would corrupt bin_dir below.
unset CDPATH

REPO_URL="https://github.com/verso-md/verso"
BASE_URL="${VERSO_INSTALL_BASE_URL:-$REPO_URL/releases}"
TMP_DIR=""
TMP_BIN=""
PREFIX=""
VERSION=""

usage() {
    cat <<'EOF'
Install the verso CLI.

Usage: install.sh [--prefix DIR] [--version TAG]

Options:
  --prefix DIR    Install verso to DIR/bin (default: ~/.local)
  --version TAG   Install this release, e.g. v0.1.0 (default: latest release)
  -h, --help      Show this help
EOF
}

say() { printf 'verso-install: %s\n' "$*" >&2; }
die() { say "error: $*"; exit 1; }

cleanup() {
    if [ -n "$TMP_BIN" ]; then rm -f "$TMP_BIN"; fi
    if [ -n "$TMP_DIR" ]; then rm -rf "$TMP_DIR"; fi
}

main() {
    while [ $# -gt 0 ]; do
        case "$1" in
            --prefix)
                [ $# -ge 2 ] || die "--prefix needs a directory"
                PREFIX="$2"; shift 2 ;;
            --prefix=*) PREFIX="${1#*=}"; shift ;;
            --version)
                [ $# -ge 2 ] || die "--version needs a tag, e.g. v0.1.0"
                VERSION="$2"; shift 2 ;;
            --version=*) VERSION="${1#*=}"; shift ;;
            -h|--help) usage; exit 0 ;;
            *) usage >&2; die "unknown option: $1" ;;
        esac
    done

    if [ -z "$PREFIX" ]; then
        [ -n "${HOME:-}" ] || die "HOME is not set; pass --prefix DIR"
        PREFIX="$HOME/.local"
    fi

    if command -v curl >/dev/null 2>&1; then
        fetch() { curl -fsSL --proto '=https,file' -o "$2" "$1"; }
        # Print the URL a request ends up at after redirects.
        resolve() { curl -fsSLI --proto '=https,file' -o /dev/null -w '%{url_effective}' "$1"; }
    elif command -v wget >/dev/null 2>&1; then
        # GNU wget can refuse non-HTTPS redirects; busybox wget can't, so
        # there the SHA256SUMS check is the only guard.
        wget_https=""
        if wget --help 2>&1 | grep -q -- '--https-only'; then wget_https="--https-only"; fi
        # shellcheck disable=SC2086
        fetch() { wget -q $wget_https -O "$2" "$1"; }
        resolve() {
            # shellcheck disable=SC2086
            wget -q $wget_https -S --spider "$1" 2>&1 | sed -n 's/^ *[Ll]ocation: *//p' | tail -n 1 | tr -d '\r'
        }
    else
        die "need curl or wget to download verso"
    fi

    if command -v sha256sum >/dev/null 2>&1; then
        sha256() { sha256sum "$1" | cut -d ' ' -f 1; }
    elif command -v shasum >/dev/null 2>&1; then
        sha256() { shasum -a 256 "$1" | cut -d ' ' -f 1; }
    else
        die "need sha256sum or shasum to verify the download"
    fi

    os="$(uname -s)"
    arch="$(uname -m)"
    case "$os" in
        Darwin) os_part="apple-darwin" ;;
        Linux) os_part="unknown-linux-musl" ;;
        *) die "unsupported OS: $os (verso ships binaries for macOS and Linux)" ;;
    esac
    case "$arch" in
        arm64|aarch64) arch_part="aarch64" ;;
        x86_64|amd64) arch_part="x86_64" ;;
        *) die "unsupported CPU architecture: $arch (verso ships binaries for x86_64 and arm64)" ;;
    esac
    # An x86_64 shell under Rosetta on Apple silicon still gets the native build.
    if [ "$os" = Darwin ] && [ "$arch_part" = x86_64 ] \
        && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = 1 ]; then
        arch_part="aarch64"
        say "Rosetta shell on Apple silicon detected; installing the native arm64 build"
    fi
    target="$arch_part-$os_part"

    if [ -z "$VERSION" ]; then
        # /releases/latest redirects to /releases/tag/<tag> for the newest
        # non-prerelease release.
        latest="$(resolve "$BASE_URL/latest")" || die "could not find the latest release at $BASE_URL/latest"
        VERSION="${latest##*/}"
        case "$VERSION" in
            v[0-9]*) ;;
            *) die "could not find the latest release at $BASE_URL/latest (got: ${latest:-nothing})" ;;
        esac
    fi
    case "$VERSION" in
        v*) tag="$VERSION" ;;
        *) tag="v$VERSION" ;;
    esac
    version="${tag#v}"

    asset="verso-$version-$target.tar.gz"
    download="$BASE_URL/download/$tag"

    trap cleanup EXIT
    trap 'exit 1' INT TERM
    TMP_DIR="$(mktemp -d 2>/dev/null || mktemp -d -t verso-install)" || die "could not create a temporary directory"
    tmp="$TMP_DIR"

    say "downloading verso $version for $target"
    fetch "$download/$asset" "$tmp/$asset" || die "download failed: $download/$asset"
    fetch "$download/SHA256SUMS" "$tmp/SHA256SUMS" || die "download failed: $download/SHA256SUMS"

    expected="$(awk -v f="$asset" '$2 == f || $2 == "*" f { print $1; exit }' "$tmp/SHA256SUMS")"
    [ -n "$expected" ] || die "$asset is not listed in SHA256SUMS"
    actual="$(sha256 "$tmp/$asset")"
    [ "$expected" = "$actual" ] || die "checksum mismatch for $asset (expected $expected, got $actual)"

    tar -xzf "$tmp/$asset" -C "$tmp"
    src="$tmp/verso-$version-$target/verso"
    [ -f "$src" ] || die "archive does not contain verso-$version-$target/verso"

    mkdir -p "$PREFIX/bin" || die "could not create $PREFIX/bin (try --prefix with a directory you own)"
    # Absolute path without trailing slashes, so the PATH check and hint are right.
    bin_dir="$(cd "$PREFIX/bin" && pwd)" || die "could not enter $PREFIX/bin"
    # Copy next to the destination, then rename, so a running verso is never
    # left half-written.
    TMP_BIN="$bin_dir/.verso.tmp.$$"
    cp "$src" "$TMP_BIN" || die "could not write to $bin_dir (try --prefix with a directory you own)"
    chmod 755 "$TMP_BIN" || die "could not make $TMP_BIN executable"
    mv -f "$TMP_BIN" "$bin_dir/verso" || die "could not move verso into $bin_dir"
    TMP_BIN=""

    say "installed $("$bin_dir/verso" --version 2>/dev/null || echo "verso $version") to $bin_dir/verso"

    case ":${PATH:-}:" in
        *":$bin_dir:"*) ;;
        *)
            say "$bin_dir is not on your PATH. Add it with:"
            say "  export PATH=\"$bin_dir:\$PATH\""
            ;;
    esac
}

# Everything runs from here, so a download cut short by `curl | sh` defines
# functions and exits instead of running a partial script.
main "$@"
