return function(ctx, opts, mod)
  local rp = require("rexipe")
  assert(rp == ctx.rexipe, "config hook ctx.rexipe mismatch")
  assert(rp.get("lib-core") ~= nil, "config hook can inspect loaded deps")
  mod.hook_ran = (opts.note or "") .. ":" .. ctx.id
end
