local M = {}

function M.banner(prefix, text)
  return "[" .. tostring(prefix) .. "] " .. tostring(text)
end

return M
