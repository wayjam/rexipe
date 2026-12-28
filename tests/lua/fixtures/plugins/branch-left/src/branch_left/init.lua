local M = {}

function M.setup(ctx, _opts)
  local core = require("lib_core")
  local fmt = require("lib_core.fmt")
  local via_api = ctx.rexipe.require("lib-core")
  assert(via_api == core, "rexipe.require('lib-core') must return same module table")
  M.value = fmt.wrap(core.greet("left"))
end

function M.teardown(ctx)
  _G.__rt_teardowns = _G.__rt_teardowns or {}
  table.insert(_G.__rt_teardowns, ctx.id)
end

return M
