local M = { kind = "raw-two" }
function M.setup(opts)
  M.label = (opts and opts.label) or "two"
end
return M
