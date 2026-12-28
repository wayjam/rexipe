#!/bin/sh
set -eu

script_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
repo_root=$(CDPATH='' cd -- "$script_dir/../.." && pwd)

if [ "$#" -gt 2 ] || { [ "$#" -eq 2 ] && [ "$2" != runtime ]; }; then
	echo "usage: sh tests/rex/examples.sh [path/to/rexipe] [runtime]" >&2
	exit 2
fi

if [ "$#" -ge 1 ]; then
	case "$1" in
		/*) rexipe_bin=$1 ;;
		*) rexipe_bin=$PWD/$1 ;;
	esac
elif [ -x "$repo_root/target/release/rexipe" ]; then
	rexipe_bin=$repo_root/target/release/rexipe
elif [ -x "$repo_root/target/debug/rexipe" ]; then
	rexipe_bin=$repo_root/target/debug/rexipe
else
	echo "missing compiled rexipe binary; pass its path or run cargo build first" >&2
	exit 1
fi

if [ ! -x "$rexipe_bin" ]; then
	echo "rexipe binary is not executable: $rexipe_bin" >&2
	exit 1
fi

if ! command -v rex >/dev/null 2>&1; then
	echo "rex binary not found in PATH" >&2
	exit 1
fi

sandbox=$(mktemp -d)
trap 'rm -rf "$sandbox"' EXIT

export XDG_CONFIG_HOME="$sandbox/config"
export XDG_DATA_HOME="$sandbox/xdg-data"

sync_example() {
	name=$1
	mkdir -p "$sandbox/$name"
	data_dir=$sandbox/$name/data
	init_lua=$sandbox/$name/init.lua
	"$rexipe_bin" \
		--config "$repo_root/examples/$name.toml" \
		--lockfile "$sandbox/$name/plugins.lock" \
		--data-dir "$data_dir" \
		sync --no-reload
}

check_example() {
	REX_CONFIG="$init_lua" rex --autostart=false config check "$init_lua"
	printf 'PASS example %s\n' "$name"
}

cd "$repo_root"
if [ "${2:-}" != runtime ]; then
	sync_example hello-rex
	cat >"$init_lua" <<EOF
local register = rex.action
local greeting
rex.action = function(action)
  if action.name == "hello_rex_greet" then greeting = action.run() end
  return register(action)
end
assert(dofile([[${data_dir}/loader.lua]]).load(nil, { strict = true }))
assert(require("rexipe").is_loaded("hello-rex"))
assert(greeting and greeting.message == "Welcome to Rex!")
EOF
	check_example
fi

sync_example runtime
cat >"$init_lua" <<EOF
local pm = dofile([[${data_dir}/loader.lua]])
assert(pm.load(nil, { strict = true }), "expected strict load to succeed")

local rexipe = require("rexipe")
assert(rexipe.api_version == 1, "expected api_version == 1")
assert(rexipe.has("rex-utils") and rexipe.is_loaded("rex-utils"), "rex-utils must be loaded")
assert(rexipe.has("rex-dashboard") and rexipe.is_loaded("rex-dashboard"), "rex-dashboard must be loaded")
assert(not rexipe.has("rex-notify"), "optional rex-notify must be absent")
assert(rexipe.status("rex-notify") == nil, "unknown plugin status must be nil")

local dashboard = rexipe.require("rex-dashboard")
assert(dashboard.last_message == "[dashboard:plain] [runtime] Hello, Rex!", "unexpected dashboard message: " .. tostring(dashboard.last_message))
assert(dashboard.utils_version == "0.1.0", "expected rex-utils version 0.1.0")
assert(#rexipe.list() == 2, "expected 2 runtime records")
EOF

check_example
