#!/bin/sh
set -eu

repository=${REXIPE_REPO:-}
version=${REXIPE_VERSION:-latest}
dest=${REXIPE_INSTALL_DIR:-"$HOME/.local/bin"}

fail() {
    printf 'rexipe: %s\n' "$*" >&2
    exit 1
}

detect_platform() {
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
}

managed_target() {
    case $1 in
        /nix/store/*|/run/current-system/*|*/.nix-profile/*|/etc/profiles/per-user/*|/opt/homebrew/*|/usr/local/Cellar/*|*/Cellar/*|/home/linuxbrew/.linuxbrew/*)
            return 0
            ;;
    esac
    return 1
}

is_managed_path() {
    _path=$1
    if managed_target "$_path"; then
        return 0
    fi
    if [ -L "$_path" ]; then
        _link=$(readlink "$_path" 2>/dev/null || true)
        case $_link in
            /*) _target=$_link ;;
            ?*) _target=$(dirname "$_path")/$_link ;;
            *) return 1 ;;
        esac
        managed_target "$_target"
        return $?
    fi
    return 1
}

check_existing_install() {
    if managed_target "$dest"; then
        fail 'REXIPE_INSTALL_DIR cannot point into a package-manager store.'
    fi
    if [ -e "$dest/rexipe" ] || [ -L "$dest/rexipe" ]; then
        if is_managed_path "$dest/rexipe"; then
            fail "Refusing to overwrite managed installation at $dest/rexipe. Upgrade it with its package manager or choose another REXIPE_INSTALL_DIR."
        fi
    fi
    _existing=$(command -v rexipe 2>/dev/null || true)
    [ -n "$_existing" ] || return 0
    [ "$_existing" = "$dest/rexipe" ] && return 0
    if is_managed_path "$_existing"; then
        fail "rexipe is already managed at $_existing. Upgrade it with its package manager, or set REXIPE_INSTALL_DIR to a different directory."
    fi
    printf 'rexipe: warning: another rexipe is on PATH at %s; installing to %s.\n' "$_existing" "$dest" >&2
}

resolve_base() {
    if [ -z "${REXIPE_DIST_DIR:-}" ]; then
        [ -n "$repository" ] || fail 'Set REXIPE_REPO to the GitHub owner/repository or use the installer from a release.'
        command -v curl >/dev/null 2>&1 || fail 'curl is required for online installation. Set REXIPE_DIST_DIR for an offline install.'
        base=https://github.com/$repository/releases
        case $version in
            latest) base=$base/latest/download ;;
            *) base=$base/download/$version ;;
        esac
    fi
}

fetch() {
    _file=$1
    if [ -n "${REXIPE_DIST_DIR:-}" ]; then
        [ -f "$REXIPE_DIST_DIR/$_file" ] || fail "Missing $_file in REXIPE_DIST_DIR ($REXIPE_DIST_DIR)."
        cp "$REXIPE_DIST_DIR/$_file" "$tmp/$_file" || fail "Failed to copy $_file from $REXIPE_DIST_DIR."
    else
        curl --proto '=https' --proto-redir '=https' -fsSL "$base/$_file" -o "$tmp/$_file" || fail "Failed to download $_file from $base."
    fi
}

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum < "$1"
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 < "$1"
    else
        fail 'Need sha256sum or shasum to verify the download.'
    fi
}

print_path_hint() {
    case ":$PATH:" in
        *":$dest:"*) ;;
        *)
            printf '\nAdd %s to PATH:\n  export PATH="%s:$PATH"\n' "$dest" "$dest"
            ;;
    esac
}

main() {
    case $version in
        latest|v*) ;;
        *) fail 'Use a version tag such as v0.1.0.' ;;
    esac
    detect_platform
    resolve_base
    check_existing_install

    mkdir -p "$dest"
    [ ! -d "$dest/rexipe" ] || fail "$dest/rexipe is a directory"
    tmp=$(mktemp -d "$dest/.rexipe.XXXXXXXX")
    trap 'rm -rf "$tmp"' EXIT
    trap 'exit 1' HUP INT TERM

    printf 'Installing rexipe (%s)\n\n' "$version"
    printf '  Platform    %s\n' "$platform"
    printf '  Arch        %s\n' "$arch"
    printf '  Target      %s/rexipe\n\n' "$dest"

    printf 'Fetching SHA256SUMS...\n'
    fetch SHA256SUMS
    printf 'Downloading %s...\n' "$asset"
    fetch "$asset"

    expected=$(awk -v file="$asset" '$2 == file { print $1; exit }' "$tmp/SHA256SUMS")
    [ -n "$expected" ] || fail "No SHA-256 entry for $asset in SHA256SUMS."
    case $expected in
        *[!0-9a-fA-F]*|'') fail "Invalid SHA-256 entry for $asset." ;;
    esac
    [ ${#expected} -eq 64 ] || fail "Invalid SHA-256 entry for $asset."
    actual=$(sha256_file "$tmp/$asset")
    printf 'Verifying SHA-256...\n'
    [ "${actual%% *}" = "$expected" ] || fail "SHA-256 mismatch for $asset"

    chmod 755 "$tmp/$asset"
    if ! reported=$("$tmp/$asset" --version); then
        fail "Downloaded $asset failed to run."
    fi
    case $version in
        latest)
            case $reported in
                "rexipe "*) ;;
                *) fail "Unexpected version output: $reported" ;;
            esac
            ;;
        v*)
            [ "$reported" = "rexipe ${version#v}" ] || fail "Unexpected version: $reported (expected rexipe ${version#v})"
            ;;
    esac

    printf 'Installing...\n'
    mv -f "$tmp/$asset" "$dest/rexipe"
    printf '\nInstalled %s at %s/rexipe\n' "$reported" "$dest"
    print_path_hint
}

main "$@"
