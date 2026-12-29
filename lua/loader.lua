-- rexipe Lua 5.1 plugin loader
-- Pure Lua 5.1 / LuaJIT compatible.

local M = {}

-- A fresh dofile must still be able to tear down the previous generation.
local runtime = _G.__rexipe_runtime or { api = { api_version = 1 }, records = {}, loaded = {} }
_G.__rexipe_runtime = runtime
local api = runtime.api

function api.has(id)
  return runtime.records[id] ~= nil
end

function api.status(id)
  local record = runtime.records[id]
  if record then
    return record.state, record.error
  end
  return nil
end

function api.is_loaded(id)
  return api.status(id) == "loaded"
end

function api.get(id)
  if api.is_loaded(id) then
    return runtime.records[id].mod
  end
  return nil
end

function api.require(id)
  local mod = api.get(id)
  if mod ~= nil then
    return mod
  end
  local state, reason = api.status(id)
  if state == "loaded" then
    reason = "no Lua export"
  end
  error("[rexipe] plugin '" .. tostring(id) .. "': " .. (reason or state or "unknown"), 2)
end

local function copy_ids(ids)
  local copy = {}
  for i, id in ipairs(ids or {}) do
    copy[i] = id
  end
  return copy
end

local function read_clock()
  if type(rex) == "table" and type(rex.time) == "table" and type(rex.time.monotonic) == "function" then
    local ok, value = pcall(rex.time.monotonic)
    if ok and type(value) == "number" then
      return value, "rex_monotonic"
    end
  end
  if type(os) == "table" and type(os.clock) == "function" then
    local ok, value = pcall(os.clock)
    if ok and type(value) == "number" then
      return value, "lua_cpu"
    end
  end
  return nil, nil
end

local function elapsed_ms(started, start_source)
  if type(started) ~= "number" or not start_source then
    return nil, nil
  end
  local finished, finish_source = read_clock()
  if type(finished) ~= "number" or finish_source ~= start_source then
    return nil, nil
  end
  local delta = finished - started
  if delta < 0 then
    delta = 0
  end
  return delta * 1000, start_source
end

function api.info(id)
  local record = runtime.records[id]
  if not record then
    return nil
  end
  local p = record.plugin
  local conflicts = {}
  for i, conflict in ipairs(record.binding_conflicts or {}) do
    conflicts[i] = {
      key = conflict.key, mode = conflict.mode, existing_key = conflict.existing_key,
      action = conflict.action, source = conflict.source, owner = conflict.owner,
    }
  end
  return {
    id = id, state = record.state, error = record.error,
    load_phase = record.load_phase,
    load_ms = record.load_ms,
    timing_source = record.timing_source,
    actions = copy_ids(record.actions),
    version = p.version, entry = p.entry, adapter = p.adapter,
    plugin_dir = p.plugin_dir, data_dir = p.data_dir,
    dependencies = copy_ids(p.dependencies), optional = copy_ids(p.optional),
    binding_conflicts = conflicts,
  }
end

function api.list()
  local items = {}
  for id in pairs(runtime.records) do
    table.insert(items, api.info(id))
  end
  table.sort(items, function(a, b) return a.id < b.id end)
  return items
end

local function log(level, msg)
  if type(rex) == "table" and type(rex.log) == "function" then
    rex.log(level, "[rexipe] " .. tostring(msg))
  else
    io.stderr:write("[rexipe] " .. level:upper() .. ": " .. tostring(msg) .. "\n")
  end
end

local function log_error(msg)
  log("error", msg)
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

local function remove_paths(added)
  if not next(added) then return end
  local kept = {}
  for part in ((package.path or "") .. ";"):gmatch("(.-);") do
    if not added[part] then table.insert(kept, part) end
  end
  package.path = table.concat(kept, ";")
end

local function add_lua_paths(paths, added)
  for _, dir in ipairs(paths or {}) do
    for _, suffix in ipairs({ "/?.lua", "/?/init.lua" }) do
      local path = dir .. suffix
      if not has_package_path_entry(path) then
        package.path = path .. ";" .. (package.path or "")
        added[path] = true
      end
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

local function call_setup(mod, protocol, ctx, opts, required)
  if type(mod) ~= "table" or type(mod.setup) ~= "function" then
    if required then
      error("init '" .. protocol .. "' requires setup")
    end
    return
  end
  if protocol == "setup-options" then
    mod.setup(opts)
  elseif protocol == "setup-options-context" then
    mod.setup(opts, ctx)
  elseif protocol == "setup-context-options" then
    mod.setup(ctx, opts)
  else
    error("unknown init '" .. tostring(protocol) .. "'")
  end
end

local function apply_init(plugin, mod, ctx, opts)
  local init = plugin.init
  if init == "execute-only" then
    return
  end
  if init == "factory" then
    if type(mod) ~= "function" then
      error("init 'factory' requires a function")
    end
    mod(opts, ctx)
    return
  end
  if init ~= nil then
    call_setup(mod, init, ctx, opts, true)
    return
  end
  local adapter = plugin.adapter
  if adapter == "native" then
    call_setup(mod, "setup-context-options", ctx, opts, false)
  elseif adapter == "lua-module" then
    call_setup(mod, "setup-options-context", ctx, opts, false)
  elseif adapter == "root-init" then
    call_setup(mod, "setup-options", ctx, opts, false)
  elseif adapter == "lua-file" then
    if type(mod) == "function" then
      mod(opts, ctx)
    elseif type(mod) == "table" and type(mod.setup) == "function" then
      mod.setup(opts)
    end
  elseif adapter ~= "script" then
    error("unknown adapter '" .. tostring(adapter) .. "'")
  end
end


-- Rex parses modifiers and key aliases. Its key filter spans all modes.
local function find_binding(bindings, key)
  local mode, shortcut = key:match("^([a-z0-9_-]+)/(.+)$")
  for _, b in ipairs(bindings { key = shortcut or key, mode = mode }) do
    if b.mode == mode then return b end
  end
end

local function binding_id(b)
  return b.mode and (b.mode .. "/" .. b.key) or b.key
end

local function owns(record, b)
  local original = record.bindings and record.bindings[binding_id(b)]
  return original and original.source == b.source and original.action == b.action and original.fn == b.fn
end

local function skip_binding(record, key, b)
  local owner
  for _, other in ipairs(runtime.loaded) do
    if owns(other, b) then
      owner = other.plugin.id
      break
    end
  end
  record.binding_conflicts = record.binding_conflicts or {}
  table.insert(record.binding_conflicts, {
    key = key, mode = b.mode, existing_key = b.key,
    action = b.action, source = b.source, owner = owner,
  })
  log("warn", "plugin '" .. record.plugin.id .. "' skipped binding '" .. key .. "' already bound by " ..
    (owner or b.source or "config"))
end

local function is_valid_action_spec(spec)
  if type(spec) ~= "table" then return false end
  local name, title, run = spec.name, spec.title, spec.run
  if type(name) ~= "string" or not name:match("^[a-z0-9_]+$") then
    return false
  end
  if type(title) ~= "string" or title == "" then
    return false
  end
  if type(run) ~= "function" then
    return false
  end
  return true
end

local function record_action(record, name)
  record.actions = record.actions or {}
  record.action_set = record.action_set or {}
  if not record.action_set[name] then
    record.action_set[name] = true
    table.insert(record.actions, name)
  end
end

local function with_host_hooks(record, track_actions, fn, ...)
  local host = rex
  if type(host) ~= "table" then
    return pcall(fn, ...)
  end

  local wrap_bindings = type(host.bind) == "function" and type(host.bindings) == "function"
  local wrap_actions = track_actions and type(host.action) == "function"
  if not wrap_bindings and not wrap_actions then
    return pcall(fn, ...)
  end

  local bind, unbind, bindings = host.bind, host.unbind, host.bindings
  local wrapped_bind, wrapped_unbind
  if wrap_bindings then
    wrapped_bind = function(key, ...)
      if type(key) ~= "string" then return bind(key, ...) end
      local existing = find_binding(bindings, key)
      if existing then
        skip_binding(record, key, existing)
        return false
      end
      bind(key, ...)
      local b = find_binding(bindings, key)
      if b then
        record.bindings = record.bindings or {}
        record.bindings[binding_id(b)] = b
      end
    end
    host.bind = wrapped_bind
    if type(unbind) == "function" then
      wrapped_unbind = function(key, action)
        local count = 0
        local function remove(b)
          if b and owns(record, b) and (action == nil or action == b.action or action == b.fn) then
            local id = binding_id(b)
            count = count + unbind(record.bindings[id])
            record.bindings[id] = nil
          end
        end
        if type(key) == "string" then
          remove(find_binding(bindings, key))
        elseif type(key) == "table" and key.key then
          remove(key)
        elseif type(key) == "table" and key.mode then
          for _, b in ipairs(bindings { mode = key.mode }) do remove(b) end
        else
          return unbind(key, action)
        end
        return count
      end
      host.unbind = wrapped_unbind
    end
  end

  local active = true
  local prev_action, wrapped_action
  if wrap_actions then
    prev_action = host.action
    local function handle_action(name, ...)
      if active and name then
        record_action(record, name)
      end
      return ...
    end
    wrapped_action = function(spec, ...)
      local name = active and is_valid_action_spec(spec) and spec.name or nil
      return handle_action(name, prev_action(spec, ...))
    end
    host.action = wrapped_action
  end

  local ok, err = pcall(fn, ...)
  active = false

  if wrap_bindings then
    if host.bind == wrapped_bind then host.bind = bind end
    if wrapped_unbind and host.unbind == wrapped_unbind then host.unbind = unbind end
  end
  if wrap_actions and host.action == wrapped_action then
    host.action = prev_action
  end
  return ok, err
end

local remove_package_searcher

local function unload(record)
  local mod = record.mod
  if type(mod) == "table" and type(mod.teardown) == "function" then
    local ok, err = with_host_hooks(record, false, mod.teardown, record.ctx)
    if not ok then
      log_error("teardown failed for '" .. record.plugin.id .. "': " .. tostring(err))
    end
  end
  if record.bindings and type(rex.unbind) == "function" then
    for key, b in pairs(record.bindings) do
      local current = find_binding(rex.bindings, key)
      if current and owns(record, current) then rex.unbind(b) end
    end
    record.bindings = nil
  end
  clear_module_prefixes(record.prefixes)
  remove_paths(record.paths)
  remove_package_searcher(record.package_searcher)
  record.package_searcher = nil
  record.mod, record.ctx = nil, nil
end

function M.teardown()
  for i = #runtime.loaded, 1, -1 do
    local record = runtime.loaded[i]
    record.state = "unloading"
    unload(record)
    runtime.records[record.plugin.id] = nil
  end
  runtime.loaded, runtime.records = {}, {}
  if package.loaded.rexipe == api then package.loaded.rexipe = nil end
end

local function register(manifest)
  if package.loaded.rexipe or (package.preload and package.preload.rexipe) then
    error("module 'rexipe' already exists")
  end
  local owners = { rexipe = "rexipe" }
  local occupied = {}
  for name in pairs(package.loaded) do
    if type(name) == "string" then
      local root = name:match("^[^.]+")
      if root then occupied[root] = name end
    end
  end
  local records = {}
  for id, state in pairs(manifest.inactive or {}) do
    records[id] = { state = state, load_phase = state, plugin = { id = id } }
  end
  local block_modules = { rexipe_manager = "com.rexipe" }
  for _, plugin in ipairs(manifest.plugins) do
    if records[plugin.id] then error("duplicate plugin '" .. plugin.id .. "'") end
    local prefixes = plugin.module_prefixes or {}
    for _, prefix in ipairs(prefixes) do
      if owners[prefix] then
        error("module conflict '" .. prefix .. "' between '" .. owners[prefix] .. "' and '" .. plugin.id .. "'")
      end
      if occupied[prefix] or (package.preload and package.preload[prefix]) then
        error("module '" .. prefix .. "' already exists for plugin '" .. plugin.id .. "'")
      end
      owners[prefix] = plugin.id
    end
    for _, block in ipairs(plugin.blocks or {}) do
      if block.kind == "lua" and block.enabled ~= false and type(block.script) == "string" then
        local mod = block.script:match("([^./\\]+)%.lua$")
        if mod then
          if block_modules[mod] then
            error("Lua block module conflict '" .. mod .. "' between '" .. block_modules[mod] .. "' and '" .. plugin.id .. "'")
          end
          block_modules[mod] = plugin.id
        end
      end
    end
    records[plugin.id] = {
      plugin = plugin, state = "registered", load_phase = "registered",
      prefixes = prefixes, paths = {},
    }
  end
  runtime.records = records
  package.loaded.rexipe = api
end

local function declare_module(name, script, settings)
  local dir, module = script:match("^(.*)[/\\]([^./\\]+)%.lua$")
  if not dir or dir:find("[;?]") then error("invalid Rex Lua module path: " .. script) end
  local old = package.path
  package.path = dir .. "/?.lua;" .. old
  local ok, err = pcall(function() rex.plugin{ name = name, module = module, settings = settings } end)
  package.path = old
  if not ok then error(err) end
end

local function install_package_searcher(plugin)
  local prefix = "plugins." .. plugin.id
  local root = plugin.plugin_dir
  local function searcher(name)
    if name ~= prefix and name:sub(1, #prefix + 1) ~= prefix .. "." then
      return nil
    end
    local rel = name == prefix and "init" or name:sub(#prefix + 2):gsub("%.", "/")
    local file = root .. "/" .. rel .. ".lua"
    local chunk = loadfile(file)
    if not chunk then
      file = root .. "/" .. rel .. "/init.lua"
      chunk = loadfile(file)
    end
    if not chunk then
      return "\n\tno package module '" .. name .. "'"
    end
    return chunk
  end
  local loaders = package.loaders or package.searchers
  table.insert(loaders, 1, searcher)
  return searcher
end

function remove_package_searcher(searcher)
  if not searcher then return end
  local loaders = package.loaders or package.searchers
  for i, loader in ipairs(loaders) do
    if loader == searcher then
      table.remove(loaders, i)
      return
    end
  end
end

local function load_single_plugin(record)
  local plugin = record.plugin
  add_lua_paths(plugin.lua_paths, record.paths)
  if plugin.adapter == "root-init" then
    record.package_searcher = install_package_searcher(plugin)
  end
  local adapter = plugin.adapter
  if adapter ~= "native" and adapter ~= "lua-module" and adapter ~= "root-init" and adapter ~= "lua-file" and adapter ~= "script" then
    error("unknown adapter '" .. tostring(adapter) .. "'")
  end

  local module_dir = plugin.module_dir or plugin.plugin_dir
  local checkout_dir = plugin.checkout_dir or module_dir
  local ctx = {
    id = plugin.id,
    name = plugin.name or plugin.id,
    adapter = adapter,
    dir = checkout_dir,
    module_dir = module_dir,
    plugin_dir = plugin.plugin_dir,
    commit = plugin.commit,
    data_dir = plugin.data_dir,
    bin_dir = plugin.bin_dir or (plugin.data_dir and (plugin.data_dir .. "/bin")) or nil,
    rex = rex,
    rexipe = api,
    rex_bin = record.rex_bin,
  }
  local opts = plugin.opts or {}

  local mod = nil
  if adapter == "lua-file" then
    if type(plugin.entry) ~= "string" or #plugin.entry == 0 or type(plugin.plugin_dir) ~= "string" then
      error("file adapter requires entry")
    end
    record.load_phase = "require"
    local init_file = plugin.plugin_dir .. "/" .. plugin.entry
    local chunk, load_err = loadfile(init_file)
    if not chunk then
      error("failed to load '" .. init_file .. "': " .. tostring(load_err))
    end
    mod = chunk(ctx, opts)
  elseif adapter == "root-init" then
    record.load_phase = "require"
    mod = require(plugin.entry)
  elseif adapter ~= "script" and type(plugin.entry) == "string" and #plugin.entry > 0 then
    record.load_phase = "require"
    mod = require(plugin.entry)
  end
  record.mod, record.ctx = mod, ctx
  record.load_phase = "setup"
  apply_init(plugin, mod, ctx, opts)

  if #(plugin.blocks or {}) > 0 then
    record.load_phase = "blocks"
  end
  for _, block in ipairs(plugin.blocks or {}) do
    if block.kind == "binary" then
      if type(rex) ~= "table" or (type(rex.plugin) ~= "function" and type(rex.plugin) ~= "table") then
        error("rex.plugin API is unavailable in this Rex version")
      end
      local bp_spec = {
        name = block.name,
        command = block.command,
        enabled = block.enabled,
      }
      if type(block.env) == "table" and next(block.env) ~= nil then
        bp_spec.env = block.env
      end
      rex.plugin(bp_spec)
    elseif block.kind == "lua" and block.enabled ~= false then
      if not record.lua_blocks then
        log("warn", "plugin '" .. plugin.id .. "' skipped Lua block '" .. block.name .. "': requires Rex API 69+")
      else
        declare_module(block.name, block.script, nil)
      end
    end
  end

  if type(plugin.config_file) == "string" and #plugin.config_file > 0 then
    record.load_phase = "config_file"
    local chunk, err = loadfile(plugin.config_file)
    if not chunk then error("config_file: " .. tostring(err), 0) end
    local result = chunk(ctx, opts, mod)
    if type(result) == "function" then result(ctx, opts, mod) end
  end
end

local function initialize(record)
  for _, id in ipairs(record.plugin.dependencies or {}) do
    local state, reason = api.status(id)
    if state ~= "loaded" then
      record.state = "blocked"
      record.load_phase = "blocked"
      record.error = "dependency '" .. id .. "': " .. (reason or state or "missing")
      return
    end
  end
  record.state = "loading"
  local started, source = read_clock()
  local ok, err = with_host_hooks(record, true, load_single_plugin, record)
  record.load_ms, record.timing_source = elapsed_ms(started, source)
  if ok then
    record.state = "loaded"
    record.load_phase = "loaded"
    table.insert(runtime.loaded, record)
  else
    record.state, record.error = "failed", tostring(err)
    unload(record)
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
  local registered, err = pcall(register, manifest)
  if not registered then
    if strict then error("[rexipe] " .. tostring(err), 0) end
    log_error(err)
    return false
  end
  local all_ok = true
  for _, plugin in ipairs(manifest.plugins) do
    local record = runtime.records[plugin.id]
    record.rex_bin = manifest.runtime and manifest.runtime.rex_bin
    record.lua_blocks = manifest.runtime and manifest.runtime.lua_blocks
    initialize(record)
    if record.state ~= "loaded" then
      all_ok = false
      local msg = "failed to load plugin '" .. plugin.id .. "': " .. record.error
      log_error(msg)
      if strict then
        error("[rexipe] " .. msg, 0)
      end
    end
  end

  local meta = manifest.runtime
  if meta and manifest.generation and rex and type(rex.action) == "function" then
    rex.action{
      name = "rexipe_runtime",
      title = "Plugins: Runtime Report",
      description = "Read the current loader report with rex do rexipe_runtime --json",
      category = "Plugins",
      run = function()
        if package.loaded.rexipe ~= api then return nil end
        local plugins = {}
        for id in pairs(runtime.records) do
          local info = api.info(id)
          if #info.binding_conflicts == 0 then info.binding_conflicts = nil end
          if #info.actions == 0 then
            info.actions = nil
          end
          plugins[id] = info
        end
        local status_ok, status = pcall(function()
          return type(rex.call) == "function" and rex.call("server.status", {}) or nil
        end)
        local server_status = status_ok and type(status) == "table" and status or nil
        local config = server_status and type(server_status.config) == "table" and server_status.config or nil
        local primary_endpoint
        if server_status and type(server_status.listeners) == "table" then
          for _, listener in ipairs(server_status.listeners) do
            if type(listener) == "table" and listener.primary and type(listener.endpoint) == "string" then
              primary_endpoint = listener.endpoint
              break
            end
          end
          if not primary_endpoint and type(server_status.listeners[1]) == "table" then
            primary_endpoint = server_status.listeners[1].endpoint
          end
        end
        return {
          generation = manifest.generation,
          plugins = plugins,
          config_path = meta.config_path,
          lockfile_path = meta.lockfile_path,
          data_dir = meta.data_dir,
          rex_endpoint = primary_endpoint or os.getenv("REX_SERVER"),
          rex_instance_id = server_status and server_status.instance_id or nil,
          rex_config_generation = config and config.generation or nil,
          rex_config_hash = config and config.hash or nil,
        }
      end,
    }
  end
  if meta and meta.lua_blocks and rex and rex.plugin then
    local ok, err = pcall(declare_module, "com.rexipe", meta.data_dir .. "/rexipe_manager.lua", {
      rexipe_bin = meta.rexipe_bin, rex_bin = meta.rex_bin, config_path = meta.config_path,
      lockfile_path = meta.lockfile_path, data_dir = meta.data_dir,
      config_readonly = meta.config_readonly, lockfile_readonly = meta.lockfile_readonly,
    })
    if not ok then log_error(err) end
  end
  if meta and meta.ui_actions ~= false then
    if type(rex) == "table" and type(rex.action) == "function" then
      local ui_path = meta.data_dir .. "/ui.lua"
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
