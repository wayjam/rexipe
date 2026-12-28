local M = {}

function M.setup(ctx, _opts)
  local rp = require("rexipe")
  local core = rp.require("lib-core")
  local extra = rp.get("opt-extra")
  M.had_extra = rp.is_loaded("opt-extra")
  M.value = core.greet(extra and extra.badge() or "no-extra")
end

function M.teardown(ctx)
  _G.__rt_teardowns = _G.__rt_teardowns or {}
  table.insert(_G.__rt_teardowns, ctx.id)
end

return M
