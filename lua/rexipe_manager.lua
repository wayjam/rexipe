local cfg = rex.settings
local terminal = rexipe_terminal
local accent = rex.tui.style{ fg = "cyan", bold = true }
local highlight = rex.tui.style{ bg = "#22445d", fg = "#ffffff", bold = true }
local warn = rex.tui.style{ fg = "yellow", bold = true }
local muted = rex.tui.style{ dim = true }
local success = rex.tui.style{ fg = "green" }
local failure = rex.tui.style{ fg = "red", bold = true }
local strong = rex.tui.style{ bold = true }
local state_styles = {installed = success, current = success, disabled = muted, missing = failure,
  ["needs build"] = warn, ["update available"] = accent, pinned = accent}
local filters = { "all", "needs build", "disabled", "pinned", "missing", "updates" }
local daemon_labels = {running = "running", stopped = "stopped", not_configured = "not set up", unknown = "unknown"}
local daemon_styles = {running = success, stopped = warn, not_configured = muted, unknown = warn}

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

local history_limit = 500

local function log(c, text, stream, id)
  local history = c.log
  history.last = history.last + 1
  if #text > 2048 then
    local cut = 2049
    while text:byte(cut) >= 128 and text:byte(cut) < 192 do cut = cut - 1 end
    text = text:sub(1, cut - 1) .. " [truncated]"
  end
  history[history.last] = {text = text, stream = stream, id = id}
  history[history.last - history_limit] = nil
end

local function show_log(c)
  c.page = {kind = "log", follow = true, top = 1}
end

local function describe(p)
  local daemon = p.daemon and (daemon_labels[p.daemon.state] .. " (" .. (p.daemon.owner == "external" and "external" or "rexipe-managed") .. ")") or "not declared"
  local state = status(p)
  local installed = p.installed and "installed" or "missing"
  local installation = installed .. (state == installed and "" or "  ·  " .. state)
  local lines = {
    "Install   " .. installation .. (p.transitive and "  dependency" or "") .. (p.editable and "" or "  read-only"),
    "Daemon    " .. daemon,
    "Source    " .. p.source, "Location  " .. p.plugin_dir,
    "Adapter   " .. (p.adapter or "unknown"), "Version   " .. (p.locked_version or p.version or "unversioned"),
    "Revision  " .. (p.locked_rev or "local"), "Requires  " .. (#p.deps > 0 and table.concat(p.deps, ", ") or "none"),
    "Blocks    " .. (#p.blocks > 0 and table.concat(p.blocks, ", ") or "none"),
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
    c.has_daemons = false
    local marks = {}
    for _, p in ipairs(result) do
      if p.daemon then c.has_daemons = true end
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
  if not notice then
    local build = write and args[1] == "build"
    c.log = {last = 0, title = build and "Build log" or "Activity"}
    if build then show_log(c) end
    log(c, build and "Starting approved build" or "> rexipe " .. table.concat(args, " "))
  end
  local function start()
    if c.closed or job.cancelled then return end
    local argv = {cfg.rexipe_bin}
    if write and not terminal then argv[#argv+1] = "--manager-write" end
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
        elseif e.event == "output_line" then log(c, e.line, e.stream, e.id)
        elseif e.event == "stage_done" then log(c, e.id .. "  " .. e.detail) end
      end
      pending = pending:sub(start)
      if not c.closed and c.page.kind == "log" and start > 1 then self:redraw() end
    end
    local function stderr(chunk) detail = (detail .. chunk):sub(-512) end
    local function finish(result, err)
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
      if not notice or not valid or not final.ok then
        log(c, c.status, valid and final.ok and "ok" or "error")
      end
      if write then
        if c.page.kind ~= "log" then list(c) end
        if valid and final.ok then c.marks = {} end
        run(self, {"list"}, false, c.status)
      elseif valid and final.result then
        if args[1] == "list" then c.list_error = nil end
        accept(self, job, final.result)
      elseif args[1] == "list" then
        c.list_error = c.status
        c.plugins = {}; filter(self)
      end
      self:redraw()
    end
    local handle, err
    if terminal then
      handle, err = terminal.start(argv, not not write, output, stderr, finish)
      job.handle = handle
      if not handle then finish(nil, err) end
    else
      handle, err = rex.exec.start(argv, {
        stdout = output, stderr = stderr,
        env = cfg.rex_bin and {REXIPE_REX_BIN = cfg.rex_bin} or nil,
      })
      job.handle = handle
      if handle then
        local result
        result, err = handle:wait()
        finish(result, err)
      else finish(nil, err) end
    end
  end
  if terminal then start() else rex.after(0.01, start) end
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
  query("v", "Managed service status", {"service", "status"})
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
  if k == "ctrl+c" or (k == "q" and view.kind ~= "search" and view.kind ~= "add") then
    self:close()
    return
  end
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
    elseif event.text then view.text = view.text .. event.text:gsub("%c", "") end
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
    if view.kind ~= "list" or view.details then list(c)
    elseif next(c.marks) then c.marks = {}
    elseif s.query ~= "" or s.filter ~= 1 then s.query, s.filter = "", 1; filter(self)
    else self:close() end
    return
  end
  if view.kind == "log" then
    if k == "G" or k == "end" or k == "l" then view.follow = true
    elseif k == "g" or k == "home" then view.follow, view.top, view.anchor = false, 1, nil
    elseif k == "space" then view.follow = not view.follow
    elseif delta ~= 0 then view.follow, view.top = false, view.top + delta end
    view.paused_at = not view.follow and (view.paused_at or c.log.last) or nil
    return
  end
  if k == "tab" and view.kind == "list" and c.wide and c.rows[c.index] then
    view.details = not view.details
    view.offset = 0
    return
  end
  if delta ~= 0 then
    if view.kind == "list" and not view.details then select_row(self, c.index + delta)
    else view.offset = math.max(0, view.offset + delta) end
    return
  end
  if k == "l" then show_log(c); return end
  if c.job then return end
  local p = c.rows[c.index]
  if k == "enter" and p then page(c, p.id, describe(p))
  elseif k == "/" then c.page = {kind="search", text=s.query, previous=s.selected}
  elseif k == "f" then list(c); s.filter = s.filter % #filters + 1; filter(self)
  elseif k == "space" and p and p.editable and not cfg.lockfile_readonly then
    c.marks[p.id] = not c.marks[p.id] or nil
  elseif k == "?" or k == "h" then
    local lines = {"q  Close Manager    Esc  Back / reset", "j/k or arrows  Move    Enter  Details    /  Search    f  Filter", "Space  Mark for removal    Tab  Focus details    l  Activity", "c  Cancel query. Confirmed writes continue after closing."}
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

local function clip(text, width)
  text = text:gsub("%c", " ")
  if #text <= width then return text end
  local used = 0
  for i in text:gmatch("()[^\128-\191]") do
    used = used + (text:byte(i) < 128 and 1 or 2)
    if used >= width then return text:sub(1, i-1) .. "~" end
  end
  return text
end

local stream_styles = {stderr = warn, error = failure, ok = success}

local function draw_log(c, frame, height)
  local v, history, width = c.page, c.log, frame.width
  local first = math.max(1, history.last - history_limit + 1)
  local total, before = 0, 0
  for i = first, history.last do
    local entry = history[i]
    if entry.width ~= width then
      local prefix = entry.id and (entry.stream .. "  " .. entry.id .. "  ") or ""
      entry.rows = wrap({prefix .. entry.text}, width-2)
      entry.width = width
    end
    if i == v.anchor then before = total end
    total = total + #entry.rows
  end
  local bottom = math.max(1, total-height+1)
  if v.anchor and not v.follow then
    if v.anchor < first then v.top = 1
    else v.top = before + math.min(v.within, #history[v.anchor].rows) + v.top - v.previous end
  end
  v.top = v.follow and bottom or math.max(1, math.min(v.top, bottom))
  local skip, shown = v.top-1, 0
  for i = first, history.last do
    local entry = history[i]
    if skip < #entry.rows then
      if shown == 0 then v.anchor, v.within, v.previous = i, skip+1, v.top end
      for j = skip+1, #entry.rows do
        local text = entry.rows[j]
        local style = stream_styles[entry.stream]
        if entry.id and j == 1 then
          local n = #entry.stream
          frame:print(2, 3+shown, (style or accent)(text:sub(1,n)), text:sub(n+1))
        else
          frame:print(2, 3+shown, style and style(text) or text)
        end
        shown = shown+1
        if shown == height then break end
      end
      if shown == height then break end
      skip = 0
    else
      skip = skip - #entry.rows
    end
  end
  frame:print(2, 2, strong(history.title), "   ", v.follow and success("Follow") or warn("Paused"))
  local position = string.format("%d-%d / %d", v.top, v.top+shown-1, total)
  if v.paused_at and history.last > v.paused_at then
    position = position .. "   +" .. (history.last-v.paused_at) .. " new"
  end
  if first > 1 then position = position .. "   " .. (first-1) .. " older entries dropped" end
  frame:print(2, height+3, muted(clip(position, width-2)))
end

local function draw_list(self, frame, height)
  local c, s, w = self.cache, self.state, frame.width
  local v, selected = c.page, c.rows[c.index]
  c.wide = w >= 100 and selected ~= nil
  if not c.wide then v.details = nil end
  local left = c.wide and math.min(62, math.floor(w*0.48)) or w
  local count = 0
  for _ in pairs(c.marks) do count = count + 1 end
  local query = v.kind == "search" and v.text .. "_" or s.query
  local summary = filters[s.filter] .. "   " .. #c.rows .. "/" .. #c.plugins
  if count > 0 then summary = summary .. "   " .. count .. " marked" end
  if query ~= "" then summary = summary .. "   /" .. query end
  frame:print(2, 2, accent(clip(summary, left-2)))
  if not selected then
    local title, body
    if c.job then title = "Loading plugins…"
    elseif c.list_error then
      title, body = "Unable to load plugins", c.list_error
    elseif #c.plugins > 0 then
      title, body = "No matches", "Esc clears the search and status filter."
    else
      title = "No plugins yet"
      body = (cfg.config_readonly or cfg.lockfile_readonly)
        and "Edit the managed configuration, then sync."
        or "Press a to add a plugin."
    end
    frame:print(2, 4, (c.list_error and failure or strong)(clip(title, w-2)))
    if body and height > 2 then
      for i, row in ipairs(wrap({body}, w-2)) do
        if i > height-2 then break end
        frame:print(2, i+4, muted(row))
      end
    end
    return
  end
  local show_daemon = c.has_daemons and left >= 46
  local name_width = math.min(22, math.max(6, left-25-(show_daemon and 12 or 0)))
  local state_x = name_width + 9
  local daemon_x = state_x + 18
  local value_x = daemon_x + (show_daemon and 12 or 0)
  local show_value = left-value_x >= 6
  local start = height >= 5 and 4 or 3
  if start == 4 then
    frame:print(7, 3, muted("PLUGIN"))
    frame:print(state_x, 3, muted(clip("STATUS", left-state_x+1)))
    if show_daemon then frame:print(daemon_x, 3, muted("DAEMON")) end
    if show_value then frame:print(value_x, 3, muted("VERSION")) end
  end
  local visible = height+3-start
  local first = math.max(1, math.min(c.index-math.floor(visible/2), #c.rows-visible+1))
  for i=0,visible-1 do
    local p = c.rows[first+i]
    if not p then break end
    local active = p == selected
    local prefix = (active and "> " or "  ") .. (c.marks[p.id] and "[x] " or "    ")
    local name = prefix .. clip(p.id, name_width)
    local state = status(p)
    local label = clip(state, math.min(17, left-state_x+1))
    local daemon = p.daemon and daemon_labels[p.daemon.state] or "-"
    local version = p.locked_version or p.version or (p.source:match("^path:") and "local" or "-")
    local value = show_value and clip(version, left-value_x+1) or ""
    local y = start + i
    if active then
      local row = name .. string.rep(" ", state_x-1-#name) .. label
      if show_daemon then row = row .. string.rep(" ", daemon_x-1-#row) .. daemon end
      if show_value then row = row .. string.rep(" ", value_x-1-#row) .. value end
      frame:print(1, y, highlight(row .. string.rep(" ", math.max(0, left-#row))))
    else
      frame:print(1, y, name)
      frame:print(state_x, y, (state_styles[state] or strong)(label))
      if show_daemon then frame:print(daemon_x, y, (p.daemon and daemon_styles[p.daemon.state] or muted)(daemon)) end
      if show_value then frame:print(value_x, y, muted(value)) end
    end
  end
  if not c.wide then return end
  local x, width = left+4, w-left-4
  local rows = wrap(describe(selected), width)
  v.offset = v.details and math.min(v.offset, math.max(0, #rows-height)) or 0
  local border = v.details and accent or muted
  for y=2,height+2 do frame:print(left+2, y, border("│")) end
  frame:print(x, 2, border("Details"), "   ", strong(clip(selected.id, width-10)))
  for i=1,height do
    local row = rows[v.offset+i]
    if not row then break end
    if row:sub(1,10):match("^%a+ +$") then
      frame:print(x, i+2, muted(row:sub(1,10)), row:sub(11))
    else frame:print(x, i+2, row) end
  end
end

local function draw(self, frame)
  local c, w, h = self.cache, frame.width, frame.height
  local v = c.page
  local function line(y, text, style)
    if y >= 1 and y <= h then frame:print(1, y, style and style(text) or text) end
  end
  if h < 6 or w < 20 then line(1, clip("q Close   Resize", w), warn); return end
  local height = h - 4
  local title = c.status == "list" and "Plugins" or c.status
  frame:print(2, 1, accent("REXIPE"), "   ", strong(clip(title, w-11)))
  local hint
  local editing = v.kind == "add" or v.kind == "search"
  if v.kind == "log" then
    draw_log(c, frame, height)
    hint = w >= 56 and " Esc Back   j/k Scroll   Space Pause/Follow   g Top   G End" or " Esc Back   G Follow   j/k Scroll"
  elseif v.lines then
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
    draw_list(self, frame, height)
    local footer = cfg.lockfile_readonly and " Locked   r Refresh   o Updates   d Doctor   s Sync" or " r Refresh   o Updates   d Doctor   s Sync   l Activity"
    if not cfg.config_readonly and not cfg.lockfile_readonly then footer = " a Add plugin  " .. footer end
    if c.job then footer = c.job.write and " Writing continues if closed   l Activity" or " c Cancel query   l Activity" end
    line(h-1, clip(footer,w), muted)
    if v.kind == "search" then hint = " Enter Apply   Esc Cancel"
    elseif v.details then hint = " Tab List   j/k Scroll details   Enter Expand   Esc Back"
    elseif w < 60 then hint = " ? Keys   / Find   Enter Info   f Filter"
    else hint = " ? Actions   / Search   f Filter   Enter Details   j/k Move" .. (c.wide and "   Tab Focus details" or "") end
  end
  line(h, clip((editing and "" or " q Close  ") .. hint,w), accent)
end

local manager = {
  name = "com.rexipe.manager", title = "Plugin Manager",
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

if terminal then return manager end
rex.block_type(manager)
