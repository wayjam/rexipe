-- rexipe native Rex UI actions (Command Palette + Floating Layer)
-- Pure Lua 5.1 compatible.
-- Note: rex.ui.pick and rex.ui.input must never be called inside pcall/xpcall.

local M = {}

local function trim(s)
  if type(s) ~= "string" then
    return ""
  end
  return (s:gsub("^%s+", ""):gsub("%s+$", ""))
end

local function short_rev(rev)
  if type(rev) ~= "string" or #rev == 0 then
    return ""
  end
  if #rev > 8 then
    return rev:sub(1, 8)
  end
  return rev
end

local function build_argv(runtime, subargs)
  local argv = { runtime.rexipe_bin or "rexipe" }
  if type(runtime.config_path) == "string" and #runtime.config_path > 0 then
    table.insert(argv, "--config")
    table.insert(argv, runtime.config_path)
  end
  if type(runtime.lockfile_path) == "string" and #runtime.lockfile_path > 0 then
    table.insert(argv, "--lockfile")
    table.insert(argv, runtime.lockfile_path)
  end
  if type(runtime.data_dir) == "string" and #runtime.data_dir > 0 then
    table.insert(argv, "--data-dir")
    table.insert(argv, runtime.data_dir)
  end
  for _, arg in ipairs(subargs) do
    table.insert(argv, arg)
  end
  return argv
end

local function execute(runtime, argv)
  if not runtime.use_session_exec then
    return rex.exec(argv, { timeout = 15 })
  end
  local res, err = rex.exec.session(argv, { timeout = 15 })
  if not res then
    return nil, err
  end
  if res.truncated or res.timed_out then
    return nil, res.timed_out and "rexipe timed out" or "rexipe output was truncated"
  end
  res.stdout = res.output
  res.stderr = res.output
  return res
end

local function strip_terminal_noise(text)
  if type(text) ~= "string" then
    return ""
  end
  local clean = text:gsub("\r", "")
  clean = clean:gsub("\27%[[0-9;?]*[ -/]*[@-~]", "")
  clean = clean:gsub("\27%][^\7\27]*[\7]", "")
  return clean
end

local function extract_json_document(text)
  local len = #text
  local pos = 1
  while pos <= len do
    local start_idx = text:find("[%{%[]", pos)
    if not start_idx then
      return nil
    end
    local at_line_start = (start_idx == 1) or (text:sub(start_idx - 1, start_idx - 1) == "\n")
    if at_line_start then
      local open_ch = text:sub(start_idx, start_idx)
      local close_ch = (open_ch == "{") and "}" or "]"
      local depth = 0
      local in_str = false
      local escaped = false
      local i = start_idx
      while i <= len do
        local ch = text:sub(i, i)
        if in_str then
          if escaped then
            escaped = false
          elseif ch == "\\" then
            escaped = true
          elseif ch == "\"" then
            in_str = false
          end
        else
          if ch == "\"" then
            in_str = true
          elseif ch == open_ch then
            depth = depth + 1
          elseif ch == close_ch then
            depth = depth - 1
            if depth == 0 then
              local candidate = text:sub(start_idx, i)
              local decoded = rex.json.decode(candidate)
              if decoded ~= nil then
                return decoded
              end
              break
            end
          end
        end
        i = i + 1
      end
    end
    pos = start_idx + 1
  end
  return nil
end

local function title_with_host(runtime, base)
  if type(runtime.host_label) == "string" and #runtime.host_label > 0 then
    return base .. " [" .. runtime.host_label .. "]"
  end
  return base
end

local function exec_json(runtime, subargs)
  local args_with_json = { "--json" }
  for _, arg in ipairs(subargs) do
    table.insert(args_with_json, arg)
  end
  local argv = build_argv(runtime, args_with_json)
  local res, err = execute(runtime, argv)
  if not res then
    return nil, err or "failed to execute rexipe", nil
  end
  if type(res.stdout) ~= "string" or #trim(res.stdout) == 0 then
    local msg = trim(res.stderr)
    if #msg == 0 then
      msg = "rexipe exited with code " .. tostring(res.code)
    end
    return nil, msg, res
  end
  local clean = strip_terminal_noise(res.stdout)
  local data, decode_err = rex.json.decode(clean)
  if data == nil then
    data = extract_json_document(clean)
  end
  if data == nil then
    return nil, decode_err or "failed to decode rexipe JSON output", res
  end
  return data, nil, res
end

local function run_in_layer(argv)
  local layout = rex.layout.block{
    flavor = "com.superlogical.terminal.shell",
    options = {
      command = argv,
      shell = "none",
      exit = { on_completion = false },
    },
  }
  local res, err = rex.session.new_layer{
    layout = layout,
    bounds = { 0.1, 0.15, 0.8, 0.7 },
  }
  if res == nil then
    res, err = rex.session.new_window{ layout = layout }
  end
  if res == nil then
    error(err or "failed to open terminal for rexipe", 0)
  end
  return res
end

local function open_dir_window(dir)
  local layout = rex.layout.block{
    flavor = "com.superlogical.terminal.shell",
    options = {
      cwd = dir,
    },
  }
  local res, err = rex.session.new_window{ layout = layout }
  if res == nil then
    error(err or "failed to open plugin directory", 0)
  end
  return res
end

local function format_plugin_detail(item)
  if not item.enabled then
    return "disabled"
  end
  if not item.installed then
    return item.dev and "dev · not installed" or "not installed"
  end
  local parts = {}
  if item.dev then
    table.insert(parts, "dev")
  end
  if item.transitive then
    table.insert(parts, "transitive")
  end
  if item.needs_build then
    table.insert(parts, "needs build")
  end
  if not item.dev then
    local ver = item.locked_version
    if type(ver) ~= "string" or #ver == 0 then
      ver = short_rev(item.locked_rev)
    end
    if #ver == 0 then
      ver = "local"
    end
    if item.pin then
      ver = "pinned " .. ver
    end
    table.insert(parts, ver)
  end
  return table.concat(parts, " · ")
end

local function is_local_item(item)
  return item.dev == true or (type(item.source) == "string" and item.source:sub(1, 5) == "path:")
end

local function run_sync(runtime)
  if runtime.config_readonly then
    return run_in_layer(build_argv(runtime, { "sync", "--locked" }))
  end
  return run_in_layer(build_argv(runtime, { "sync" }))
end

local function run_sync_dry_run(runtime)
  local args = { "sync", "--dry-run" }
  if runtime.config_readonly then
    table.insert(args, "--locked")
  end
  local report = exec_json(runtime, args)
  if not report or type(report.planned) ~= "table" then
    return run_in_layer(build_argv(runtime, args))
  end

  local items = {
    {
      id = "__run_sync__",
      title = runtime.config_readonly and "Run Sync (Locked)" or "Run Sync Now",
      subtitle = tostring(#(report.synced or {})) .. " active, " .. tostring(#(report.skipped or {})) .. " skipped",
      icon = "terminal",
    },
  }
  for _, entry in ipairs(report.planned) do
    table.insert(items, {
      id = "plan:" .. tostring(entry.id),
      title = tostring(entry.id),
      subtitle = tostring(entry.detail or ""),
      icon = "package",
      detail = tostring(entry.action or ""),
    })
  end

  local choice = rex.ui.pick{
    title = title_with_host(runtime, "Sync Preview (Dry Run)"),
    placeholder = "Inspect planned changes or run sync...",
    items = items,
  }
  if choice == "__run_sync__" then
    return run_sync(runtime)
  end
end

local function run_add(runtime)
  local source = rex.ui.input{
    title = title_with_host(runtime, "Install Rex Plugin"),
    placeholder = "github:owner/repo, git:https://..., or path:./dir",
    confirm = "Next",
  }
  if source == nil then
    return
  end
  source = trim(source)
  if #source == 0 then
    return
  end

  local version = rex.ui.input{
    title = "Version Constraint (optional)",
    placeholder = "^1.0, main, or leave empty for default",
    confirm = "Install",
  }
  if version == nil then
    return
  end
  version = trim(version)

  local subargs = { "add", source }
  if #version > 0 then
    table.insert(subargs, "--version")
    table.insert(subargs, version)
  end
  return run_in_layer(build_argv(runtime, subargs))
end

local function run_update(runtime, target_id)
  if type(target_id) == "string" and #target_id > 0 then
    return run_in_layer(build_argv(runtime, { "update", target_id }))
  end

  local plugins, err = exec_json(runtime, { "list" })
  if not plugins then
    error(err, 0)
  end

  local items = {
    {
      id = "__all__",
      title = "Update All Plugins",
      subtitle = "Fetch and resolve all unpinned remote plugins",
      icon = "package",
    },
  }
  for _, item in ipairs(plugins) do
    if item.enabled and not item.pin and not is_local_item(item) then
      table.insert(items, {
        id = item.id,
        title = item.id,
        subtitle = item.source,
        icon = "package",
        detail = format_plugin_detail(item),
      })
    end
  end

  local choice = rex.ui.pick{
    title = title_with_host(runtime, "Update Rex Plugins"),
    placeholder = "Choose a plugin or Update All...",
    items = items,
  }
  if choice == nil then
    return
  end
  if choice == "__all__" then
    return run_in_layer(build_argv(runtime, { "update" }))
  end
  return run_in_layer(build_argv(runtime, { "update", choice }))
end

local function has_build_cmd(item)
  return type(item.build_cmd) == "string" and #trim(item.build_cmd) > 0
end

local function run_build_for_plugin(runtime, plugin_id, build_cmd)
  local cmd_text = build_cmd
  if type(cmd_text) ~= "string" or #trim(cmd_text) == 0 then
    local plugins = exec_json(runtime, { "list" })
    if type(plugins) == "table" then
      for _, item in ipairs(plugins) do
        if item.id == plugin_id and has_build_cmd(item) then
          cmd_text = item.build_cmd
          break
        end
      end
    end
  end

  local cmd_subtitle = (type(cmd_text) == "string" and #trim(cmd_text) > 0)
    and ("Command: " .. cmd_text)
    or "Execute build command in a floating terminal"

  local confirm = rex.ui.pick{
    title = title_with_host(runtime, "Confirm Build: " .. plugin_id),
    placeholder = cmd_subtitle,
    items = {
      {
        id = "yes",
        title = "Run Build (--yes)",
        subtitle = cmd_subtitle,
        icon = "terminal",
      },
      {
        id = "cancel",
        title = "Cancel",
        subtitle = "Do not run build command",
        icon = "gear",
      },
    },
  }
  if confirm ~= "yes" then
    return
  end
  return run_in_layer(build_argv(runtime, { "build", plugin_id, "--yes" }))
end

local function run_build(runtime)
  local plugins, err = exec_json(runtime, { "list" })
  if not plugins then
    error(err, 0)
  end

  local items = {}
  local by_id = {}
  for _, item in ipairs(plugins) do
    if item.enabled and item.installed and not is_local_item(item) and has_build_cmd(item) then
      by_id[item.id] = item
      table.insert(items, {
        id = item.id,
        title = item.id,
        subtitle = item.build_cmd,
        icon = "terminal",
        detail = item.needs_build and "needs build" or format_plugin_detail(item),
      })
    end
  end
  if #items == 0 then
    error("no buildable plugins found", 0)
  end

  local choice = rex.ui.pick{
    title = title_with_host(runtime, "Build Rex Plugin"),
    placeholder = "Select plugin to build...",
    items = items,
  }
  if choice == nil then
    return
  end
  local chosen = by_id[choice]
  return run_build_for_plugin(runtime, choice, chosen and chosen.build_cmd or nil)
end

local function run_remove(runtime, preselected_id)
  if type(preselected_id) == "string" and #preselected_id > 0 then
    local confirm = rex.ui.pick{
      title = "Remove " .. preselected_id .. "?",
      items = {
        { id = "yes", title = "Remove " .. preselected_id, icon = "package" },
        { id = "cancel", title = "Cancel", icon = "gear" },
      },
    }
    if confirm ~= "yes" then
      return
    end
    return run_in_layer(build_argv(runtime, { "remove", preselected_id }))
  end

  local plugins, err = exec_json(runtime, { "list" })
  if not plugins then
    error(err, 0)
  end
  if #plugins == 0 then
    error("no plugins declared in plugins.toml", 0)
  end

  local items = {}
  for _, item in ipairs(plugins) do
    if not item.transitive then
      table.insert(items, {
        id = item.id,
        title = item.id,
        subtitle = item.source,
        icon = "package",
        detail = format_plugin_detail(item),
      })
    end
  end
  if #items == 0 then
    error("no directly declared plugins to remove", 0)
  end

  local selected = rex.ui.pick{
    title = title_with_host(runtime, "Remove Rex Plugins"),
    placeholder = "Select one or more plugins to remove...",
    multiple = true,
    confirm = "Remove",
    items = items,
  }
  if selected == nil or #selected == 0 then
    return
  end

  if #selected == 1 then
    return run_in_layer(build_argv(runtime, { "remove", selected[1] }))
  end

  for _, id in ipairs(selected) do
    local res, exec_err = execute(runtime, build_argv(runtime, { "remove", id, "--no-reload" }))
    if not res then
      error(exec_err or ("failed to remove " .. id), 0)
    end
    if not res.ok then
      error(trim(res.stderr) ~= "" and trim(res.stderr) or ("failed to remove " .. id), 0)
    end
  end
  return run_sync(runtime)
end

local function run_doctor(runtime)
  local report, err = exec_json(runtime, { "doctor" })
  if not report then
    return run_in_layer(build_argv(runtime, { "doctor" }))
  end

  local items = {
    {
      id = "__terminal__",
      title = "Open Full Doctor Output in Terminal",
      subtitle = "Run rexipe doctor in a floating terminal",
      icon = "terminal",
    },
    {
      id = "__env__",
      title = "Environment Status · Rex API " .. tostring(report.rex_api_revision or "unknown"),
      subtitle = "config=" .. tostring(report.config_exists) .. " lockfile=" .. tostring(report.lockfile_exists) .. " git=" .. tostring(report.git_available) .. " rex=" .. tostring(report.rex_available),
      icon = "gear",
      detail = (#(report.issues or {}) == 0 and #(report.missing_bins or {}) == 0) and "ok" or "issues",
    },
  }

  local fix_actions = {}
  for i, issue in ipairs(report.issues or {}) do
    local item_id = "issue:" .. tostring(i)
    local subtitle = "Issue"
    local build_target = issue:match("rexipe build ([a-z0-9%.%_%-]+) %-%-yes")
    if build_target then
      subtitle = "Select to review and build " .. build_target
      fix_actions[item_id] = { kind = "build", id = build_target }
    elseif issue:find("rexipe sync", 1, true) or issue:find("not installed at ", 1, true) then
      subtitle = "Select to run rexipe sync"
      fix_actions[item_id] = { kind = "sync" }
    end
    table.insert(items, {
      id = item_id,
      title = issue,
      subtitle = subtitle,
      icon = "tag",
    })
  end

  for i, bin in ipairs(report.missing_bins or {}) do
    table.insert(items, {
      id = "bin:" .. tostring(i),
      title = "Missing binary: " .. bin,
      subtitle = "Required by an installed plugin",
      icon = "terminal",
    })
  end

  local choice = rex.ui.pick{
    title = title_with_host(runtime, "Rex Plugins Doctor"),
    placeholder = "Inspect diagnostics or select a fixable issue...",
    items = items,
  }
  if choice == "__terminal__" then
    return run_in_layer(build_argv(runtime, { "doctor" }))
  end
  local fix = choice and fix_actions[choice]
  if fix then
    if fix.kind == "build" then
      return run_build_for_plugin(runtime, fix.id, nil)
    elseif fix.kind == "sync" then
      return run_sync(runtime)
    end
  end
end

local function run_outdated(runtime)
  local entries = exec_json(runtime, { "outdated" })
  if type(entries) ~= "table" then
    return run_in_layer(build_argv(runtime, { "outdated" }))
  end

  local items = {}
  local outdated_count = 0
  for _, entry in ipairs(entries) do
    if entry.outdated then
      outdated_count = outdated_count + 1
      local cur = (type(entry.current_version) == "string" and #entry.current_version > 0)
        and entry.current_version
        or short_rev(entry.current_rev)
      local latest = (type(entry.latest_version) == "string" and #entry.latest_version > 0)
        and entry.latest_version
        or short_rev(entry.latest_rev)
      local detail = cur .. " -> " .. latest
      if entry.pinned then
        detail = detail .. " · pinned"
      end
      table.insert(items, {
        id = "plugin:" .. entry.id,
        title = entry.id,
        subtitle = (entry.commits and entry.commits[1]) or entry.source,
        icon = "package",
        detail = detail,
      })
    end
  end

  if outdated_count == 0 then
    table.insert(items, {
      id = "__none__",
      title = "All plugins are up to date",
      subtitle = tostring(#entries) .. " active plugin(s) checked",
      icon = "gear",
    })
  elseif not runtime.config_readonly then
    table.insert(items, 1, {
      id = "__update_all__",
      title = "Update All Outdated Plugins",
      subtitle = tostring(outdated_count) .. " plugin(s) have updates",
      icon = "package",
    })
  end

  local choice = rex.ui.pick{
    title = title_with_host(runtime, "Outdated Rex Plugins"),
    placeholder = "Select a plugin to update...",
    items = items,
  }
  if choice == nil or choice == "__none__" or runtime.config_readonly then
    return
  end
  if choice == "__update_all__" then
    return run_in_layer(build_argv(runtime, { "update" }))
  end
  local id = choice:match("^plugin:(.+)$")
  if id then
    return run_update(runtime, id)
  end
end

local function run_rollback(runtime)
  local confirm = rex.ui.pick{
    title = title_with_host(runtime, "Rollback Previous Plugin Generation?"),
    placeholder = "Restore previous manifest, lockfile, and Git checkouts?",
    items = {
      {
        id = "yes",
        title = "Run Rollback",
        subtitle = "Restore previous generation in a floating terminal",
        icon = "terminal",
      },
      {
        id = "cancel",
        title = "Cancel",
        subtitle = "Keep current plugin generation",
        icon = "gear",
      },
    },
  }
  if confirm ~= "yes" then
    return
  end
  return run_in_layer(build_argv(runtime, { "rollback" }))
end

local function run_service_status(runtime, plugin_id)
  local statuses = exec_json(runtime, { "service", "status", plugin_id })
  if not statuses or #statuses == 0 then
    return run_in_layer(build_argv(runtime, { "service", "status", plugin_id }))
  end

  local entry = statuses[1]
  local state = entry.active and "active" or (entry.installed and "installed" or "not installed")
  local choice = rex.ui.pick{
    title = title_with_host(runtime, "Service Status: " .. plugin_id),
    placeholder = "Inspect or toggle service...",
    items = {
      {
        id = "__status__",
        title = "State: " .. state,
        subtitle = "kind=" .. tostring(entry.kind) .. " unit=" .. tostring(entry.unit_path),
        icon = "gear",
        detail = state,
      },
      {
        id = "enable",
        title = "Service: Enable",
        subtitle = "Install and start OS-native user service",
        icon = "terminal",
      },
      {
        id = "disable",
        title = "Service: Disable",
        subtitle = "Stop and remove OS-native user service",
        icon = "gear",
      },
      {
        id = "__terminal__",
        title = "Open Full Service Status in Terminal",
        subtitle = "Run rexipe service status " .. plugin_id,
        icon = "terminal",
      },
    },
  }
  if choice == "enable" then
    return run_in_layer(build_argv(runtime, { "service", "enable", plugin_id }))
  elseif choice == "disable" then
    return run_in_layer(build_argv(runtime, { "service", "disable", plugin_id }))
  elseif choice == "__terminal__" then
    return run_in_layer(build_argv(runtime, { "service", "status", plugin_id }))
  end
end

local function run_plugin_menu(runtime, item)
  local actions = {}
  local is_local = is_local_item(item)

  if not runtime.config_readonly and not is_local and not item.pin then
    table.insert(actions, {
      id = "update",
      title = "Update " .. item.id,
      subtitle = "Fetch latest matching version and regenerate manifest",
      icon = "package",
    })
  end
  if item.installed and not is_local and has_build_cmd(item) then
    table.insert(actions, {
      id = "build",
      title = "Build " .. item.id,
      subtitle = "Command: " .. item.build_cmd,
      icon = "terminal",
      detail = item.needs_build and "pending" or nil,
    })
  end
  if not runtime.config_readonly and not item.transitive then
    table.insert(actions, {
      id = item.enabled and "disable" or "enable",
      title = (item.enabled and "Disable " or "Enable ") .. item.id,
      subtitle = item.enabled and "Set enabled = false and sync" or "Set enabled = true and sync",
      icon = "gear",
    })
    if not is_local then
      table.insert(actions, {
        id = item.pin and "unpin" or "pin",
        title = (item.pin and "Unpin " or "Pin ") .. item.id,
        subtitle = item.pin and "Allow future updates for " .. item.id or "Freeze " .. item.id .. " at locked revision",
        icon = "tag",
      })
    end
  end
  if item.has_service and item.enabled and item.installed then
    table.insert(actions, {
      id = "service_status",
      title = "Service: Status",
      subtitle = "Inspect OS-native service state for " .. item.id,
      icon = "gear",
    })
    table.insert(actions, {
      id = "service_enable",
      title = "Service: Enable",
      subtitle = "Install and start OS-native service for " .. item.id,
      icon = "terminal",
    })
    table.insert(actions, {
      id = "service_disable",
      title = "Service: Disable",
      subtitle = "Stop and remove OS-native service for " .. item.id,
      icon = "gear",
    })
  end
  if item.installed and type(item.plugin_dir) == "string" and #item.plugin_dir > 0 then
    table.insert(actions, {
      id = "open_dir",
      title = "Open Plugin Directory",
      subtitle = item.plugin_dir,
      icon = "folder",
    })
  end
  if not runtime.config_readonly and not item.transitive then
    table.insert(actions, {
      id = "remove",
      title = "Remove " .. item.id,
      subtitle = "Delete from plugins.toml and sync",
      icon = "gear",
    })
  end

  if #actions == 0 then
    return
  end

  local choice = rex.ui.pick{
    title = title_with_host(runtime, item.id .. " (" .. format_plugin_detail(item) .. ")"),
    placeholder = "Choose action for " .. item.id .. "...",
    items = actions,
  }
  if choice == nil then
    return
  end
  if choice == "update" then
    return run_update(runtime, item.id)
  elseif choice == "build" then
    return run_build_for_plugin(runtime, item.id, item.build_cmd)
  elseif choice == "enable" then
    return run_in_layer(build_argv(runtime, { "enable", item.id }))
  elseif choice == "disable" then
    return run_in_layer(build_argv(runtime, { "disable", item.id }))
  elseif choice == "pin" then
    return run_in_layer(build_argv(runtime, { "pin", item.id }))
  elseif choice == "unpin" then
    return run_in_layer(build_argv(runtime, { "unpin", item.id }))
  elseif choice == "service_status" then
    return run_service_status(runtime, item.id)
  elseif choice == "service_enable" then
    return run_in_layer(build_argv(runtime, { "service", "enable", item.id }))
  elseif choice == "service_disable" then
    return run_in_layer(build_argv(runtime, { "service", "disable", item.id }))
  elseif choice == "open_dir" then
    return open_dir_window(item.plugin_dir)
  elseif choice == "remove" then
    return run_remove(runtime, item.id)
  end
end

local function run_manage(runtime)
  local plugins, err = exec_json(runtime, { "list" })
  if not plugins then
    error(err, 0)
  end

  local by_id = {}
  local items = {
    {
      id = "__action:sync",
      title = runtime.config_readonly and "Sync Plugins (--locked)" or "Sync Plugins",
      subtitle = "Synchronize store, lockfile, and manifest.lua",
      icon = "gear",
    },
    {
      id = "__action:sync_dry_run",
      title = "Preview Sync (Dry Run)",
      subtitle = "Inspect planned plugin changes without modifying disk",
      icon = "gear",
    },
    {
      id = "__action:outdated",
      title = "Check Outdated Plugins",
      subtitle = "Fetch remote repositories and inspect available updates",
      icon = "package",
    },
  }

  if not runtime.config_readonly then
    table.insert(items, {
      id = "__action:add",
      title = "Install Plugin...",
      subtitle = "Add a GitHub, Git, or local path plugin",
      icon = "plus",
    })
    table.insert(items, {
      id = "__action:update",
      title = "Update Plugins...",
      subtitle = "Update one or all unpinned plugins",
      icon = "package",
    })
    table.insert(items, {
      id = "__action:remove",
      title = "Remove Plugins...",
      subtitle = "Select plugins to remove from plugins.toml",
      icon = "gear",
    })
    table.insert(items, {
      id = "__action:rollback",
      title = "Rollback Previous Generation",
      subtitle = "Restore previous manifest.lua, plugins.lock, and Git checkouts",
      icon = "terminal",
    })
  end

  table.insert(items, {
    id = "__action:doctor",
    title = "Run Doctor",
    subtitle = "Check config, lockfile, dependencies, and required binaries",
    icon = "terminal",
  })

  for _, item in ipairs(plugins) do
    by_id[item.id] = item
    table.insert(items, {
      id = "plugin:" .. item.id,
      title = item.id,
      subtitle = item.source,
      icon = "package",
      detail = format_plugin_detail(item),
    })
  end

  local choice = rex.ui.pick{
    title = title_with_host(runtime, "Rex Plugins"),
    placeholder = "Filter plugins or actions...",
    items = items,
  }
  if choice == nil then
    return
  end

  if choice == "__action:sync" then
    return run_sync(runtime)
  elseif choice == "__action:sync_dry_run" then
    return run_sync_dry_run(runtime)
  elseif choice == "__action:outdated" then
    return run_outdated(runtime)
  elseif choice == "__action:add" then
    return run_add(runtime)
  elseif choice == "__action:update" then
    return run_update(runtime, nil)
  elseif choice == "__action:remove" then
    return run_remove(runtime, nil)
  elseif choice == "__action:rollback" then
    return run_rollback(runtime)
  elseif choice == "__action:doctor" then
    return run_doctor(runtime)
  elseif choice:sub(1, 7) == "plugin:" then
    local id = choice:sub(8)
    local item = by_id[id]
    if item then
      return run_plugin_menu(runtime, item)
    end
  end
end

function M.register(runtime)
  if type(rex) ~= "table" or type(rex.action) ~= "function" then
    return false
  end
  if type(runtime) ~= "table" or runtime.ui_actions == false then
    return false
  end

  local function resolve_target(ctx)
    if type(runtime.hosts) == "table" then
      local status, err = rex.call("server.status")
      if not status then
        error(err, 0)
      end
      local entry = status.host_id and runtime.hosts[status.host_id]
      if type(entry) ~= "table" or (not ctx.session_id and not entry.local_exec) then
        error("No rexipe host configured for " .. tostring(status.host_id or "this session"), 0)
      end
      local target = {}
      for k, v in pairs(entry) do
        target[k] = v
      end
      target.host_id = status.host_id
      if target.use_session_exec == nil then
        target.use_session_exec = not target.local_exec
      end
      return target
    end
    if runtime.host_id then
      local status, err = rex.call("server.status")
      if not status then
        error(err, 0)
      end
      if not ctx.session_id or status.host_id ~= runtime.host_id then
        error("Select a session on " .. (runtime.host_label or runtime.host_id) .. " to manage its plugins", 0)
      end
      local target = {}
      for k, v in pairs(runtime) do
        target[k] = v
      end
      target.use_session_exec = true
      return target
    end
    return runtime
  end

  local all_readonly = runtime.config_readonly == true
  if type(runtime.hosts) == "table" and not all_readonly then
    local has_writable = false
    for _, entry in pairs(runtime.hosts) do
      if type(entry) == "table" and not entry.config_readonly then
        has_writable = true
        break
      end
    end
    all_readonly = not has_writable
  end

  local function register(action, requires_writable)
    local handler = action.run
    action.run = function(ctx, args)
      local target = resolve_target(ctx or {})
      if requires_writable and target.config_readonly then
        error("Plugins config is read-only on " .. (target.host_label or target.host_id or "this host"), 0)
      end
      return handler(target, ctx, args)
    end
    rex.action(action)
  end

  register({
    name = "rexipe_manage",
    title = "Plugins: Manage...",
    description = "Browse installed Rex plugins and run plugin manager actions",
    category = "Plugins",
    keywords = "rexipe plugins manage list install update sync doctor rollback service",
    run = function(target)
      return run_manage(target)
    end,
  }, false)

  register({
    name = "rexipe_sync",
    title = all_readonly and "Plugins: Sync (Locked)" or "Plugins: Sync",
    description = "Synchronize declared Rex plugins and regenerate manifest.lua",
    category = "Plugins",
    keywords = "rexipe plugins sync locked",
    run = function(target)
      return run_sync(target)
    end,
  }, false)

  register({
    name = "rexipe_doctor",
    title = "Plugins: Doctor",
    description = "Inspect Rex plugin environment, dependency graph, and missing binaries",
    category = "Plugins",
    keywords = "rexipe plugins doctor check diagnostics",
    run = function(target)
      return run_doctor(target)
    end,
  }, false)

  register({
    name = "rexipe_build",
    title = "Plugins: Build...",
    description = "Confirm and run a plugin build command in a floating terminal",
    category = "Plugins",
    keywords = "rexipe plugins build compile",
    run = function(target)
      return run_build(target)
    end,
  }, false)

  if not all_readonly then
    register({
      name = "rexipe_add",
      title = "Plugins: Install...",
      description = "Add a new plugin to plugins.toml and sync",
      category = "Plugins",
      keywords = "rexipe plugins add install",
      run = function(target)
        return run_add(target)
      end,
    }, true)

    register({
      name = "rexipe_update",
      title = "Plugins: Update...",
      description = "Update one or all unpinned Rex plugins",
      category = "Plugins",
      keywords = "rexipe plugins update upgrade",
      run = function(target)
        return run_update(target, nil)
      end,
    }, true)

    register({
      name = "rexipe_remove",
      title = "Plugins: Remove...",
      description = "Remove one or more plugins from plugins.toml",
      category = "Plugins",
      keywords = "rexipe plugins remove uninstall delete",
      run = function(target)
        return run_remove(target, nil)
      end,
    }, true)
  end

  return true
end

return M
