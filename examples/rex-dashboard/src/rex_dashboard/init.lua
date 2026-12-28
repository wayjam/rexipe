local rexipe = require("rexipe")
local format = require("rex_utils.format")

local M = {}

function M.setup(ctx, opts)
  assert(ctx.rexipe == rexipe, "ctx.rexipe must equal require('rexipe')")
  assert(rexipe.api_version == 1, "expected rexipe api_version 1")

  local utils = rexipe.require("rex-utils")
  local utils_info = rexipe.info("rex-utils")
  local target = (opts and opts.target) or "Rex"
  local greeting = utils.greet(target)

  local notify = rexipe.get("rex-notify")
  local mode = notify and "notify" or "plain"
  M.last_message = format.banner("dashboard:" .. mode, greeting)
  M.utils_version = utils_info and utils_info.version or nil

  if type(rex) == "table" and type(rex.action) == "function" then
    rex.action({
      name = "rex_dashboard_status",
      title = "Dashboard: Status",
      description = "Show greeting composed from rex-utils and runtime API state",
      run = function()
        return {
          message = M.last_message,
          utils_version = M.utils_version,
          notify_loaded = rexipe.is_loaded("rex-notify"),
        }
      end,
    })
  end
end

function M.teardown(_ctx)
  M.last_message = nil
  M.utils_version = nil
end

return M
