local M = { rev = 1 }

function M.wrap(s)
  return "[" .. tostring(M.rev) .. ":" .. tostring(s) .. "]"
end

return M
