-- rexipe Manager — Pure Lua 5.1 SDUI Thin Shell for Rex 1.1 Native Blocks
-- Renders semantic ViewTree (v1) streamed over NDJSON from `rexipe manager --stdio`.

local cfg = rex.settings
local styles = {
  default = rex.tui.style{},
  accent  = rex.tui.style{ fg = "cyan", bold = true },
  muted   = rex.tui.style{ dim = true },
  ok      = rex.tui.style{ fg = "green" },
  warn    = rex.tui.style{ fg = "yellow", bold = true },
  danger  = rex.tui.style{ fg = "red", bold = true },
  strong  = rex.tui.style{ bold = true },
}
local highlight = rex.tui.style{ bg = "#22445d", fg = "#ffffff", bold = true }
local VERSION = 1
local MAX_INPUT_BYTES, MAX_FRAME_BYTES = 65536, 8 * 1024 * 1024
local filters = { "all", "needs_build", "disabled", "pinned", "missing", "outdated" }

local function tone_style(tone)
  return styles[tone or "default"] or styles.default
end

local function clip(text, width)
  if width <= 0 then return "" end
  text = tostring(text or ""):gsub("%c", " ")
  if #text <= width then return text end
  local used = 0
  for i in text:gmatch("()[^\128-\191]") do
    used = used + (text:byte(i) < 128 and 1 or 2)
    if used >= width then return text:sub(1, i - 1) .. "~" end
  end
  return text
end


local function stop_worker(self)
  local c = self.cache
  local worker = c.worker
  c.worker, c.view, c.drawn = nil, nil, nil
  if worker and worker.handle then worker.handle:close_stdin() end
end

local function fail(self, worker, message)
  if self.cache.worker ~= worker then return end
  stop_worker(self)
  local handle = worker.handle
  if handle and handle:running() then
    rex.after(1, function() if handle:running() then handle:kill() end end)
  end
  self.cache.failure = tostring(message):gsub("%c", " "):sub(1, 1024)
  self:redraw()
end

local function send(self, payload)
  local worker = self.cache.worker
  if not worker or not worker.handle then return nil, "Manager worker unavailable" end
  local ok, line = pcall(rex.json.encode, payload)
  if not ok or not line then return nil, "Cannot encode manager input" end
  if #line >= MAX_INPUT_BYTES then return nil, "Manager input exceeds 64 KiB" end
  local written, err = worker.handle:write(line .. "\n")
  if not written then
    fail(self, worker, err or "Worker input closed")
    return nil, self.cache.failure
  end
  return true
end

local function send_viewport(self)
  local c, s = self.cache, self.state
  local worker = c.worker
  if not worker or not worker.handle or not c.w then return end
  local msg = { op = "resize", width = c.w, height = c.h }
  if not worker.initialized then
    msg.op, msg.version = "init", VERSION
    msg.state = { filter = s.filter, query = s.query, selected = s.selected, build_review = s.build_review }
    worker.initialized = true
    rex.after(5, function()
      if c.worker == worker and not c.view then fail(self, worker, "Worker startup timed out") end
    end)
  end
  local sent, err = send(self, msg)
  if not sent then fail(self, worker, err) end
end

local function receive(self, worker, msg)
  local c, s = self.cache, self.state
  if msg.op == "error" then
    fail(self, worker, msg.message or "Worker error")
  elseif not worker.ready then
    if msg.op ~= "ready" or msg.version ~= VERSION then
      local detail = (msg.op == "ready" and msg.version) and ("block v" .. tostring(VERSION) .. ", worker v" .. tostring(msg.version)) or tostring(msg.op)
      fail(self, worker, "Incompatible manager protocol (" .. detail .. "). Run 'rexipe sync' to update.")
    else
      worker.ready = true
    end
  elseif msg.op == "render" and type(msg.view) == "table" and type(msg.revision) == "number" then
    c.view = msg
  elseif msg.op == "state" and type(msg.state) == "table" then
    s.filter, s.query, s.selected = msg.state.filter, msg.state.query, msg.state.selected
    s.build_review = msg.state.build_review
  elseif msg.op == "close" then
    stop_worker(self)
    self:close()
  else
    fail(self, worker, "Invalid manager response")
  end
end

local function start_worker(self)
  local c = self.cache
  local worker = {}
  c.worker, c.failure = worker, nil
  local argv = {
    cfg.rexipe_bin,
    "--config", cfg.config_path,
    "--lockfile", cfg.lockfile_path,
    "--data-dir", cfg.data_dir,
    "manager", "--stdio",
  }
  local fragments, bytes, stderr = {}, 0, ""
  local function on_stdout(chunk)
    if c.worker ~= worker then return end
    local previous, pos = c.view, 1
    while pos <= #chunk do
      local nl = chunk:find("\n", pos, true)
      local finish = nl and nl - 1 or #chunk
      bytes = bytes + finish - pos + 1
      if bytes > MAX_FRAME_BYTES then return fail(self, worker, "Worker response exceeds 8 MiB") end
      fragments[#fragments + 1] = chunk:sub(pos, finish)
      if not nl then break end
      local line = #fragments == 1 and fragments[1] or table.concat(fragments)
      fragments, bytes, pos = {}, 0, nl + 1
      local ok, msg = pcall(rex.json.decode, line)
      if not ok or type(msg) ~= "table" then return fail(self, worker, "Invalid worker JSON") end
      receive(self, worker, msg)
      if c.worker ~= worker then return end
    end
    if previous ~= c.view then self:redraw() end
  end
  -- Rex ends commands when their callback returns. Wait in a timer coroutine so
  -- the block can keep accepting keys and drawing while this worker is alive.
  rex.after(0.01, function()
    if c.worker ~= worker then return end
    local ok, handle, err = pcall(rex.exec.start, argv, {
      stdin = true,
      timeout = 86400,
      stdout = on_stdout,
      stderr = function(chunk) stderr = (stderr .. chunk):sub(-1024) end,
      env = cfg.rex_bin and { REXIPE_REX_BIN = cfg.rex_bin } or nil,
    })
    if not ok or not handle then return fail(self, worker, err or handle or "Cannot start worker") end
    worker.handle = handle
    send_viewport(self)
    local result, wait_err = handle:wait()
    if c.worker ~= worker then return end
    local reason = result and (result.timed_out and "timed out" or result.signal or result.code) or wait_err
    fail(self, worker, "Worker exited (" .. tostring(reason) .. ") " .. stderr)
  end)
end

local function method(name, field)
  local schema = { type = "object", additionalProperties = false }
  if field then
    schema.properties = { [field] = { type = "string" } }
    schema.required = { field }
  end
  local function run(self, args)
    args = args or {}
    if type(args) ~= "table" then return nil, "Expected an object" end
    for k in pairs(args) do
      if k ~= field then return nil, "Unexpected argument " .. tostring(k) end
    end
    if field then
      local value = args[field]
      if type(value) ~= "string" then return nil, "Expected a string for " .. field end
      if (field == "id" or field == "source") and not value:find("%S") then return nil, "Expected a nonempty " .. field end
      if #value > 4096 or value:find("%c") then return nil, "Invalid " .. field end
    end
    local worker = self.cache.worker
    if not worker or not worker.ready then return nil, "Manager worker unavailable" end
    local sent, err = send(self, { op = "call", method = name, args = args })
    if not sent then return nil, err end
    return { queued = true }
  end
  return { args = schema, run = run }
end

local function draw_table(node, frame, x, y, w, h)
  frame:print(x + 1, y, styles.accent(clip(node.summary, w - 2)))
  if node.empty then
    if h >= 3 then frame:print(x + 1, y + 2, styles.strong(clip(node.empty.title, w - 2))) end
    if h >= 4 then frame:print(x + 1, y + 3, styles.muted(clip(node.empty.detail, w - 2))) end
    return
  end
  frame:print(x, y + 1, styles.muted(node.headers))
  for i, row in ipairs(node.rows) do
    if i > h - 2 then break end
    local prefix = (row.selected and "> " or "  ") .. (row.marked and "[x] " or "    ")
    local parts = {row.selected and highlight(prefix) or prefix}
    for idx, cell in ipairs(row.cells) do
      if idx > 1 then parts[#parts + 1] = row.selected and highlight(" ") or " " end
      local style = row.selected and highlight or tone_style(cell.tone)
      parts[#parts + 1] = style(cell.text)
    end
    frame:print(x, y + 1 + i, unpack(parts))
  end
end

local function draw_lines(lines, frame, x, y, h)
  for i, row in ipairs(lines) do
    if i >= h then break end
    local parts = {}
    for _, span in ipairs(row.spans) do parts[#parts + 1] = tone_style(span.tone)(span.text) end
    if #parts > 0 then frame:print(x + 1, y + i, unpack(parts)) end
  end
end

local function draw_node(node, frame, x, y, w, h)
  if not node or h <= 0 or w <= 0 then return end
  if node.kind == "split" then
    local left_w = node.left_width
    draw_node(node.left, frame, x, y, left_w, h)
    local divider = (node.focus == "right" and styles.accent or styles.muted)("│")
    for row = y, y + h - 1 do frame:print(x + left_w, row, divider) end
    draw_node(node.right, frame, x + left_w + 1, y, w - left_w - 1, h)
  elseif node.kind == "table" then
    draw_table(node, frame, x, y, w, h)
  elseif node.kind == "kv_list" then
    frame:print(x + 1, y, styles.strong(clip(node.title, w - 2)))
    draw_lines(node.lines, frame, x, y, h)
  elseif node.kind == "log_view" then
    local badge = node.follow and "Follow" or (node.paused_new > 0 and ("Paused · +" .. node.paused_new .. " new") or "Paused")
    if node.dropped > 0 then badge = badge .. " · " .. node.dropped .. " dropped" end
    frame:print(x + 1, y, styles.strong(clip(node.title .. " · " .. badge, w - 2)))
    draw_lines(node.lines, frame, x, y, h)
  elseif node.kind == "prompt" then
    frame:print(x + 1, y, styles.accent(clip(node.title or "", w - 2)))
    local val = (node.value and #node.value > 0) and (node.value .. "_") or (node.placeholder or "")
    frame:print(x + 1, y + 2, styles.muted((node.label or "") .. ": "), styles.strong(clip(val, w - 12)))
    frame:print(x + 1, y + 4, styles.muted(clip(node.help or "", w - 2)))
  elseif node.kind == "confirm" then
    frame:print(x + 1, y, styles.warn("Confirm  " .. clip(node.title, w - 11)))
    for i, line in ipairs(node.lines) do
      if i >= h then break end
      frame:print(x + 1, y + i, line)
    end
  end
end

local manager = {
  name = "com.rexipe.manager",
  title = "Plugin Manager",
  methods = {
    refresh = method("refresh"), outdated = method("outdated"), doctor = method("doctor"),
    services = method("services"), history = method("history"), select = method("select", "id"),
    filter = method("filter", "query"), add = method("add", "source"),
  },
  create = function(self)
    local s = self.state
    local filter = filters[s.filter] or s.filter
    s.filter = "all"
    for _, name in ipairs(filters) do if filter == name then s.filter = name end end
    if type(s.query) ~= "string" or #s.query > 4096 then s.query = "" end
    if type(s.selected) ~= "string" or #s.selected > 4096 then s.selected = nil end
    if type(s.build_review) ~= "string" or #s.build_review > 4096 then s.build_review = nil end
    start_worker(self)
    self:redraw()
  end,
  draw = function(self, frame)
    local c, w, h = self.cache, math.min(frame.width, 512), math.min(frame.height, 256)
    c.drawn = nil
    if w < 1 or h < 1 then return end
    if w ~= c.w or h ~= c.h then
      c.w, c.h = w, h
      send_viewport(self)
    end
    if c.failure then
      frame:print(1, 1, styles.danger(clip("Worker error: " .. c.failure, w)))
      if h > 1 then frame:print(1, 2, styles.accent(clip("q Close   r Retry", w))) end
      return
    end
    if h < 6 or w < 20 then
      frame:print(1, 1, styles.warn(clip("q Close   Resize", w)))
      return
    end
    local msg = c.view
    if not msg or msg.width ~= w or msg.height ~= h then
      frame:print(2, 1, styles.accent("REXIPE"), "   ", styles.muted("Loading..."))
      return
    end
    local v = msg.view
    local badge = v.readonly_badge and ("  [" .. v.readonly_badge .. "]") or ""
    frame:print(2, 1, styles.accent("REXIPE"), "   ", tone_style(v.status_tone)(clip((v.status or "") .. badge, w - 11)))
    local body_y = 2
    if v.action_bar then
      frame:print(2, body_y, styles.accent(clip(v.action_bar, w - 2)))
      body_y = body_y + 1
    end
    draw_node(v.body, frame, 1, body_y, w, h - body_y - 1)
    frame:print(2, h - 1, styles.muted(clip(v.footer or "", w - 2)))
    local hints = {}
    for _, hint in ipairs(v.hints or {}) do
      hints[#hints + 1] = hint.key .. " " .. hint.label
    end
    frame:print(2, h, styles.accent(clip(table.concat(hints, "   "), w - 2)))
    c.drawn = msg.revision
  end,
  key = function(self, event)
    local c, key = self.cache, event.key or ""
    local worker = c.worker
    if not worker or not worker.ready or not c.w or c.w < 20 or c.h < 6 then
      if key == "q" or key == "ctrl+c" then
        self:close()
      elseif key == "r" and c.failure then
        start_worker(self)
        self:redraw()
      end
      return
    end
    local sent, err = send(self, { op = "key", key = key, text = event.text, revision = c.drawn })
    if not sent then fail(self, worker, err) end
  end,
  close = stop_worker,
}

rex.block_type(manager)
