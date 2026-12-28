local M = { kind = "raw-one" }
function M.setup(opts)
  M.label = (opts and opts.label) or "one"
end
return M
