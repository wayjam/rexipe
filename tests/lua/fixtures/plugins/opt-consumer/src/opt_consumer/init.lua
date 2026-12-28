local M = {}
function M.setup(ctx)
  local st, err = ctx.rexipe.status("bad-dep")
  M.dep_state = st
  M.dep_err = err
  M.dep_mod = ctx.rexipe.get("bad-dep")
  M.fallback = (M.dep_mod == nil)
end
return M
