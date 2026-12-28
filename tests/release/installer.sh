#!/bin/sh
set -eu

sandbox=$(mktemp -d)
trap 'rm -rf "$sandbox"' EXIT
export REXIPE_INSTALL_DIR="$sandbox/bin with spaces"
export REXIPE_DIST_DIR="$sandbox/dist"
export REXIPE_VERSION="v$2"
mkdir "$REXIPE_DIST_DIR"
asset=rexipe-$3
cp "$1" "$REXIPE_DIST_DIR/$asset"
(
    cd "$REXIPE_DIST_DIR"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$asset" > SHA256SUMS
    else
        shasum -a 256 "$asset" > SHA256SUMS
    fi
)
sh install.sh
sh install.sh
installed=$REXIPE_INSTALL_DIR/rexipe
[ "$("$installed" --version)" = "rexipe $2" ]
if REXIPE_VERSION=v0.0.0-invalid sh install.sh; then exit 1; fi
chmod u+w "$REXIPE_DIST_DIR/$asset"
printf 'corrupt' >> "$REXIPE_DIST_DIR/$asset"
if sh install.sh; then exit 1; fi
cmp "$1" "$installed"
