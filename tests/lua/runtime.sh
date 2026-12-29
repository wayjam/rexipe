#!/bin/sh
set -eu

bin=${1:?usage: sh tests/lua/runtime.sh /path/to/rexipe [rex|lua]}
mode=${2:-rex}
case "$mode" in
  rex|lua) ;;
  *) echo "unsupported mode: $mode (expected rex or lua)" >&2; exit 2 ;;
esac

sandbox=$(mktemp -d)
trap 'rm -rf "$sandbox"' EXIT

export XDG_CONFIG_HOME="$sandbox/xdg-config"
export XDG_DATA_HOME="$sandbox/xdg-data"
export REX_CONFIG="$sandbox/rex-init.lua"

mkdir -p "$sandbox/plugins" "$sandbox/hooks" "$sandbox/cases"

# Run a Lua test script either via `rex config check <script>` or `lua <script>`.
run_script() {
  script=$1
  if [ "$mode" = "rex" ]; then
    rex --autostart=false config check "$script" >/dev/null
  else
    lua "$script"
  fi
}

# Run a Lua test script expecting a non-zero exit (e.g. strict mode failure).
run_script_expect_fail() {
  script=$1
  if [ "$mode" = "rex" ]; then
    if rex --autostart=false config check "$script" >/dev/null 2>&1; then
      echo "expected rex config check to fail for $script" >&2
      exit 1
    fi
  else
    if lua "$script" >/dev/null 2>&1; then
      echo "expected lua to fail for $script" >&2
      exit 1
    fi
  fi
}

# Sync a case's plugins.toml into an isolated data_dir without touching user config or running rex reload.
sync_case() {
  name=$1
  case_dir="$sandbox/cases/$name"
  mkdir -p "$case_dir/data"
  "$bin" \
    --config "$case_dir/plugins.toml" \
    --lockfile "$case_dir/plugins.lock" \
    --data-dir "$case_dir/data" \
    sync --no-reload >/dev/null
}

fixtures=$(CDPATH='' cd -- "$(dirname -- "$0")/fixtures" && pwd)
cp -R "$fixtures/." "$sandbox/"

# === Case 1: Diamond single setup, nested modules, raw init pair, config hook, missing optional, disabled state ===
mkdir -p "$sandbox/cases/diamond-missing-opt"
cat > "$sandbox/cases/diamond-missing-opt/plugins.toml" <<EOF
schema = 1

[settings]
auto_reload = false
ui_actions = false
strict = false

[plugins.lib-core]
source = "path:$sandbox/plugins/lib-core"
adapter = "native"
opts = { tag = "v1" }

[plugins.branch-left]
source = "path:$sandbox/plugins/branch-left"
adapter = "native"

[plugins.branch-right]
source = "path:$sandbox/plugins/branch-right"
adapter = "native"

[plugins.app-top]
source = "path:$sandbox/plugins/app-top"
adapter = "native"
config = "$sandbox/hooks/app_top_hook.lua"
opts = { note = "configured" }

[plugins.raw-one]
source = "path:$sandbox/plugins/raw-one"
adapter = "lua-file"
entry = "init.lua"
opts = { label = "alpha" }

[plugins.raw-two]
source = "path:$sandbox/plugins/raw-two"
adapter = "lua-file"
entry = "init.lua"
opts = { label = "beta" }

[plugins.disabled-one]
source = "path:$sandbox/plugins/opt-extra"
adapter = "native"
enabled = false
EOF
sync_case diamond-missing-opt

cat > "$sandbox/cases/diamond-missing-opt/test.lua" <<EOF
local pm = dofile("$sandbox/cases/diamond-missing-opt/data/loader.lua")
local ok = pm.load("$sandbox/cases/diamond-missing-opt/data/manifest.lua")
assert(ok == true, "expected clean load to return true")

local rp = require("rexipe")
assert(rp.api_version == 1)
assert(_G.__rt_core_setups == 1, "diamond dependency must run setup once")

-- Diamond + nested submodule + missing optional
local top = rp.require("app-top")
assert(top.summary == "[1:v1:left]|v1:no-extra", "unexpected summary: " .. tostring(top.summary))
assert(top.hook_ran == "configured:app-top", "config hook did not run")
assert(rp.require("branch-right").had_extra == false)
assert(rp.has("opt-extra") == false)
assert(rp.get("opt-extra") == nil)
assert(rp.status("opt-extra") == nil)

-- Disabled plugin visible via registry
assert(rp.has("disabled-one") == true)
assert(rp.is_loaded("disabled-one") == false)
assert(rp.status("disabled-one") == "disabled")
assert(rp.get("disabled-one") == nil)

-- Raw init.lua pair isolated and addressable by plugin id
local r1 = rp.require("raw-one")
local r2 = rp.require("raw-two")
assert(r1 ~= r2 and r1.kind == "raw-one" and r1.label == "alpha")
assert(r2.kind == "raw-two" and r2.label == "beta")
assert(package.loaded["init"] == nil, "raw init pair must not pollute package.loaded['init']")

-- Info snapshot and list()
local info = rp.info("branch-right")
assert(info.id == "branch-right")
assert(info.state == "loaded")
assert(info.error == nil)
assert(info.version == "0.3.0")
assert(info.entry == "branch_right")
assert(info.plugin_dir == "$sandbox/plugins/branch-right")
assert(#info.dependencies == 1 and info.dependencies[1] == "lib-core")
assert(#info.optional == 1 and info.optional[1] == "opt-extra")
info.dependencies[1] = "mutated"
assert(rp.info("branch-right").dependencies[1] == "lib-core", "info() must return a snapshot")

local items = rp.list()
assert(#items == 7, "expected 6 loaded + 1 disabled in list(), got " .. tostring(#items))
EOF
run_script "$sandbox/cases/diamond-missing-opt/test.lua"

# === Case 2: Present optional dependency ordered before consumer ===
mkdir -p "$sandbox/cases/present-opt"
cat > "$sandbox/cases/present-opt/plugins.toml" <<EOF
schema = 1

[settings]
auto_reload = false
ui_actions = false
strict = false

[plugins.lib-core]
source = "path:$sandbox/plugins/lib-core"
adapter = "native"
opts = { tag = "v2" }

[plugins.opt-extra]
source = "path:$sandbox/plugins/opt-extra"
adapter = "native"

[plugins.branch-right]
source = "path:$sandbox/plugins/branch-right"
adapter = "native"
EOF
sync_case present-opt

cat > "$sandbox/cases/present-opt/test.lua" <<EOF
local pm = dofile("$sandbox/cases/present-opt/data/loader.lua")
assert(pm.load("$sandbox/cases/present-opt/data/manifest.lua") == true)
local rp = require("rexipe")
assert(rp.is_loaded("opt-extra") == true)
local br = rp.require("branch-right")
assert(br.had_extra == true, "present optional must load before consumer")
assert(br.value == "v2:with-extra", "unexpected value: " .. tostring(br.value))
EOF
run_script "$sandbox/cases/present-opt/test.lua"

# === Case 3: Failed setup + blocked required + graceful optional (non-strict) ===
mkdir -p "$sandbox/cases/failure-nonstrict"
cat > "$sandbox/cases/failure-nonstrict/plugins.toml" <<EOF
schema = 1

[settings]
auto_reload = false
ui_actions = false
strict = false

[plugins.bad-dep]
source = "path:$sandbox/plugins/bad-dep"
adapter = "native"

[plugins.req-consumer]
source = "path:$sandbox/plugins/req-consumer"
adapter = "native"

[plugins.opt-consumer]
source = "path:$sandbox/plugins/opt-consumer"
adapter = "native"
EOF
sync_case failure-nonstrict

cat > "$sandbox/cases/failure-nonstrict/test.lua" <<EOF
local pm = dofile("$sandbox/cases/failure-nonstrict/data/loader.lua")
local ok = pm.load("$sandbox/cases/failure-nonstrict/data/manifest.lua")
assert(ok == false, "non-strict load must return false when any plugin fails")

local rp = require("rexipe")

local bad_state, bad_err = rp.status("bad-dep")
assert(bad_state == "failed", "expected bad-dep failed, got " .. tostring(bad_state))
assert(type(bad_err) == "string" and bad_err:find("boom%-in%-setup") ~= nil)
assert(rp.is_loaded("bad-dep") == false)
assert(rp.get("bad-dep") == nil)
assert(not pcall(rp.require, "bad-dep"), "rexipe.require on failed plugin must error")

local req_state, req_err = rp.status("req-consumer")
assert(req_state == "blocked", "expected req-consumer blocked, got " .. tostring(req_state))
assert(type(req_err) == "string" and req_err:find("bad%-dep") ~= nil)
assert(_G.__rt_req_consumer_ran == nil, "blocked required consumer must not run setup")
assert(rp.get("req-consumer") == nil)

assert(rp.is_loaded("opt-consumer") == true, "optional consumer must load gracefully")
local opt = rp.require("opt-consumer")
assert(opt.fallback == true and opt.dep_state == "failed" and opt.dep_mod == nil)
EOF
run_script "$sandbox/cases/failure-nonstrict/test.lua"

# === Case 4: Reload clears submodules and invokes teardown in reverse order ===
cat > "$sandbox/cases/diamond-missing-opt/reload.lua" <<EOF
local pm = dofile("$sandbox/cases/diamond-missing-opt/data/loader.lua")
assert(pm.load("$sandbox/cases/diamond-missing-opt/data/manifest.lua") == true)
local fmt1 = require("lib_core.fmt")
assert(fmt1.wrap("a") == "[1:a]")
fmt1.rev = 99
assert(require("lib_core.fmt").wrap("a") == "[99:a]")

-- Reload via a fresh dofile(loader.lua), mirroring Rex config reload.
_G.__rt_teardowns = {}
local pm2 = dofile("$sandbox/cases/diamond-missing-opt/data/loader.lua")
assert(pm2.load("$sandbox/cases/diamond-missing-opt/data/manifest.lua") == true)

-- Teardown must run before reload in reverse load order (app-top before lib-core).
local seen = {}
for idx, id in ipairs(_G.__rt_teardowns) do
  seen[id] = idx
end
assert(seen["app-top"] and seen["branch-left"] and seen["branch-right"] and seen["lib-core"])
assert(seen["app-top"] < seen["branch-left"] and seen["app-top"] < seen["branch-right"])
assert(seen["branch-left"] < seen["lib-core"] and seen["branch-right"] < seen["lib-core"])

-- Reload must drop cached nested submodules so fresh module state loads cleanly.
local fmt2 = require("lib_core.fmt")
assert(fmt2 ~= fmt1, "reload must clear cached submodule from package.loaded")
assert(fmt2.wrap("b") == "[1:b]", "reloaded submodule must have fresh state")
assert(require("rexipe").require("app-top").summary == "[1:v1:left]|v1:no-extra")

-- Explicit teardown clears registry, module cache, package.path additions, and package.loaded.rexipe
local rp = require("rexipe")
local lib_path = "$sandbox/plugins/lib-core/src/?.lua"
assert(package.path:find(lib_path, 1, true) ~= nil, "expected plugin path in package.path while loaded")
pm2.teardown()
assert(package.loaded["rexipe"] == nil, "teardown must clear package.loaded.rexipe")
assert(package.loaded["lib_core"] == nil and package.loaded["lib_core.fmt"] == nil)
assert(package.path:find(lib_path, 1, true) == nil, "teardown must remove added package.path entries")
assert(rp.has("lib-core") == false and #rp.list() == 0, "teardown must clear registry")
EOF
run_script "$sandbox/cases/diamond-missing-opt/reload.lua"

# === Case 5: Strict failure throws (both settings.strict and load_opts.strict) ===
mkdir -p "$sandbox/cases/failure-strict"
cat > "$sandbox/cases/failure-strict/plugins.toml" <<EOF
schema = 1

[settings]
auto_reload = false
ui_actions = false
strict = true

[plugins.bad-dep]
source = "path:$sandbox/plugins/bad-dep"
adapter = "native"
EOF
sync_case failure-strict

cat > "$sandbox/cases/failure-strict/test_strict_manifest.lua" <<EOF
local pm = dofile("$sandbox/cases/failure-strict/data/loader.lua")
pm.load("$sandbox/cases/failure-strict/data/manifest.lua")
EOF
run_script_expect_fail "$sandbox/cases/failure-strict/test_strict_manifest.lua"

cat > "$sandbox/cases/failure-strict/test_strict_opt.lua" <<EOF
local pm = dofile("$sandbox/cases/failure-nonstrict/data/loader.lua")
pm.load("$sandbox/cases/failure-nonstrict/data/manifest.lua", { strict = true })
EOF
run_script_expect_fail "$sandbox/cases/failure-strict/test_strict_opt.lua"

# === Case 6: Collision of identical native module names rejected before setup ===
mkdir -p "$sandbox/cases/collision"
cat > "$sandbox/cases/collision/plugins.toml" <<EOF
schema = 1

[settings]
auto_reload = false
ui_actions = false
strict = false

[plugins.collide-a]
source = "path:$sandbox/plugins/collide-a"
adapter = "native"

[plugins.collide-b]
source = "path:$sandbox/plugins/collide-b"
adapter = "native"
EOF
sync_case collision

cat > "$sandbox/cases/collision/test_nonstrict.lua" <<EOF
local pm = dofile("$sandbox/cases/collision/data/loader.lua")
local ok = pm.load("$sandbox/cases/collision/data/manifest.lua")
assert(ok == false, "collision must fail non-strict load")
assert(_G.__rt_collision_setup_ran == nil, "collision must be rejected before any plugin setup runs")
assert(package.loaded["rexipe"] == nil, "failed registration must not leave rexipe loaded")
EOF
run_script "$sandbox/cases/collision/test_nonstrict.lua"

cat > "$sandbox/cases/collision/test_strict.lua" <<EOF
local pm = dofile("$sandbox/cases/collision/data/loader.lua")
pm.load("$sandbox/cases/collision/data/manifest.lua", { strict = true })
EOF
run_script_expect_fail "$sandbox/cases/collision/test_strict.lua"

# === Case 6b: Amber runtime compatibility (single-file rex/<main>.lua, subdir, ctx fields, action registration) ===
mkdir -p "$sandbox/amber-mono/panes/single/rex"
cat > "$sandbox/amber-mono/panes/single/rex/single_tool.lua" <<'EOF'
local M = {}

function M.setup(opts, ctx)
  M.seen_opts = opts
  M.seen_ctx = ctx
  if type(rex) == "table" and type(rex.action) == "function" then
    rex.action({
      name = "amber_single_ping",
      title = "Amber Single: Ping",
      run = function()
        return { msg = opts.greeting or "hi", commit = ctx.commit }
      end,
    })
  end
end

return M
EOF
git -C "$sandbox/amber-mono" init -q -b main
git -C "$sandbox/amber-mono" config user.name "Test"
git -C "$sandbox/amber-mono" config user.email "test@example.com"
git -C "$sandbox/amber-mono" add .
git -C "$sandbox/amber-mono" commit -q -m "initial amber mono"
AMBER_TAG_COMMIT=$(git -C "$sandbox/amber-mono" rev-parse HEAD)
git -C "$sandbox/amber-mono" tag release
git -C "$sandbox/amber-mono" checkout -q -b release
cat > "$sandbox/amber-mono/panes/single/rex/single_tool.lua" <<'EOF'
local M = {}
function M.setup(opts, ctx)
  M.branch_only = true
  M.seen_opts = opts
  M.seen_ctx = ctx
end
return M
EOF
git -C "$sandbox/amber-mono" add .
git -C "$sandbox/amber-mono" commit -q -m "branch release"
git -C "$sandbox/amber-mono" checkout -q main

mkdir -p "$sandbox/plugins/amber-local/rex"
cat > "$sandbox/plugins/amber-local/rex/local_only.lua" <<'EOF'
local M = {}
function M.setup(opts, ctx)
  M.opts = opts
  M.ctx = ctx
end
return M
EOF

mkdir -p "$sandbox/cases/amber-compat"
cat > "$sandbox/cases/amber-compat/plugins.toml" <<EOF
schema = 1

[settings]
auto_reload = false
ui_actions = false
strict = true

[plugins.single-tool]
source = "git:$sandbox/amber-mono@panes/single"
version = "$AMBER_TAG_COMMIT"
adapter = "lua-module"
main = "single_tool"
opts = { greeting = "hello-amber" }

[plugins.amber-local]
source = "path:$sandbox/plugins/amber-local"
adapter = "lua-module"
main = "local_only"
opts = { flag = true }
EOF
sync_case amber-compat

cat > "$sandbox/cases/amber-compat/test.lua" <<EOF
local pm = dofile("$sandbox/cases/amber-compat/data/loader.lua")
assert(pm.load("$sandbox/cases/amber-compat/data/manifest.lua", { strict = true }) == true)
local rp = require("rexipe")

local single = rp.require("single-tool")
assert(single.branch_only == nil, "exact commit migration must resolve tag commit, not branch commit")
assert(single.seen_opts.greeting == "hello-amber")
assert(single.seen_ctx.name == "single-tool")
assert(single.seen_ctx.dir == "$sandbox/cases/amber-compat/data/store/single-tool")
assert(single.seen_ctx.module_dir == "$sandbox/cases/amber-compat/data/store/single-tool/panes/single")
assert(single.seen_ctx.plugin_dir == single.seen_ctx.module_dir)
assert(single.seen_ctx.commit == "$AMBER_TAG_COMMIT")
assert(single.seen_ctx.data_dir == "$sandbox/cases/amber-compat/data/data/single-tool")

local loc = rp.require("amber-local")
assert(loc.opts.flag == true)
assert(loc.ctx.name == "amber-local")
assert(loc.ctx.dir == "$sandbox/plugins/amber-local")
assert(loc.ctx.module_dir == "$sandbox/plugins/amber-local")
assert(loc.ctx.commit == nil, "local path plugin must have ctx.commit == nil")

pm.teardown()
assert(package.loaded["single_tool"] == nil)
assert(package.loaded["local_only"] == nil)
EOF
run_script "$sandbox/cases/amber-compat/test.lua"

# === Case 7: Rex key ownership across setup, failure and teardown ===
if [ "$mode" = rex ]; then
  keys="$sandbox/cases/keys"
  mkdir -p "$keys"
  cat > "$keys/manifest.lua" <<EOF
return { plugins = {
  { id = "first", adapter = "lua-file", entry = "init.lua", plugin_dir = "$keys" },
  { id = "second", adapter = "script", config_file = "$keys/hook.lua" },
  { id = "broken", adapter = "lua-file", entry = "init.lua", plugin_dir = "$keys" },
} }
EOF
  cat > "$keys/init.lua" <<'EOF'
local ctx = ...
rex.bind("alt+ctrl+g", "pane.zoom")
return {
  setup = function()
    if ctx.id == "broken" then
      rex.bind("ctrl+alt+b", "pane.zoom")
      error("setup failed")
    end
    ctx.rex.bind("resize/alt+ctrl+g", "pane.zoom")
    rex.bind("ctrl+alt+h", function() end)
    rex.bind("ctrl+alt+j", "pane.zoom")
  end,
  teardown = function()
    rex.unbind("ctrl+alt+g")
    rex.unbind(rex.bindings{ key = "ctrl+alt+g" }[1])
    rex.unbind{ mode = "resize" }
    if ctx.id == "broken" then error("teardown failed") end
    _G.removed = rex.unbind("alt+ctrl+h")
  end,
}
EOF
  cat > "$keys/hook.lua" <<'EOF'
rex.unbind("ctrl+alt+g")
rex.bind("resize/ctrl+alt+g", "pane.balance")
rex.bind("alt+ctrl+h", "pane.balance")
rex.bind("ctrl+alt+k", "pane.balance")
EOF
  cat > "$keys/check.lua" <<EOF
local pm = dofile("$sandbox/cases/collision/data/loader.lua")
local bind, unbind = rex.bind, rex.unbind
rex.bind("ctrl+alt+g", "pane.balance")
rex.bind("resize/left", "pane.zoom")
local ok, err = pcall(pm.load, "$keys/manifest.lua", { strict = true })
assert(not ok and tostring(err):find("setup failed", 1, true), tostring(err))
assert(rex.bind == bind and rex.unbind == unbind)
local rp = require("rexipe")
assert(rp.is_loaded("first") and rp.is_loaded("second") and rp.status("broken") == "failed")
local conflicts = rp.info("first").binding_conflicts
assert(#conflicts == 1 and conflicts[1].key == "alt+ctrl+g")
assert(conflicts[1].existing_key == "ctrl+alt+g" and conflicts[1].mode == nil)
assert(conflicts[1].action == "pane.balance" and conflicts[1].source and conflicts[1].owner == nil)
conflicts[1].key = "edited"
assert(rp.info("first").binding_conflicts[1].key == "alt+ctrl+g")
local second = rp.info("second").binding_conflicts
assert(#second == 2 and second[1].mode == "resize" and second[1].owner == "first")
assert(second[2].owner == "first" and second[2].action == nil)
assert(#rp.info("broken").binding_conflicts == 1)
assert(#rex.bindings{ key = "ctrl+alt+b" } == 0)
assert(#rex.bindings{ key = "ctrl+alt+g" } == 2)
assert(rex.bindings{ key = "ctrl+alt+g", mode = "resize" }[1].action == "pane.zoom")
assert(rex.bindings{ key = "ctrl+alt+k" }[1].action == "pane.balance")
rex.unbind("ctrl+alt+j")
rex.bind("ctrl+alt+j", "pane.zoom")
pm.teardown()
assert(rex.bind == bind and rex.unbind == unbind and _G.removed == 1)
assert(#rex.bindings{ key = "ctrl+alt+k" } == 0)
assert(#rex.bindings{ key = "ctrl+alt+j" } == 1)
assert(#rex.bindings{ mode = "resize" } == 1 and rex.bindings{ mode = "resize" }[1].key == "left")
local kept = rex.bindings{ key = "ctrl+alt+g" }
assert(#kept == 1 and kept[1].action == "pane.balance" and kept[1].mode == nil)
EOF
  run_script "$keys/check.lua"
fi

# === Case 8: Runtime observability (load_phase, load_ms, timing_source, attributable actions) ===
obs="$sandbox/cases/observability"
mkdir -p "$obs/slow" "$obs/fast" "$obs/fail_setup" "$obs/fail_require" "$obs/third_party"
cat > "$obs/slow/init.lua" <<'EOF'
return {
  setup = function()
    local acc = 0
    for i = 1, 200000 do acc = acc + i end
    if type(rex) == "table" and (type(rex.exec) == "table" or type(rex.exec) == "function") then
      rex.exec{ "/bin/sleep", "0.04" }
    end
    if type(rex) == "table" and type(rex.action) == "function" then
      rex.action{ name = "obs_slow_one", title = "Slow One", run = function() end }
      rex.action{ name = "obs_slow_one", title = "Slow One Dup", run = function() end }
      rex.action{ name = "obs_slow_two", title = "Slow Two", run = function() end }
    end
    return acc
  end,
}
EOF
cat > "$obs/fast/init.lua" <<'EOF'
return {
  setup = function()
    if type(rex) == "table" and type(rex.action) == "function" then
      rex.action{ name = "obs_fast_action", title = "Fast", run = function() end }
    end
  end,
}
EOF
cat > "$obs/fail_setup/init.lua" <<'EOF'
return {
  setup = function()
    if type(rex) == "table" and type(rex.action) == "function" then
      rex.action{ name = "obs_before_boom", title = "Before Boom", run = function() end }
    end
    error("obs-setup-boom")
  end,
}
EOF
cat > "$obs/fail_require/init.lua" <<'EOF'
error("obs-require-boom")
EOF
cat > "$obs/third_party/init.lua" <<'EOF'
return {
  setup = function()
    if type(rex) == "table" and type(rex.action) == "function" then
      local prev = rex.action
      local custom = function(spec, ...)
        _G.__obs_custom_calls = (_G.__obs_custom_calls or 0) + 1
        return prev(spec, ...)
      end
      _G.__obs_custom_wrapper = custom
      rex.action = custom
      rex.action{ name = "obs_via_custom", title = "Via Custom", run = function() end }
    end
  end,
}
EOF
cat > "$obs/manifest.lua" <<EOF
return {
  inactive = { disabled_plug = "disabled", pending_plug = "pending_build" },
  plugins = {
    { id = "slow", adapter = "lua-file", entry = "init.lua", plugin_dir = "$obs/slow" },
    { id = "fast", adapter = "lua-file", entry = "init.lua", plugin_dir = "$obs/fast" },
    { id = "fail-setup", adapter = "lua-file", entry = "init.lua", plugin_dir = "$obs/fail_setup" },
    { id = "fail-require", adapter = "lua-file", entry = "init.lua", plugin_dir = "$obs/fail_require" },
    { id = "blocked-dep", adapter = "lua-file", entry = "init.lua", plugin_dir = "$obs/fast", dependencies = { "fail-setup" } },
    { id = "third-party", adapter = "lua-file", entry = "init.lua", plugin_dir = "$obs/third_party" },
  },
}
EOF
cat > "$obs/check.lua" <<EOF
local pm = dofile("$sandbox/cases/diamond-missing-opt/data/loader.lua")
local orig_action = type(rex) == "table" and rex.action or nil
local ok = pm.load("$obs/manifest.lua")
assert(ok == false, "manifest with failing plugins must return false in non-strict mode")
local rp = require("rexipe")

local slow = rp.info("slow")
local fast = rp.info("fast")
assert(slow.state == "loaded" and slow.load_phase == "loaded")
assert(fast.state == "loaded" and fast.load_phase == "loaded")
assert(type(slow.load_ms) == "number" and slow.load_ms >= 0)
assert(type(fast.load_ms) == "number" and fast.load_ms >= 0)

if "$mode" == "rex" then
  assert(slow.timing_source == "rex_monotonic", "expected rex_monotonic, got " .. tostring(slow.timing_source))
  assert(slow.load_ms >= 25, "expected slow setup >= 25ms, got " .. tostring(slow.load_ms))
  assert(slow.load_ms > fast.load_ms, "slow setup must exceed fast setup")
  assert(#slow.actions == 2 and slow.actions[1] == "obs_slow_one" and slow.actions[2] == "obs_slow_two")
  assert(#fast.actions == 1 and fast.actions[1] == "obs_fast_action")
  -- Mutating returned snapshot must not mutate loader state
  slow.actions[1] = "mutated"
  assert(rp.info("slow").actions[1] == "obs_slow_one")
  -- Third-party wrapper installed during setup must be preserved, not clobbered
  assert(rex.action == _G.__obs_custom_wrapper, "third-party rex.action wrapper must survive loader restore")
  assert(_G.__obs_custom_calls == 1)
  local tp = rp.info("third-party")
  assert(#tp.actions == 1 and tp.actions[1] == "obs_via_custom")
  -- Calling the surviving third-party wrapper after load must not attribute to third-party
  rex.action{ name = "obs_post_load", title = "Post Load", run = function() end }
  assert(#rp.info("third-party").actions == 1, "post-load call through third-party wrapper must not attribute to plugin")
  -- Restore original rex.action before post-load checks
  rex.action = orig_action
else
  assert(slow.timing_source == "lua_cpu", "expected lua_cpu outside Rex, got " .. tostring(slow.timing_source))
  assert(#slow.actions == 0)
end

local fail_setup = rp.info("fail-setup")
assert(fail_setup.state == "failed" and fail_setup.load_phase == "setup")
assert(type(fail_setup.load_ms) == "number")

local fail_req = rp.info("fail-require")
assert(fail_req.state == "failed" and fail_req.load_phase == "require")
assert(type(fail_req.load_ms) == "number")

local blocked = rp.info("blocked-dep")
assert(blocked.state == "blocked" and blocked.load_phase == "blocked")
assert(blocked.load_ms == nil and blocked.timing_source == nil and #blocked.actions == 0)

local inactive = rp.info("disabled_plug")
assert(inactive.state == "disabled" and inactive.load_phase == "disabled")
assert(inactive.load_ms == nil and inactive.timing_source == nil and #inactive.actions == 0)

-- Verify wrapper does not survive a failing setup when no third-party wrapper replaced it
if "$mode" == "rex" then
  local fail_only = "$obs/fail_only_manifest.lua"
  local f = assert(io.open(fail_only, "w"))
  f:write('return { plugins = { { id = "fail-setup", adapter = "lua-file", entry = "init.lua", plugin_dir = "$obs/fail_setup" } } }\n')
  f:close()
  local before = rex.action
  local ok2 = pm.load(fail_only)
  assert(ok2 == false)
  assert(rex.action == before, "rex.action wrapper must be restored after failing setup")
end

pm.teardown()
EOF
run_script "$obs/check.lua"
printf 'PASS Lua loader (%s mode)\n' "$mode"
