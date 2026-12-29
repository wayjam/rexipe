#!/bin/sh
set -eu

bin=${1:?usage: sh tests/release/smoke.sh /path/to/rexipe [target]}
case "$bin" in
  /*) ;;
  *) bin="$PWD/$bin" ;;
esac
if [ ! -x "$bin" ]; then
  echo "rexipe executable not found or not executable: $bin" >&2
  exit 1
fi

target=${2:-}
if [ -z "$target" ]; then
  os=$(uname -s)
  arch=$(uname -m)
  case "$os-$arch" in
    Darwin-arm64) target=aarch64-apple-darwin ;;
    Darwin-x86_64) target=x86_64-apple-darwin ;;
    Linux-x86_64) target=x86_64-unknown-linux-musl ;;
    Linux-aarch64|Linux-arm64) target=aarch64-unknown-linux-musl ;;
    *) echo "warning: unknown platform $os-$arch, skipping installer test" >&2 ;;
  esac
fi

version=$("$bin" --version | cut -d' ' -f2)
test -n "$version"
"$bin" --help >/dev/null

sandbox=$(mktemp -d)
trap 'rm -rf "$sandbox"' EXIT

export XDG_CONFIG_HOME="$sandbox/config"
export XDG_DATA_HOME="$sandbox/data"

fixture="$sandbox/fixture-plugin"
mkdir -p "$fixture/src"
git -C "$fixture" init -q -b main
git -C "$fixture" config user.email test@example.com
git -C "$fixture" config user.name Test
cat > "$fixture/rexipe.toml" <<TOML
schema = 1
name = "fixture-plugin"
version = "0.1.0"
[lua]
entry = "src/init.lua"
init = "setup-options"
TOML
echo "return {}" > "$fixture/src/init.lua"
git -C "$fixture" add .
git -C "$fixture" commit -q -m init

"$bin" init >/dev/null
test -f "$sandbox/config/rex/plugins.toml"
test -f "$sandbox/config/rex/init.lua"

"$bin" add "git:$fixture" --no-reload >/dev/null
test -f "$sandbox/config/rex/plugins.lock"

"$bin" sync --locked --no-reload >/dev/null
"$bin" list | grep -F "fixture-plugin" >/dev/null

here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
if [ -n "$target" ] && [ -f "$here/installer.sh" ]; then
  sh "$here/installer.sh" "$bin" "$version" "$target"
fi

echo "smoke check passed for $bin ($version, target: ${target:-none})"
