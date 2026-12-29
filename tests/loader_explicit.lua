-- Exercises explicit adapter loading in lua/loader.lua.
local loader_path = arg[1]
local root = arg[2]
assert(loader_path and root, "usage: lua tests/loader_explicit.lua <loader.lua> <tmpdir>")

local function write(path, body)
  local file = assert(io.open(path, "w"))
  file:write(body)
  file:close()
end

local function plugin_dir(id)
  local dir = root .. "/" .. id
  os.execute("mkdir -p " .. dir)
  return dir
end

local native = plugin_dir("native")
write(native .. "/init.lua", [[
local M = {}
function M.setup(ctx, opts)
  _G.seen = { adapter = "native", first = ctx.id, second = opts.flag }
end
return M
]])

local module_dir = plugin_dir("module")
write(module_dir .. "/mod.lua", [[
local M = {}
function M.setup(opts, ctx)
  _G.seen_module = { first = opts.flag, second = ctx.id }
end
return M
]])

local pack = plugin_dir("pack")
write(pack .. "/init.lua", [[
local sibling = require("plugins.pack.sibling")
local M = { sibling = sibling }
function M.setup(opts)
  _G.seen_package = { flag = opts.flag, sibling = sibling.ok }
end
return M
]])
write(pack .. "/sibling.lua", "return { ok = true }")

local file = plugin_dir("file")
write(file .. "/init.lua", [[
return function(opts, ctx)
  _G.seen_file = { first = opts.flag, second = ctx.id }
end
]])

local factory = plugin_dir("factory")
write(factory .. "/init.lua", [[
return function(opts, ctx)
  _G.seen_factory = { first = opts.flag, second = ctx.id }
end
]])

local manifest = root .. "/manifest.lua"
write(manifest, string.format([[
return {
  schema = 1,
  plugins = {
    {
      id = "native", name = "native", adapter = "native",
      init = "setup-context-options",
      lua_paths = { %q }, entry = "init", module_prefixes = { "init" },
      opts = { flag = "native" }, plugin_dir = %q, checkout_dir = %q, data_dir = %q,
      dependencies = {}, optional = {}, blocks = {},
    },
    {
      id = "module", name = "module", adapter = "lua-module",
      init = "setup-options-context",
      lua_paths = { %q }, entry = "mod", module_prefixes = { "mod" },
      opts = { flag = "module" }, plugin_dir = %q, checkout_dir = %q, data_dir = %q,
      dependencies = {}, optional = {}, blocks = {},
    },
    {
      id = "pack", name = "pack", adapter = "root-init",
      init = "setup-options",
      lua_paths = {}, entry = "plugins.pack", module_prefixes = { "plugins.pack" },
      opts = { flag = "pack" }, plugin_dir = %q, checkout_dir = %q, data_dir = %q,
      dependencies = {}, optional = {}, blocks = {},
    },
    {
      id = "file", name = "file", adapter = "lua-file",
      lua_paths = { %q }, entry = "init.lua", module_prefixes = {},
      opts = { flag = "file" }, plugin_dir = %q, checkout_dir = %q, data_dir = %q,
      dependencies = {}, optional = {}, blocks = {},
    },
    {
      id = "factory", name = "factory", adapter = "lua-file",
      init = "factory",
      lua_paths = { %q }, entry = "init.lua", module_prefixes = {},
      opts = { flag = "factory" }, plugin_dir = %q, checkout_dir = %q, data_dir = %q,
      dependencies = {}, optional = {}, blocks = {},
    },
  },
}
]], native, native, native, native,
    module_dir, module_dir, module_dir, module_dir,
    pack, pack, pack,
    file, file, file, file,
    factory, factory, factory, factory))

local loader = dofile(loader_path)
assert(loader.load(manifest, { strict = true }))
assert(seen.adapter == "native" and seen.first == "native" and seen.second == "native")
assert(seen_module.first == "module" and seen_module.second == "module")
assert(seen_package.flag == "pack" and seen_package.sibling == true)
assert(seen_file.first == "file" and seen_file.second == "file")
assert(seen_factory.first == "factory" and seen_factory.second == "factory")
loader.teardown()
assert(package.loaded["plugins.pack"] == nil)
assert(package.loaded["plugins.pack.sibling"] == nil)
print("ok")
