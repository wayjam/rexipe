local cfg = rex.settings
local accent = rex.tui.style{ fg = "cyan", bold = true }
local highlight = rex.tui.style{ bg = "#22445d", fg = "#ffffff", bold = true }
local warn = rex.tui.style{ fg = "yellow", bold = true }
local muted = rex.tui.style{ dim = true }
local filters = { "all", "needs build", "disabled", "pinned", "missing", "updates" }

local function status(p)
  if not p.enabled then return "disabled" end
  if not p.installed then return "missing" end
  if p.needs_build then return "needs build" end
  if p.pin then return "pinned" end
  if p.update then return p.update.outdated and "update available" or "current" end
  return p.dev and "dev" or "installed"
end

local function select_row(self, index)
  local c = self.cache
  c.index = math.max(1, math.min(#c.rows, index))
  local item = c.rows[c.index]
  if item then self.state.selected = item.id end
end

local function filter(self)
  local c, s = self.cache, self.state
  local query = (c.page.kind == "search" and c.page.text or s.query):lower()
  local index = 1
  c.rows = {}
  for _, p in ipairs(c.plugins) do
    local matches = s.filter == 1 or filters[s.filter] == status(p)
      or (s.filter == 4 and p.pin) or (s.filter == 6 and p.update and p.update.outdated)
    if matches and (p.id:lower():find(query, 1, true) or p.source:lower():find(query, 1, true)) then
      c.rows[#c.rows + 1] = p
      if p.id == s.selected then index = #c.rows end
    end
  end
  select_row(self, index)
end

local function list(c)
  c.page = {kind = "list"}
end

local function page(c, title, lines, args)
  c.page = {kind = args and "confirm" or "info", title = title, lines = lines, offset = 0, args = args}
end

local function log(c, line)
  if #c.log == 200 then table.remove(c.log, 1) end
  c.log[#c.log + 1] = line:sub(1, 2048)
end

local function describe(p)
  local lines = {
    "State     " .. status(p) .. (p.transitive and "  dependency" or "") .. (p.editable and "" or "  read-only"),
    "Source    " .. p.source, "Location  " .. p.plugin_dir,
    "Adapter   " .. (p.adapter or "unknown"), "Version   " .. (p.locked_version or p.version or "unversioned"),
    "Revision  " .. (p.locked_rev or "local"), "Requires  " .. table.concat(p.deps, ", "),
    "Blocks    " .. table.concat(p.blocks, ", "), "Service   " .. (p.has_service and "available" or "none"),
  }
  if p.build_cmd then lines[#lines+1] = "Build     " .. p.build_cmd end
  if p.update then
    lines[#lines+1] = "Latest    " .. (p.update.latest_version or p.update.latest_rev or "current")
    for _, commit in ipairs(p.update.commits) do lines[#lines+1] = commit end
  end
  return lines
end

local function accept(self, job, result)
  local c = self.cache
  if job.args[1] == "list" then
    c.plugins = result
    local marks = {}
    for _, p in ipairs(result) do
      if p.editable and c.marks[p.id] then marks[p.id] = true end
    end
    c.marks = marks
    filter(self)
  elseif job.args[1] == "outdated" then
    local updates = {}
    for _, u in ipairs(result) do updates[u.id] = u end
    for _, p in ipairs(c.plugins) do p.update = updates[p.id] end
    filter(self)
  elseif job.args[1] == "doctor" then
    local lines = result.issues
    for _, bin in ipairs(result.missing_bins) do lines[#lines+1] = "Missing command: " .. bin end
    if #lines == 0 then lines[1] = "No issues found" end
    page(c, "Diagnostics", lines)
  elseif job.args[1] == "build" then
    if #result.entries == 0 then c.status = "Nothing to build"; return end
    local lines = {"Commands run with your permissions. External effects cannot be rolled back."}
    for _, e in ipairs(result.entries) do
      lines[#lines+1] = e.id .. "  " .. e.rev
      lines[#lines+1] = e.source
      lines[#lines+1] = "In " .. e.cwd
      lines[#lines+1] = "$ " .. e.cmd
    end
    local args = {"build", "--yes", "--expect-plan", result.plan_hash}
    if result.force then args[#args+1] = "--force" end
    if result.target then args[#args+1] = result.target end
    page(c, "Build review", lines, args)
  elseif job.args[1] == "service" then
    local lines = {}
    for _, item in ipairs(result) do
      lines[#lines+1] = item.id .. "   " .. (item.active and "running" or item.installed and "stopped" or "not installed")
      lines[#lines+1] = item.unit_path
      lines[#lines+1] = table.concat(item.command, " ")
    end
    if #lines == 0 then lines[1] = "No services" end
    page(c, "Services", lines)
  elseif job.args[1] == "clean" then
    if #result.removed_dirs == 0 then c.status = "No unused checkouts"; return end
    local args = {"clean"}
    for _, dir in ipairs(result.removed_dirs) do
      args[#args+1] = "--expect-dir"
      args[#args+1] = dir
    end
    page(c, "Delete unused checkouts", result.removed_dirs, args)
  end
end

local function run(self, args, write, notice)
  local c = self.cache
  local job = {args = args, write = write}
  c.job, c.status = job, args[1] .. "..."
  if not notice then c.log = {} end
  log(c, "> rexipe " .. table.concat(args, " "))
  rex.after(0.01, function()
    if c.closed or job.cancelled then return end
    local argv = {cfg.rexipe_bin}
    if write then argv[#argv+1] = "--manager-write" end
    for _, v in ipairs({"--config", cfg.config_path, "--lockfile", cfg.lockfile_path, "--data-dir", cfg.data_dir, "--json-events"}) do argv[#argv+1] = v end
    for _, v in ipairs(args) do argv[#argv+1] = v end
    local pending, final, detail, invalid = "", nil, "", false
    local function output(chunk)
      pending = pending .. chunk
      local start = 1
      while true do
        local stop = pending:find("\n", start, true)
        if not stop then break end
        local ok, e = pcall(rex.json.decode, pending:sub(start, stop-1))
        start = stop + 1
        if not ok or type(e) ~= "table" or e.v ~= 1 or final then
          invalid = true
        elseif e.event == "finished" then final = e
        elseif e.event == "stage_start" and not c.closed then
          c.status = e.stage .. "  " .. e.id
          log(c, c.status)
          self:redraw()
        elseif e.event == "output_line" then log(c, e.stream .. "  " .. e.line)
        elseif e.event == "stage_done" then log(c, e.id .. "  " .. e.detail) end
      end
      pending = pending:sub(start)
      if not c.closed and c.page.lines == c.log then self:redraw() end
    end
    local handle, err = rex.exec.start(argv, {
      stdout = output, stderr = function(chunk) detail = (detail .. chunk):sub(-512) end,
    })
    job.handle = handle
    local result
    if handle then result, err = handle:wait() end
    if c.closed then return end
    c.job = nil
    if job.cancelled then c.status = "Cancelled"; log(c, c.status); self:redraw(); return end
    local valid = not invalid and final and result and pending == "" and final.ok == result.ok
    if not valid then
      c.status = tostring(err or (detail ~= "" and detail) or "Result unknown. Refresh before retrying.")
    elseif not final.ok then
      c.status = final.error.code .. "  " .. final.error.message
      if final.rollback then c.status = "Rollback " .. final.rollback.status .. "  " .. c.status end
      if final.post_commit then c.status = "Committed, cleanup failed  " .. c.status end
    else
      c.status = notice or (write and (args[1] .. " complete") or args[1])
    end
    log(c, c.status)
    if write then
      if c.page.lines ~= c.log then list(c) end
      if valid and final.ok then c.marks = {} end
      run(self, {"list"}, false, c.status)
    elseif valid and final.result then
      accept(self, job, final.result)
    elseif args[1] == "list" then
      c.plugins = {}; filter(self)
    end
    self:redraw()
  end)
end

local function actions(self)
  local c = self.cache
  local p = c.rows[c.index]
  local items = {}
  local function add(key, label, fn)
    items[#items+1] = {key = key, label = label, run = fn}
  end
  local function confirm(key, title, args, lines)
    add(key, title, function() page(c, title, lines or {table.concat(args, " ")}, args) end)
  end
  local function query(key, title, args)
    add(key, title, function() list(c); run(self, args) end)
  end
  query("r", "Refresh list", {"list"})
  query("o", "Check updates", {"outdated"})
  query("d", "Diagnostics", {"doctor"})
  query("v", "Service status", {"service", "status"})
  local locked = cfg.lockfile_readonly or cfg.config_readonly
  confirm("s", locked and "Sync locked" or "Sync plugins", locked and {"sync", "--locked"} or {"sync"})
  if not cfg.lockfile_readonly then
    if not cfg.config_readonly then
      add("a", "Add plugin", function() c.page = {kind="add", text=""} end)
    end
    confirm("U", "Update all unpinned plugins", {"update"})
    query("B", "Review all pending builds", {"build", "--plan"})
    confirm("R", "Restore previous generation", {"rollback"}, {"Restore the previous manifest, lock and Git revisions.", "Configuration edits and build effects remain."})
    if p and p.editable then
      confirm("e", (p.enabled and "Disable " or "Enable ") .. p.id, {p.enabled and "disable" or "enable", p.id})
      confirm("p", (p.pin and "Unpin " or "Pin ") .. p.id, {p.pin and "unpin" or "pin", p.id})
    end
    local ids = {}
    for _, item in ipairs(c.plugins) do if c.marks[item.id] then ids[#ids+1] = item.id end end
    if #ids == 0 and p and p.editable then ids[1] = p.id end
    if #ids > 0 then
      local args = {"remove"}
      for _, id in ipairs(ids) do args[#args+1] = id end
      confirm("x", "Remove " .. #ids .. " plugin(s) and disable services", args, ids)
    end
    if p and p.enabled then
      if not p.pin and not p.dev and not p.source:match("^path:") then
        confirm("u", "Update " .. p.id, {"update", p.id}, {p.source, p.locked_rev or "Not locked", "Resolve latest matching revision at execution."})
      end
      if p.build_cmd then
        local args = {"build", p.id, "--plan"}
        if not p.needs_build then args[#args+1] = "--force" end
        query("b", "Review build for " .. p.id, args)
      end
    end
  end
  if p and p.has_service then
    if p.enabled then confirm("E", "Enable service " .. p.id, {"service", "enable", p.id}) end
    confirm("D", "Disable service " .. p.id, {"service", "disable", p.id})
  end
  query("C", "Preview unused checkouts", {"clean", "--dry-run"})
  return items
end

local function key(self, event)
  local c, s, k = self.cache, self.state, event.key
  local view = c.page
  local delta = (k == "j" or k == "down") and 1 or (k == "k" or k == "up") and -1 or 0
  if view.kind == "search" or view.kind == "add" then
    local search = view.kind == "search"
    if k == "esc" then
      list(c)
      if search then s.selected = view.previous end
    elseif k == "enter" then
      if search then s.query = view.text; list(c)
      elseif view.text:match("%S") then
        page(c, "Install plugin", {view.text, "Syncing may load this plugin's Lua code."}, {"add", "--", view.text})
      end
    elseif k == "backspace" then view.text = view.text:gsub("[\1-\127\194-\244][\128-\191]*$", "")
    elseif event.text then view.text = view.text .. event.text end
    if search then filter(self) end
    return
  end
  if view.kind == "confirm" then
    if k == "esc" or k == "n" then list(c)
    elseif k == "y" and view.reviewed then list(c); run(self, view.args, true)
    else view.offset = math.max(0, view.offset + delta) end
    return
  end
  if k == "c" and c.job and not c.job.write then
    c.job.cancelled = true
    if c.job.handle then c.job.handle:kill() else c.job = nil; c.status = "Cancelled" end
    return
  end
  if k == "esc" then
    if view.kind ~= "list" then list(c)
    elseif next(c.marks) then c.marks = {}
    else s.query, s.filter = "", 1; filter(self) end
    return
  end
  if delta ~= 0 then
    if view.kind == "list" then select_row(self, c.index + delta)
    else view.offset = math.max(0, view.offset + delta) end
    return
  end
  if k == "l" then
    page(c, "Activity", c.log)
    c.page.offset = math.huge
    return
  end
  if c.job then return end
  local p = c.rows[c.index]
  if k == "enter" and p then page(c, p.id, describe(p))
  elseif k == "/" then c.page = {kind="search", text=s.query, previous=s.selected}
  elseif k == "f" then list(c); s.filter = s.filter % #filters + 1; filter(self)
  elseif k == "space" and p and p.editable and not cfg.lockfile_readonly then
    c.marks[p.id] = not c.marks[p.id] or nil
  elseif k == "?" or k == "h" then
    local lines = {"j/k or arrows  Move    Enter  Details    Esc  Back / reset", "/  Search    f  Filter    Space  Mark for removal", "l  Activity    c  Cancel query"}
    for _, a in ipairs(actions(self)) do lines[#lines+1] = a.key .. "  " .. a.label end
    page(c, "Actions", lines)
  else
    for _, a in ipairs(actions(self)) do if a.key == k then a.run(); return end end
  end
end

local function wrap(lines, width)
  local rows = {}
  for _, line in ipairs(lines) do
    local text = line:gsub("%c", function(ch) return string.format("\\x%02x", ch:byte()) end)
    local pos, n = 1, 0
    for i in text:gmatch("()[^\128-\191]") do
      local cells = text:byte(i) < 128 and 1 or 2
      if n + cells > width then rows[#rows+1] = text:sub(pos,i-1); pos,n = i,0 end
      n = n + cells
    end
    rows[#rows+1] = text:sub(pos)
  end
  return rows
end

local function draw(self, frame)
  local c, s, w, h = self.cache, self.state, frame.width, frame.height
  local v = c.page
  local function line(y, text, style)
    if y >= 1 and y <= h then frame:print(1, y, style and style(text) or text) end
  end
  if h < 6 or w < 20 then line(1, "Resize Rexipe", warn); return end
  local height = h - 4
  line(1, " REXIPE   " .. c.status:gsub("%c", " "), accent)
  local hint
  if v.lines then
    local rows = wrap(v.lines, w - 2)
    v.offset = math.min(v.offset, math.max(0, #rows-height))
    v.reviewed = v.offset + height >= #rows
    local review = v.kind == "confirm"
    line(2, " " .. (review and "Confirm  " or "") .. v.title, review and warn or accent)
    for i=1,height do
      local row = rows[i+v.offset]
      if not row then break end
      line(i+2, " " .. row)
    end
    line(h-1, string.format(" %d / %d", math.min(#rows,v.offset+height), #rows), muted)
    if review then hint = v.reviewed and " y Confirm   n Cancel" or " j Scroll to review   n Cancel"
    else hint = " Esc Back   j/k Scroll   ? Actions" end
  elseif v.kind == "add" then
    line(2, " Add plugin", accent)
    local input = wrap({"Source   " .. v.text .. "_"}, w-2)
    local first = math.max(1, #input-height+1)
    for i=first,#input do line(3+i-first, " " .. input[i]) end
    line(h-1, " github:owner/repo, git:URL or path:/absolute/path", muted)
    hint = " Enter Review   Esc Cancel"
  else
    local query = v.kind == "search" and v.text .. "_" or s.query
    local count = 0
    for _ in pairs(c.marks) do count = count + 1 end
    line(2, " " .. filters[s.filter] .. "   " .. #c.rows .. "/" .. #c.plugins .. (count>0 and "   " .. count .. " marked" or "") .. (query ~= "" and "   /" .. query or ""), muted)
    local first = math.max(1, math.min(c.index-math.floor(height/2), #c.rows-height+1))
    for i=1,height do
      local idx = first+i-1
      local p = c.rows[idx]
      if not p then break end
      local prefix = (idx == c.index and "> " or "  ") .. (c.marks[p.id] and "[x] " or "    ")
      local cells = math.min(20, math.max(6, w - 25))
      local name = #p.id > cells and p.id:sub(1, cells-1) .. "~" or p.id
      local text = prefix .. name .. string.rep(" ", cells - #name + 2) .. string.format("%-17s", status(p)) .. (p.locked_version or p.source)
      line(i+2, text, idx == c.index and highlight or nil)
    end
    if #c.rows == 0 and not c.job then line(3, #c.plugins == 0 and " No plugins" or " No matches. Esc resets filters.") end
    local footer = cfg.lockfile_readonly and " Locked   r Refresh   o Updates   d Doctor   s Sync" or " r Refresh   o Updates   d Doctor   s Sync   l Activity"
    if c.job then footer = c.job.write and " Writing   l Activity" or " c Cancel query   l Activity" end
    line(h-1, footer, muted)
    hint = v.kind == "search" and " Enter Apply   Esc Cancel" or " ? Actions   / Search   f Filter   Enter Details   j/k Move"
  end
  line(h, hint, accent)
end

rex.block_type{
  name = "com.rexipe.manager", title = "Rexipe",
  create = function(self)
    local s, c = self.state, self.cache
    s.filter, s.query = s.filter or 1, s.query or ""
    c.plugins, c.rows, c.marks, c.index = {}, {}, {}, 1
    list(c)
    run(self, {"list"})
    self:redraw()
  end,
  draw = draw, key = key,
  close = function(self)
    local c = self.cache
    c.closed = true
    if c.job and not c.job.write and c.job.handle then c.job.handle:kill() end
  end,
}
