#!/bin/sh
set -eu

bin=${1:?usage: sh tests/release/installer.sh /path/to/rexipe VERSION TARGET}
version=$2
target=$3
case $bin in
    /*) ;;
    *) bin="$PWD/$bin" ;;
esac
[ -x "$bin" ] || { printf 'rexipe executable not found or not executable: %s\n' "$bin" >&2; exit 1; }

script_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
repo_root=$(CDPATH='' cd -- "$script_dir/../.." && pwd)
installer=$repo_root/install.sh

sandbox=$(mktemp -d)
trap 'rm -rf "$sandbox"' EXIT

dist=$sandbox/dist
asset=rexipe-$target
mkdir -p "$dist"
cp "$bin" "$dist/$asset"

hash_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

write_sums() {
    hash=$(hash_file "$dist/$asset")
    printf '%s  %s\n' "$hash" "$asset" > "$dist/SHA256SUMS"
}

write_sums

dest="$sandbox/bin with spaces"
out=$(REXIPE_INSTALL_DIR="$dest" REXIPE_DIST_DIR="$dist" REXIPE_VERSION="v$version" sh "$installer")
printf '%s\n' "$out" | grep -F "Installed rexipe $version" >/dev/null
printf '%s\n' "$out" | grep -F "Add " >/dev/null
installed=$dest/rexipe
[ "$("$installed" --version)" = "rexipe $version" ]
cmp "$bin" "$installed"

# Re-running the installer replaces the same file without changing the result.
REXIPE_INSTALL_DIR="$dest" REXIPE_DIST_DIR="$dist" REXIPE_VERSION="v$version" sh "$installer" >/dev/null
[ "$("$installed" --version)" = "rexipe $version" ]
cmp "$bin" "$installed"

# Piped execution must parse the whole script before running main.
piped_dest="$sandbox/piped"
REXIPE_INSTALL_DIR="$piped_dest" REXIPE_DIST_DIR="$dist" REXIPE_VERSION="v$version" sh -s < "$installer" >/dev/null
[ "$("$piped_dest/rexipe" --version)" = "rexipe $version" ]

# A mismatched version must not replace a working installation.
if REXIPE_INSTALL_DIR="$dest" REXIPE_DIST_DIR="$dist" REXIPE_VERSION=v0.0.0-invalid sh "$installer" >/dev/null 2>&1; then
    exit 1
fi
cmp "$bin" "$installed"

# A corrupt binary must not replace a working installation.
chmod u+w "$dist/$asset"
printf 'corrupt' >> "$dist/$asset"
if REXIPE_INSTALL_DIR="$dest" REXIPE_DIST_DIR="$dist" REXIPE_VERSION="v$version" sh "$installer" >/dev/null 2>&1; then
    exit 1
fi
cmp "$bin" "$installed"
cp "$bin" "$dist/$asset"

# A missing checksum entry is an error, not an empty-string comparison.
cp "$dist/SHA256SUMS" "$sandbox/SHA256SUMS.good"
printf '0000000000000000000000000000000000000000000000000000000000000000  other\n' > "$dist/SHA256SUMS"
if REXIPE_INSTALL_DIR="$sandbox/missing-sum" REXIPE_DIST_DIR="$dist" REXIPE_VERSION="v$version" sh "$installer" >/dev/null 2>&1; then
    exit 1
fi
cp "$sandbox/SHA256SUMS.good" "$dist/SHA256SUMS"

# A missing distribution asset is an error.
mv "$dist/$asset" "$sandbox/$asset"
if REXIPE_INSTALL_DIR="$sandbox/missing-asset" REXIPE_DIST_DIR="$dist" REXIPE_VERSION="v$version" sh "$installer" >/dev/null 2>&1; then
    exit 1
fi
mv "$sandbox/$asset" "$dist/$asset"

# Version strings must be tags even for offline installs.
if REXIPE_INSTALL_DIR="$sandbox/bad-version" REXIPE_DIST_DIR="$dist" REXIPE_VERSION=0.1.0 sh "$installer" >/dev/null 2>&1; then
    exit 1
fi

# Exercise the online branch with a local curl stand-in.
fakebin=$sandbox/fakebin
mkdir -p "$fakebin"
cat > "$fakebin/curl" <<'EOF'
#!/bin/sh
set -eu
out=
url=
while [ "$#" -gt 0 ]; do
    case $1 in
        -o)
            out=$2
            shift 2
            ;;
        --proto|--proto-redir)
            shift 2
            ;;
        -fsSL)
            shift
            ;;
        http://*|https://*)
            url=$1
            shift
            ;;
        *)
            shift
            ;;
    esac
done
[ -n "$out" ] || exit 2
[ -n "$url" ] || exit 2
name=${url##*/}
[ -f "$FAKE_CURL_DIST/$name" ] || exit 22
cp "$FAKE_CURL_DIST/$name" "$out"
printf '%s\n' "$url" >> "$FAKE_CURL_LOG"
EOF
chmod 755 "$fakebin/curl"
curl_log=$sandbox/curl.log
online_dest=$sandbox/online-bin
FAKE_CURL_DIST="$dist" FAKE_CURL_LOG="$curl_log" PATH="$fakebin:$PATH" \
    REXIPE_REPO=wayjam/rexipe REXIPE_VERSION="v$version" REXIPE_INSTALL_DIR="$online_dest" \
    REXIPE_DIST_DIR= sh "$installer" >/dev/null
[ "$("$online_dest/rexipe" --version)" = "rexipe $version" ]
grep -F "https://github.com/wayjam/rexipe/releases/download/v$version/$asset" "$curl_log" >/dev/null
grep -F "https://github.com/wayjam/rexipe/releases/download/v$version/SHA256SUMS" "$curl_log" >/dev/null

: > "$curl_log"
latest_dest=$sandbox/latest-bin
FAKE_CURL_DIST="$dist" FAKE_CURL_LOG="$curl_log" PATH="$fakebin:$PATH" \
    REXIPE_REPO=wayjam/rexipe REXIPE_VERSION=latest REXIPE_INSTALL_DIR="$latest_dest" \
    REXIPE_DIST_DIR= sh "$installer" >/dev/null
grep -F "https://github.com/wayjam/rexipe/releases/latest/download/$asset" "$curl_log" >/dev/null

# The installer must not write into a package-manager store.
if REXIPE_INSTALL_DIR=/nix/store/00000000000000000000000000000000-rexipe \
    REXIPE_DIST_DIR="$dist" REXIPE_VERSION="v$version" sh "$installer" >/dev/null 2>&1; then
    exit 1
fi

# Another unmanaged copy on PATH is a warning, not a refusal.
other_root=$sandbox/other
mkdir -p "$other_root/bin"
cat > "$other_root/bin/rexipe" <<EOF
#!/bin/sh
exec "$bin" "\$@"
EOF
chmod 755 "$other_root/bin/rexipe"
out=$(PATH="$other_root/bin:$PATH" REXIPE_INSTALL_DIR="$sandbox/other-dest" \
    REXIPE_DIST_DIR="$dist" REXIPE_VERSION="v$version" sh "$installer" 2>&1)
printf '%s\n' "$out" | grep -F "warning: another rexipe is on PATH" >/dev/null

# Online installation without curl fails with a clear error.
nocurl=$sandbox/nocurl
mkdir -p "$nocurl"
ln -s "$(command -v uname)" "$nocurl/uname"
if PATH="$nocurl" REXIPE_REPO=wayjam/rexipe REXIPE_VERSION="v$version" \
    REXIPE_INSTALL_DIR="$sandbox/nocurl-dest" REXIPE_DIST_DIR= /bin/sh "$installer" >/dev/null 2>&1; then
    exit 1
fi

printf 'installer checks passed for %s (%s, %s)\n' "$bin" "$version" "$target"
