local M = {}

function M.setup(ctx, opts)
  _G.__rt_core_setups = (_G.__rt_core_setups or 0) + 1
  local rp = require("rexipe")
  assert(rp == ctx.rexipe, "require('rexipe') must equal ctx.rexipe")
  assert(rp.api_version == 1, "api_version must be 1")
  M.tag = opts.tag or "core"
  M.ctx = ctx
end

function M.teardown(ctx)
  _G.__rt_teardowns = _G.__rt_teardowns or {}
  table.insert(_G.__rt_teardowns, ctx.id)
end

function M.greet(name)
  return M.tag .. ":" .. name
end

return M
