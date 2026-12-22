-- rexipe Lua 5.1 plugin loader
-- Pure Lua 5.1 / LuaJIT compatible.

local M = {}

-- Persist loaded plugin state across `dofile` reloads in Rex Server.
if type(_G.__rexipe_loaded_plugins) ~= "table" then
  _G.__rexipe_loaded_plugins = {}
end
if type(_G.__rexipe_added_package_paths) ~= "table" then
  _G.__rexipe_added_package_paths = {}
end

local function log_error(msg)
  if type(rex) == "table" and type(rex.log) == "function" then
    rex.log("error", "[rexipe] " .. tostring(msg))
  else
    io.stderr:write("[rexipe] ERROR: " .. tostring(msg) .. "\n")
  end
end

local function script_dir()
  if type(debug) == "table" and type(debug.getinfo) == "function" then
    local info = debug.getinfo(1, "S")
    if info and type(info.source) == "string" and #info.source > 0 and info.source:sub(1, 1) ~= "=" then
      local path = info.source:gsub("^@", "")
      local dir = path:match("^(.*)[/\\][^/\\]+$")
      if dir and #dir > 0 then
        return dir
      end
    end
  end
  return "."
end

local function has_package_path_entry(entry)
  local current = package.path or ""
  for part in current:gmatch("[^;]+") do
    if part == entry then
      return true
    end
  end
  return false
end

local function remove_added_lua_paths()
  local added = _G.__rexipe_added_package_paths
  if type(added) ~= "table" or next(added) == nil then
    return
  end
  local kept = {}
  for part in (package.path or ""):gmatch("[^;]+") do
    if not added[part] then
      table.insert(kept, part)
    end
  end
  package.path = table.concat(kept, ";")
  _G.__rexipe_added_package_paths = {}
end

local function add_lua_paths(paths)
  if type(paths) ~= "table" then
    return
  end
  local added = _G.__rexipe_added_package_paths
  for _, dir in ipairs(paths) do
    local p1 = dir .. "/?.lua"
    local p2 = dir .. "/?/init.lua"
    if not has_package_path_entry(p1) then
      package.path = p1 .. ";" .. (package.path or "")
      added[p1] = true
    end
    if not has_package_path_entry(p2) then
      package.path = p2 .. ";" .. (package.path or "")
      added[p2] = true
    end
  end
end

local function matches_prefix(mod_name, prefix)
  if mod_name == prefix then
    return true
  end
  local prefix_dot = prefix .. "."
  return mod_name:sub(1, #prefix_dot) == prefix_dot
end

local function clear_module_prefixes(prefixes)
  if type(prefixes) ~= "table" then
    return
  end
  local to_clear = {}
  for mod_name, _ in pairs(package.loaded) do
    if type(mod_name) == "string" then
      for _, prefix in ipairs(prefixes) do
        if type(prefix) == "string" and #prefix > 0 and matches_prefix(mod_name, prefix) then
          table.insert(to_clear, mod_name)
          break
        end
      end
    end
  end
  for _, mod_name in ipairs(to_clear) do
    package.loaded[mod_name] = nil
  end
end

local SHIMS = {
  native = function(mod, ctx, opts)
    if type(mod) == "table" and type(mod.setup) == "function" then
      mod.setup(ctx, opts)
    end
  end,
  amber = function(mod, ctx, opts)
    if type(mod) == "table" and type(mod.setup) == "function" then
      mod.setup(opts, ctx)
    end
  end,
  raw = function(mod, ctx, opts)
    if type(mod) == "function" then
      mod(opts, ctx)
    elseif type(mod) == "table" and type(mod.setup) == "function" then
      mod.setup(opts)
    end
  end,
  script = function(_mod, _ctx, _opts)
  end,
}

M.SHIMS = SHIMS

function M.teardown()
  local loaded = _G.__rexipe_loaded_plugins
  for i = #loaded, 1, -1 do
    local entry = loaded[i]
    if type(entry.mod) == "table" and type(entry.mod.teardown) == "function" then
      local ok, err = pcall(entry.mod.teardown, entry.ctx)
      if not ok then
        log_error("teardown failed for '" .. tostring(entry.id) .. "': " .. tostring(err))
      end
    end
    clear_module_prefixes(entry.module_prefixes)
  end
  _G.__rexipe_loaded_plugins = {}
  remove_added_lua_paths()
end

local function load_single_plugin(plugin, strict)
  clear_module_prefixes(plugin.module_prefixes)
  add_lua_paths(plugin.lua_paths)

  local adapter = plugin.adapter or "raw"
  local shim = SHIMS[adapter]
  if not shim then
    error("unknown adapter '" .. tostring(adapter) .. "'")
  end

  local ctx = {
    id = plugin.id,
    adapter = adapter,
    dir = plugin.plugin_dir,
    plugin_dir = plugin.plugin_dir,
    data_dir = plugin.data_dir,
    bin_dir = plugin.bin_dir or (plugin.data_dir and (plugin.data_dir .. "/bin")) or nil,
    rex = rex,
  }
  local opts = plugin.opts or {}

  local mod = nil
  if adapter == "raw" and plugin.entry == "init" and type(plugin.plugin_dir) == "string" and #plugin.plugin_dir > 0 then
    local init_file = plugin.plugin_dir .. "/init.lua"
    local chunk, load_err = loadfile(init_file)
    if not chunk then
      error("failed to load '" .. init_file .. "': " .. tostring(load_err))
    end
    mod = chunk(ctx, opts)
    shim(mod, ctx, opts)
  elseif adapter ~= "script" and type(plugin.entry) == "string" and #plugin.entry > 0 then
    mod = require(plugin.entry)
    shim(mod, ctx, opts)
  end

  if type(plugin.block_plugin) == "table" then
    if type(rex) ~= "table" or (type(rex.plugin) ~= "function" and type(rex.plugin) ~= "table") then
      error("rex.plugin API is unavailable in this Rex version")
    end
    local bp = plugin.block_plugin
    local bp_spec = {
      name = bp.name,
      command = bp.command,
      enabled = bp.enabled,
    }
    if type(bp.env) == "table" and next(bp.env) ~= nil then
      bp_spec.env = bp.env
    end
    rex.plugin(bp_spec)
  end

  table.insert(_G.__rexipe_loaded_plugins, {
    id = plugin.id,
    mod = mod,
    ctx = ctx,
    module_prefixes = plugin.module_prefixes or {},
  })

  if type(plugin.config_file) == "string" and #plugin.config_file > 0 then
    local chunk, load_err = loadfile(plugin.config_file)
    if not chunk then
      local msg = "config_file failed for '" .. tostring(plugin.id) .. "': " .. tostring(load_err)
      if strict then
        error("[rexipe] " .. msg, 0)
      end
      log_error(msg)
    else
      local cfg_ok, cfg_res = pcall(chunk, ctx, opts, mod)
      if cfg_ok and type(cfg_res) == "function" then
        cfg_ok, cfg_res = pcall(cfg_res, ctx, opts, mod)
      end
      if not cfg_ok then
        local msg = "config_file failed for '" .. tostring(plugin.id) .. "': " .. tostring(cfg_res)
        if strict then
          error("[rexipe] " .. msg, 0)
        end
        log_error(msg)
      end
    end
  end
end

function M.load(manifest_path, load_opts)
  M.teardown()

  local force_strict = type(load_opts) == "table" and load_opts.strict == true
  local path = manifest_path or (script_dir() .. "/manifest.lua")
  local ok, manifest = pcall(dofile, path)
  if not ok then
    local msg = "failed to load manifest '" .. tostring(path) .. "': " .. tostring(manifest)
    if force_strict then
      error("[rexipe] " .. msg, 0)
    end
    log_error(msg)
    return false
  end

  if type(manifest) ~= "table" or type(manifest.plugins) ~= "table" then
    local msg = "invalid manifest format in '" .. tostring(path) .. "'"
    if force_strict then
      error("[rexipe] " .. msg, 0)
    end
    log_error(msg)
    return false
  end

  local strict = force_strict or (type(manifest.runtime) == "table" and manifest.runtime.strict == true)
  local all_ok = true
  for _, plugin in ipairs(manifest.plugins) do
    local p_ok, p_err = pcall(load_single_plugin, plugin, strict)
    if not p_ok then
      all_ok = false
      local msg = "failed to load plugin '" .. tostring(plugin.id) .. "': " .. tostring(p_err)
      log_error(msg)
      if strict then
        error("[rexipe] " .. msg, 0)
      end
    end
  end

  if type(manifest.runtime) == "table" and manifest.runtime.ui_actions ~= false then
    if type(rex) == "table" and type(rex.action) == "function" then
      local ui_path = script_dir() .. "/ui.lua"
      local ui_ok, ui_mod = pcall(dofile, ui_path)
      if not ui_ok then
        local msg = "failed to load ui.lua '" .. tostring(ui_path) .. "': " .. tostring(ui_mod)
        log_error(msg)
        if strict then
          error("[rexipe] " .. msg, 0)
        end
      elseif type(ui_mod) == "table" and type(ui_mod.register) == "function" then
        local reg_ok, reg_err = pcall(ui_mod.register, manifest.runtime)
        if not reg_ok then
          local msg = "failed to register UI actions: " .. tostring(reg_err)
          log_error(msg)
          if strict then
            error("[rexipe] " .. msg, 0)
          end
        end
      end
    end
  end

  return all_ok
end

return M
