#!/bin/sh
set -eu

script_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
repo_root=$(CDPATH='' cd -- "$script_dir/../.." && pwd)

if [ "$#" -gt 1 ]; then
	echo "usage: sh examples/runtime/demo.sh [path/to/rexipe]" >&2
	exit 2
fi

if [ "$#" -eq 1 ]; then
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

data_dir=$sandbox/data
lockfile=$sandbox/plugins.lock
init_lua=$sandbox/init.lua

(
	cd "$repo_root"
	"$rexipe_bin" \
		--config "$script_dir/plugins.toml" \
		--lockfile "$lockfile" \
		--data-dir "$data_dir" \
		sync --no-reload
)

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

REX_CONFIG="$init_lua" XDG_CONFIG_HOME="$sandbox/xdg" rex config check "$init_lua"
