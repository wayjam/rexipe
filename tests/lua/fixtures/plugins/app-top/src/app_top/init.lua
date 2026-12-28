local M = {}

function M.setup(ctx, _opts)
  local left = ctx.rexipe.require("branch-left")
  local right = ctx.rexipe.require("branch-right")
  M.summary = left.value .. "|" .. right.value
end

function M.teardown(ctx)
  _G.__rt_teardowns = _G.__rt_teardowns or {}
  table.insert(_G.__rt_teardowns, ctx.id)
end

return M
