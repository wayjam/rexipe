local M = {}

function M.setup(_ctx, _opts)
  M.ready = true
end

function M.badge()
  assert(M.ready, "opt-extra must run setup before branch-right")
  return "with-extra"
end

return M
