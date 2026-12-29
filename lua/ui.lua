-- rexipe thin Command Palette triggers (Custom UI layer)
-- Pure Lua 5.1 compatible.
-- Note: rex.ui.input must never be called inside pcall/xpcall.
-- Full interactive management UI belongs in the com.rexipe.manager Rex 1.1 Block.

local M = {}

local MANAGER_BLOCK_FLAVOR = "com.rexipe.manager"

local function trim(s)
  if type(s) ~= "string" then
    return ""
  end
  return (s:gsub("^%s+", ""):gsub("%s+$", ""))
end

local function log_warn(msg)
  if type(rex) == "table" and type(rex.log) == "function" then
    rex.log("warn", "[rexipe] " .. tostring(msg))
  end
end

local function build_argv(runtime, subargs)
  local argv = { runtime.rexipe_bin or "rexipe" }
  if type(runtime.config_path) == "string" and #runtime.config_path > 0 then
    table.insert(argv, "--config")
    table.insert(argv, runtime.config_path)
  end
  if type(runtime.lockfile_path) == "string" and #runtime.lockfile_path > 0 then
    table.insert(argv, "--lockfile")
    table.insert(argv, runtime.lockfile_path)
  end
  if type(runtime.data_dir) == "string" and #runtime.data_dir > 0 then
    table.insert(argv, "--data-dir")
    table.insert(argv, runtime.data_dir)
  end
  for _, arg in ipairs(subargs) do
    table.insert(argv, arg)
  end
  return argv
end

local function open_block_or_layer(layout, err_fallback, window_id)
  local res, err = rex.session.new_layer{
    window_id = window_id,
    layout = layout,
    bounds = { 0.1, 0.15, 0.8, 0.7 },
    focus = true,
  }
  if res == nil and not window_id then
    res, err = rex.session.new_window{ layout = layout }
  end
  if res == nil then
    error(err or err_fallback, 0)
  end
  return res
end

local function run_in_layer(runtime, subargs, manager, window_id)
  local env = { REXIPE_REX_BIN = runtime.rex_bin }
  if manager then env.REXIPE_FALLBACK_REX = runtime.rex_bin or "rex" end
  local layout = rex.layout.block{
    flavor = "com.superlogical.terminal.shell",
    options = {
      command = build_argv(runtime, subargs),
      shell = "none",
      exit = { on_completion = manager == true },
      env = next(env) and env or nil,
    },
  }
  return open_block_or_layer(layout, "failed to open terminal for rexipe", window_id)
end

local function open_manager_block(runtime, ctx)
  local window_id
  if ctx and ctx.block_id then
    local target = rex.call("session.describe_block", {
      session_id = ctx.session_id, block_id = ctx.block_id,
    })
    window_id = target and target.block and target.block.window_id
    if not window_id then error("The original Rex Block is unavailable. Reopen the Command Palette.", 0) end
  end
  if runtime.lua_blocks then
    local available, creators = pcall(rex.call, "block_creator.list", {})
    for _, creator in ipairs(available and creators and creators.creators or {}) do
      for _, item in ipairs(creator.flavors or {}) do
        if item.flavor == MANAGER_BLOCK_FLAVOR then
          local layout = rex.layout.block{ flavor = MANAGER_BLOCK_FLAVOR }
          local ok, res = pcall(open_block_or_layer, layout, "cannot open manager", window_id)
          if ok then return res end
          log_warn(res)
        end
      end
    end
  end
  return run_in_layer(runtime, { "manager" }, true, window_id)
end

local function prompt_input(spec)
  local value, reason, detail = rex.ui.input(spec)
  if value == nil then
    if reason and reason ~= "cancelled" then
      local suffix = detail and (": " .. tostring(detail)) or ""
      log_warn("input prompt ended (" .. tostring(reason) .. ")" .. suffix)
    end
    return nil
  end
  return trim(value)
end

local function run_sync(runtime)
  if runtime.config_readonly then
    return run_in_layer(runtime, { "sync", "--locked" })
  end
  return run_in_layer(runtime, { "sync" })
end

local function add_subargs(source, version, choice, plan_hash)
  local subargs = { "add" }
  if plan_hash then
    table.insert(subargs, "--yes")
    table.insert(subargs, "--expect-plan")
    table.insert(subargs, plan_hash)
  else
    table.insert(subargs, "--plan")
  end
  if version and #version > 0 then
    table.insert(subargs, "--version")
    table.insert(subargs, version)
  end
  for _, flag in ipairs({ "adapter", "recipe", "main", "entry", "init" }) do
    local value = choice and choice[flag]
    if type(value) == "string" and #value > 0 then
      table.insert(subargs, "--" .. flag)
      table.insert(subargs, value)
    end
  end
  table.insert(subargs, "--")
  table.insert(subargs, source)
  return subargs
end

local function probe_add(runtime, source, version, choice)
  local argv = build_argv(runtime, { "--json" })
  for _, arg in ipairs(add_subargs(source, version, choice, nil)) do
    table.insert(argv, arg)
  end
  local stdout, stderr, code = rex.exec(argv)
  if code ~= 0 then
    local detail = trim(tostring(stderr or stdout or "add plan failed"))
    error(detail ~= "" and detail or "add plan failed", 0)
  end
  local ok, plan = pcall(rex.json.decode, stdout or "")
  if not ok or type(plan) ~= "table" or type(plan.plan_hash) ~= "string" then
    error("add plan returned invalid JSON", 0)
  end
  return plan
end

local function plan_summary(plan)
  local lines = {
    "Plugin: " .. tostring(plan.id),
    "Source: " .. tostring(plan.source),
    "Revision: " .. tostring(plan.revision or "local"),
    "Adapter: " .. tostring(plan.adapter or "-"),
  }
  if plan.recipe then table.insert(lines, "Recipe: " .. plan.recipe) end
  if plan.main then table.insert(lines, "Main: " .. plan.main) end
  if plan.entry then table.insert(lines, "Entry: " .. plan.entry) end
  if plan.init then table.insert(lines, "Init: " .. plan.init) end
  table.insert(lines, "Selection: " .. tostring(plan.selection))
  for _, warning in ipairs(plan.warnings or {}) do
    table.insert(lines, "Warning: " .. tostring(warning))
  end
  table.insert(lines, "Plan: " .. tostring(plan.plan_hash))
  return table.concat(lines, "\n")
end

local function confirm_add(plan)
  if not plan.requires_confirmation then
    return true
  end
  local picked = rex.ui.pick{
    title = "Add " .. tostring(plan.id) .. "?",
    confirm = "Add",
    items = {
      { id = "no", title = "Do not add", subtitle = plan_summary(plan), detail = "default" },
      { id = "yes", title = "Add this plugin" },
    },
  }
  if type(picked) == "table" then
    picked = picked.id or picked[1]
  end
  return picked == "yes"
end

local function choose_alternative(plan)
  local items = {}
  for index, alt in ipairs(plan.alternatives or {}) do
    items[index] = {
      id = tostring(index),
      title = tostring(alt.adapter),
      subtitle = alt.entry or alt.main or "",
      detail = alt.reason or "",
    }
  end
  if #items == 0 then
    return nil
  end
  local picked = rex.ui.pick{
    title = "Choose how to load " .. tostring(plan.id),
    confirm = "Use",
    items = items,
  }
  if type(picked) == "table" then
    picked = picked.id or picked[1]
  end
  local index = tonumber(picked)
  local alt = index and plan.alternatives[index]
  if not alt then
    return nil
  end
  return {
    adapter = alt.adapter,
    main = alt.main,
    entry = alt.entry,
  }
end

local function run_add(runtime, args)
  local source = type(args) == "table" and trim(args.source) or ""
  if #source == 0 then
    source = prompt_input{
      title = "Install Rex Plugin",
      placeholder = "github:owner/repo, git:https://..., or path:./dir",
      confirm = "Next",
    }
    if source == nil or #source == 0 then
      return
    end
  end

  local version = type(args) == "table" and trim(args.version) or nil
  if version == nil then
    version = prompt_input{
      title = "Version Constraint (optional)",
      placeholder = "^1.0, main, or leave empty for default",
      confirm = "Next",
    }
    if version == nil then
      return
    end
  end

  local choice = {}
  if type(args) == "table" then
    for _, flag in ipairs({ "adapter", "recipe", "main", "entry", "init" }) do
      if type(args[flag]) == "string" and #trim(args[flag]) > 0 then
        choice[flag] = trim(args[flag])
      end
    end
  end

  local plan = probe_add(runtime, source, version, choice)
  if plan.selection == "ambiguous" then
    choice = choose_alternative(plan)
    if not choice then
      return
    end
    plan = probe_add(runtime, source, version, choice)
  end
  if plan.selection ~= "explicit" and plan.selection ~= "builtin" and plan.selection ~= "discovered" then
    error("Cannot add " .. source .. ": no loadable adapter", 0)
  end
  if not confirm_add(plan) then
    return
  end
  return run_in_layer(runtime, add_subargs(source, version, choice, plan.plan_hash))
end

local function run_update(runtime, args)
  local target_id = type(args) == "table" and trim(args.id) or ""
  if #target_id > 0 then
    return run_in_layer(runtime, { "update", target_id })
  end
  return run_in_layer(runtime, { "update" })
end

function M.register(runtime)
  if type(rex) ~= "table" or type(rex.action) ~= "function" then
    return false
  end
  if type(runtime) ~= "table" or runtime.ui_actions == false then
    return false
  end

  local readonly = runtime.config_readonly == true

  rex.action{
    name = "rexipe_open",
    title = "Plugins: Open Manager",
    description = "Open the plugin manager. Press q to close it.",
    category = "Plugins",
    keywords = "rexipe plugins manager block list",
    run = function(ctx)
      return open_manager_block(runtime, ctx)
    end,
  }

  rex.action{
    name = "rexipe_sync",
    title = readonly and "Plugins: Sync (Locked)" or "Plugins: Sync",
    description = "Synchronize declared Rex plugins and regenerate manifest.lua",
    category = "Plugins",
    keywords = "rexipe plugins sync locked",
    run = function()
      return run_sync(runtime)
    end,
  }

  rex.action{
    name = "rexipe_doctor",
    title = "Plugins: Doctor",
    description = "Inspect Rex plugin environment, dependency graph, and missing binaries",
    category = "Plugins",
    keywords = "rexipe plugins doctor check diagnostics",
    run = function()
      return run_in_layer(runtime, { "doctor" })
    end,
  }

  if not readonly then
    rex.action{
      name = "rexipe_add",
      title = "Plugins: Install...",
      description = "Add a new plugin to plugins.toml and sync",
      category = "Plugins",
      keywords = "rexipe plugins add install",
      run = function(_ctx, args)
        return run_add(runtime, args)
      end,
    }

    rex.action{
      name = "rexipe_update",
      title = "Plugins: Update",
      description = "Update one or all unpinned Rex plugins",
      category = "Plugins",
      keywords = "rexipe plugins update upgrade",
      run = function(_ctx, args)
        return run_update(runtime, args)
      end,
    }
  end

  return true
end

return M
