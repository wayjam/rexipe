local M = {}

function M.setup(ctx, opts)
  local greeting = (opts and opts.greeting) or "Hello from rexipe!"
  if type(rex) == "table" and type(rex.action) == "function" then
    rex.action({
      name = "hello_rex_greet",
      title = "Hello Rex",
      description = "Example action registered via rexipe native adapter",
      run = function()
        return { message = greeting, plugin_dir = ctx.plugin_dir }
      end,
    })
  end
end

function M.teardown(_ctx)
  -- Clean up any plugin-owned state before reload.
end

return M
