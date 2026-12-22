#!/bin/sh
set -eu

repository=${REXIPE_REPO:-}
version=${REXIPE_VERSION:-latest}
dest=${REXIPE_INSTALL_DIR:-"$HOME/.local/bin"}

fail() {
    printf 'rexipe: %s\n' "$*" >&2
    exit 1
}

case $(uname -s) in
    Darwin) platform=apple-darwin ;;
    Linux) platform=unknown-linux-musl ;;
    *) fail 'Supported systems are macOS and Linux.' ;;
esac
case $(uname -m) in
    arm64|aarch64) arch=aarch64 ;;
    x86_64|amd64) arch=x86_64 ;;
    *) fail 'Supported architectures are arm64 and x86_64.' ;;
esac
asset=rexipe-$arch-$platform

if [ -z "${REXIPE_DIST_DIR:-}" ]; then
    [ -n "$repository" ] || fail 'Set REXIPE_REPO to the GitHub owner/repository or use the installer from a release.'
    base=https://github.com/$repository/releases
    case $version in
        latest) base=$base/latest/download ;;
        v*) base=$base/download/$version ;;
        *) fail 'Use a version tag such as v0.1.0.' ;;
    esac
fi

fetch() {
    if [ -n "${REXIPE_DIST_DIR:-}" ]; then
        cp "$REXIPE_DIST_DIR/$1" "$tmp/$1"
    else
        curl --proto '=https' --proto-redir '=https' -fsSL "$base/$1" -o "$tmp/$1"
    fi
}

mkdir -p "$dest"
[ ! -d "$dest/rexipe" ] || fail "$dest/rexipe is a directory"
tmp=$(mktemp -d "$dest/.rexipe.XXXXXXXX")
trap 'rm -rf "$tmp"' EXIT
trap 'exit 1' HUP INT TERM
fetch SHA256SUMS
fetch "$asset"
expected=$(awk -v file="$asset" '$2 == file { print $1 }' "$tmp/SHA256SUMS")
if command -v sha256sum >/dev/null 2>&1; then
    actual=$(sha256sum < "$tmp/$asset")
else
    actual=$(shasum -a 256 < "$tmp/$asset")
fi
[ "${actual%% *}" = "$expected" ] || fail "SHA-256 mismatch for $asset"
chmod 755 "$tmp/$asset"
reported=$("$tmp/$asset" --version)
case $version in
    latest) ;;
    *) [ "$reported" = "rexipe ${version#v}" ] || fail "Unexpected version: $reported" ;;
esac
mv -f "$tmp/$asset" "$dest/rexipe"
printf 'Installed %s at %s/rexipe\n' "$reported" "$dest"
