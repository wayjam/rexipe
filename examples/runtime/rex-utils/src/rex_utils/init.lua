local format = require("rex_utils.format")

local M = {
  prefix = "rex",
}

function M.setup(_ctx, opts)
  if type(opts) == "table" and type(opts.prefix) == "string" and #opts.prefix > 0 then
    M.prefix = opts.prefix
  end
end

function M.greet(name)
  return format.banner(M.prefix, "Hello, " .. tostring(name) .. "!")
end

function M.teardown(_ctx)
  M.prefix = "rex"
end

return M
