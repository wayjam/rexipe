local cfg = rex.settings

local function rows_for(command, result)
  local rows = {}
  if command == "doctor" then
    for _, issue in ipairs(result.issues) do rows[#rows + 1] = issue end
    for _, bin in ipairs(result.missing_bins) do rows[#rows + 1] = "Missing command: " .. bin end
    if #rows == 0 then rows[1] = "No issues found" end
  else
    for _, item in ipairs(result) do
      local status
      if command == "outdated" then
        status = item.pinned and "pinned" or item.outdated and "update available" or "current"
      else
        status = not item.enabled and "disabled" or not item.installed and "missing"
          or item.needs_build and "needs build" or item.pin and "pinned" or "installed"
      end
      rows[#rows + 1] = string.format("%-20s  %-18s  %s", item.id, status, item.source)
    end
    if #rows == 0 then rows[1] = "No plugins" end
  end
  return rows
end

local function run(self, command)
  local cache = self.cache
  if cache.busy then return end
  cache.busy, cache.status = true, command .. "..."
  rex.after(0.01, function()
    if cache.closed then return end
    local pending, final, detail = "", nil, ""
    local invalid = false
    local function output(chunk)
      pending = pending .. chunk
      local start = 1
      while true do
        local stop = pending:find("\n", start, true)
        if not stop then break end
        local ok, event = pcall(rex.json.decode, pending:sub(start, stop - 1))
        start = stop + 1
        if not ok or type(event) ~= "table" or event.v ~= 1 or final then
          invalid, detail = true, "Unsupported CLI output"
        elseif event.event == "finished" then
          final = event
        elseif event.event == "stage_start" and not cache.closed then
          cache.status = event.stage .. "  " .. event.id
          self:redraw()
        end
      end
      pending = pending:sub(start)
    end
    local handle, err = rex.exec.start({cfg.rexipe_bin, "--config", cfg.config_path,
      "--lockfile", cfg.lockfile_path, "--data-dir", cfg.data_dir, "--json-events", command}, {
      stdout = output, stderr = function(chunk) detail = (detail .. chunk):sub(-512) end,
    })
    cache.handle = handle
    local result
    if handle then result, err = handle:wait() end
    if cache.closed then return end
    cache.handle, cache.busy = nil, false
    if cache.cancelled then
      cache.cancelled, cache.status = nil, "Cancelled"
    elseif invalid or not final or not result or pending ~= "" or final.ok ~= result.ok then
      cache.status = err or (detail ~= "" and detail) or "Result unknown. Press r to refresh."
      cache.rows = {}
    else
      cache.status = final.ok and command or (final.error and final.error.message) or "Command failed"
      if final.result then
        cache.rows = rows_for(command, final.result)
        self.state.offset = math.min(self.state.offset, #cache.rows - 1)
      else
        cache.rows = {}
      end
    end
    self:redraw()
  end)
end

rex.block_type{
  name = "com.rexipe.manager",
  title = "Rexipe",
  create = function(self)
    self.state.offset = self.state.offset or 0
    self.cache.rows = {}
    run(self, "list")
  end,
  draw = function(self, frame)
    frame:print(1, 1, "rexipe    " .. tostring(self.cache.status))
    for i = 1, frame.height - 3 do
      local row = self.cache.rows[i + self.state.offset]
      if not row then break end
      frame:print(1, i + 2, row)
    end
    if frame.height > 2 then
      frame:print(1, frame.height, "j/k scroll   r list   o outdated   d doctor   c cancel")
    end
  end,
  key = function(self, event)
    local k = event.key
    if k == "j" and self.state.offset + 1 < #self.cache.rows then
      self.state.offset = self.state.offset + 1
    elseif k == "k" then
      self.state.offset = math.max(0, self.state.offset - 1)
    elseif k == "c" and self.cache.handle then
      self.cache.cancelled = true
      self.cache.handle:kill()
    elseif k == "r" then run(self, "list")
    elseif k == "o" then run(self, "outdated")
    elseif k == "d" then run(self, "doctor") end
  end,
  close = function(self)
    self.cache.closed = true
    if self.cache.handle then self.cache.handle:kill() end
  end,
}
