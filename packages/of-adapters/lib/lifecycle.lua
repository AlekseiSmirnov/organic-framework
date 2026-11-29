-- Pure-Lua native v2 session lifecycle planner (spawn, carry, resume-command).
-- All harness (codex, claude-code) and terminal multiplexer (herdr, tmux, plain) rules
-- live here so the Rust host kernel remains 100% zero-opinion.
local adapters = require "lib.adapters"
local M = {}

local RESERVED = {
  ["and"] = true, ["break"] = true, ["do"] = true, ["else"] = true, ["elseif"] = true,
  ["end"] = true, ["false"] = true, ["for"] = true, ["function"] = true, ["goto"] = true,
  ["if"] = true, ["in"] = true, ["local"] = true, ["nil"] = true, ["not"] = true,
  ["or"] = true, ["repeat"] = true, ["return"] = true, ["then"] = true, ["true"] = true,
  ["until"] = true, ["while"] = true,
}

local function is_ident(s)
  return type(s) == "string" and s:match("^[A-Za-z_][A-Za-z0-9_]*$") ~= nil and not RESERVED[s]
end

local function is_seq(t)
  if type(t) ~= "table" then return false end
  local n = 0
  for k, _ in pairs(t) do
    if type(k) ~= "number" or k < 1 or math.floor(k) ~= k then return false end
    n = n + 1
  end
  return n > 0 and n == #t
end

local function lua_lit(v)
  local tv = type(v)
  if tv == "string" then
    local esc = v:gsub("\\", "\\\\"):gsub('"', '\\"'):gsub("\n", "\\n"):gsub("\r", "\\r"):gsub("\t", "\\t")
    return '"' .. esc .. '"'
  elseif tv == "boolean" then
    return v and "true" or "false"
  elseif tv == "number" then
    return tostring(v)
  else
    return "nil"
  end
end

local function render_lua_value(v, depth)
  depth = depth or 0
  local indent = string.rep("  ", depth)
  local child = string.rep("  ", depth + 1)
  if type(v) ~= "table" then
    return lua_lit(v)
  end
  if next(v) == nil then
    return "{}"
  end
  if is_seq(v) then
    local short = (#v <= 6)
    if short then
      for i = 1, #v do
        local x = v[i]
        if type(x) == "table" or (type(x) == "string" and (#x > 40 or x:find("\n", 1, true))) then
          short = false
          break
        end
      end
    end
    if short then
      local parts = {}
      for i = 1, #v do parts[#parts + 1] = lua_lit(v[i]) end
      return "{ " .. table.concat(parts, ", ") .. " }"
    end
    local lines = { "{" }
    for i = 1, #v do
      lines[#lines + 1] = child .. render_lua_value(v[i], depth + 1) .. ","
    end
    lines[#lines + 1] = indent .. "}"
    return table.concat(lines, "\n")
  end
  local keys = {}
  for k, _ in pairs(v) do keys[#keys + 1] = k end
  table.sort(keys, function(a, b) return tostring(a) < tostring(b) end)
  local lines = { "{" }
  for _, k in ipairs(keys) do
    local val = v[k]
    if val ~= nil then
      local lhs = is_ident(k) and k or ("[" .. lua_lit(tostring(k)) .. "]")
      lines[#lines + 1] = child .. lhs .. " = " .. render_lua_value(val, depth + 1) .. ","
    end
  end
  lines[#lines + 1] = indent .. "}"
  return table.concat(lines, "\n")
end

function M.render_org_lua(org_tbl)
  return "-- config/organization.lua\n"
    .. "-- Organization structure, systems, units, positions, works, goals and credentials.\n"
    .. "-- Evaluated inside Bench's closed Lua reader.\n\n"
    .. "return " .. render_lua_value(org_tbl, 0) .. "\n"
end

local function shell_quote(s)
  s = tostring(s or "")
  if s == "" then return "''" end
  if s:match("^[A-Za-z0-9_@%%+=:,./-]+$") then return s end
  return "'" .. s:gsub("'", "'\\''") .. "'"
end

local function toml_str(s)
  s = tostring(s or "")
  s = s:gsub("\\", "\\\\")
       :gsub('"', '\\"')
       :gsub("\b", "\\b")
       :gsub("\f", "\\f")
       :gsub("\n", "\\n")
       :gsub("\r", "\\r")
       :gsub("\t", "\\t")
       :gsub("[%z\1-\31\127]", function(c) return string.format("\\u%04x", string.byte(c)) end)
  return '"' .. s .. '"'
end

local function deep_copy(v)
  if type(v) ~= "table" then return v end
  local out = {}
  for k, val in pairs(v) do out[k] = deep_copy(val) end
  return out
end

local function opt_str(v)
  if type(v) == "string" and v ~= "" then return v end
  return nil
end

local function expand_home_path(p, home_dir)
  if type(p) ~= "string" then return p end
  if type(home_dir) ~= "string" or home_dir == "" then return p end
  local clean_home = home_dir:gsub("/+$", "")
  if p == "~" then return clean_home end
  if p:sub(1, 2) == "~/" then return clean_home .. p:sub(2) end
  return p
end

local function find_position(org_tbl, name)
  local positions = type(org_tbl) == "table" and org_tbl.positions or nil
  if type(positions) ~= "table" then return nil, nil end
  for idx, p in ipairs(positions) do
    if type(p) == "table" and p.name == name then
      return idx, p
    end
  end
  return nil, nil
end

local function normalize_runtime(rt, default_harness)
  rt = tostring(rt or "")
  if rt == "" then rt = tostring(default_harness or "claude-code") end
  if rt == "claude" or rt == "claude-code" then return "claude-code", "claude" end
  if rt == "codex" then return "codex", "codex" end
  return rt, rt
end

local function build_codex_profile(org_name, pos, opts)
  local pname = opt_str(pos.name) or opt_str(opts.position) or "position"
  local lines = {
    "# Generated by OF v2 lifecycle planner (packages/of-adapters/lib/lifecycle.lua)",
    "sandbox_mode = \"workspace-write\"",
    "approval_policy = \"never\"",
  }
  -- Top-level key MUST appear before any TOML table header so it is not captured as an env var.
  local brief = opt_str(opts.brief_text)
  if brief then
    lines[#lines + 1] = "developer_instructions = " .. toml_str(brief)
  end
  lines[#lines + 1] = ""
  lines[#lines + 1] = "[sandbox_workspace_write]"
  lines[#lines + 1] = "network_access = true"
  lines[#lines + 1] = ""
  lines[#lines + 1] = "[shell_environment_policy]"
  lines[#lines + 1] = "inherit = \"all\""
  lines[#lines + 1] = ""
  lines[#lines + 1] = "[shell_environment_policy.set]"
  lines[#lines + 1] = "OF_POSITION = " .. toml_str(pname)
  lines[#lines + 1] = "OF_ORG = " .. toml_str(org_name)
  lines[#lines + 1] = "OF_AUTOMATION = \"1\""
  lines[#lines + 1] = "SSH_AUTH_SOCK = \"\""

  local mcp_doors = type(opts.mcp_doors) == "table" and opts.mcp_doors or {}
  local mcp_names = {}
  for k, _ in pairs(mcp_doors) do mcp_names[#mcp_names + 1] = k end
  table.sort(mcp_names)
  for _, mname in ipairs(mcp_names) do
    local url = mcp_doors[mname]
    if type(url) == "string" and url ~= "" then
      lines[#lines + 1] = ""
      lines[#lines + 1] = "[mcp_servers." .. toml_str(mname) .. "]"
      lines[#lines + 1] = "url = " .. toml_str(url)
    end
  end
  return table.concat(lines, "\n") .. "\n"
end

local function codex_home_for(account, explicit_home, home_dir)
  local raw = explicit_home or (account ~= "" and ("~/.codex-" .. account) or "~/.codex")
  return expand_home_path(raw, home_dir)
end

local function build_plan(mode, ctx, settings)
  ctx = type(ctx) == "table" and ctx or {}
  local org_tbl = deep_copy(ctx.org or {})
  local org_name = opt_str(ctx.org_name) or opt_str(org_tbl.organization) or "org"
  local pos_name = opt_str(ctx.position)
  local home_dir = opt_str(ctx.home_dir) or ""
  local force = (ctx.force == true)
  if not pos_name then
    return { ok = false, error = "position name is required" }
  end

  local idx, pos = find_position(org_tbl, pos_name)
  if not pos then
    return { ok = false, error = "position not found in config/organization.lua: " .. pos_name }
  end

  local resolved = adapters.resolve(type(ctx.adapters) == "table" and ctx.adapters or {}, settings or {})
  local cur_holder = type(pos.holder) == "table" and pos.holder or {}

local function claude_home_for(account, home_dir)
  if type(account) == "string" and account ~= "" and account ~= "default" then
    return expand_home_path("~/.claude-" .. account, home_dir)
  end
  return expand_home_path("~/.claude", home_dir)
end

local function json_str(s)
  local esc = tostring(s or ""):gsub("\\", "\\\\"):gsub('"', '\\"'):gsub("\n", "\\n"):gsub("\r", "\\r"):gsub("\t", "\\t")
  return '"' .. esc .. '"'
end

local function build_claude_settings(home_dir, hook_cmd, pos)
  local h = home_dir:gsub("/+$", "")
  local denies = {
    "SendFeedback",
    "ShareOnboardingGuide",
    "PublishPlugin",
    "Workflow",
    "Read(/" .. h .. "/.config/of/keys/**)",
    "Read(/" .. h .. "/.config/of/service-accounts/**)",
    "Read(/" .. h .. "/.config/op/**)",
    "Read(/" .. h .. "/.ssh/**)",
    "Read(/" .. h .. "/.netrc)",
    "Edit(/" .. h .. "/.claude/**)",
    "Edit(/" .. h .. "/.claude-*/**)",
    "Edit(/" .. h .. "/.claude.json)",
  }
  if type(pos) == "table" and pos.provisional ~= nil then
    denies[#denies + 1] = "Agent"
    denies[#denies + 1] = "Task"
    denies[#denies + 1] = "WebFetch"
    denies[#denies + 1] = "WebSearch"
  end
  local deny_lines = {}
  for i = 1, #denies do
    deny_lines[#deny_lines + 1] = "      " .. json_str(denies[i])
  end
  return table.concat({
    "{",
    '  "hooks": {',
    '    "PreToolUse": [',
    "      {",
    '        "matcher": "Bash|Read|Grep|Glob|Edit|Write|MultiEdit|NotebookEdit|SendFeedback|ShareOnboardingGuide|PublishPlugin|Workflow",',
    '        "hooks": [',
    "          {",
    '            "type": "command",',
    '            "command": ' .. json_str(hook_cmd) .. ",",
    '            "timeout": 15',
    "          }",
    "        ]",
    "      }",
    "    ]",
    "  },",
    '  "permissions": {',
    '    "deny": [',
    table.concat(deny_lines, ",\n"),
    "    ]",
    "  }",
    "}",
    "",
  }, "\n")
end

-- Guard against clobbering a human-held or already-occupied position.
  if (cur_holder.kind == "human" or cur_holder.runtime == "human") and not force then
    return {
      ok = false,
      error = "refusing to " .. mode .. " over human-held position " .. pos_name .. " (pass --force only if intentionally replacing a person)",
    }
  end
  if mode == "spawn" and not force then
    if ctx.live_holder == true then
      return { ok = false, error = "refusing to spawn over live holder for position " .. pos_name .. " (use carry or pass --force)" }
    end
    local existing_sid = opt_str(cur_holder.session)
    local req_sid = opt_str(ctx.session)
    if existing_sid and req_sid and req_sid ~= existing_sid then
      return { ok = false, error = "position " .. pos_name .. " already holds session " .. existing_sid .. " (use carry or pass --force)" }
    end
  end

  local req_runtime = opt_str(ctx.runtime) or opt_str(cur_holder.runtime) or opt_str(resolved.default_harness)
  local harness_key, runtime_short = normalize_runtime(req_runtime, resolved.default_harness)
  local prev_account = opt_str(cur_holder.account) or ""
  local prev_runtime_short = select(2, normalize_runtime(opt_str(cur_holder.runtime) or runtime_short, resolved.default_harness))
  -- Never inherit a session ID across incompatible harness runtimes unless caller explicitly passed one.
  local inherited_sid = (prev_runtime_short == runtime_short) and opt_str(cur_holder.session) or nil
  local session_id = opt_str(ctx.session) or inherited_sid or ""
  local account
  if ctx.account ~= nil then
    account = (type(ctx.account) == "string") and ctx.account or ""
  else
    account = prev_account
  end
  local cwd = expand_home_path(opt_str(ctx.cwd) or opt_str(cur_holder.cwd) or opt_str(cur_holder.launch_folder) or opt_str(ctx.project_dir) or ".", home_dir)
  local pane = opt_str(ctx.pane) or opt_str(cur_holder.pane) or opt_str(cur_holder.workplace) or ""
  local model = opt_str(ctx.model)
  local terminal_name = opt_str(ctx.terminal) or opt_str(resolved.default_terminal) or "herdr"
  local terminal_bin = opt_str(ctx.terminal_bin) or opt_str(((resolved.terminals or {})[terminal_name] or {}).binary) or ""
  local profile_name = "of-pos-" .. pos_name

  -- Allocate a deterministic session ID for fresh claude spawns; Codex allocates on launch
  -- (so fresh Codex spawns mark needs_session_capture=true for the executor to capture on start).
  local allocated_session = false
  local needs_session_capture = false
  if session_id == "" and mode == "spawn" then
    if runtime_short == "claude" then
      local fresh = opt_str(ctx.new_session_id)
      if fresh then
        session_id = fresh
        allocated_session = true
      end
    elseif runtime_short == "codex" then
      needs_session_capture = true
    end
  end

  -- Build launch argv per harness
  local launch_argv = {}
  local env = {
    OF_POSITION = pos_name,
    OF_ORG = org_name,
    OF_AUTOMATION = "1",
    SSH_AUTH_SOCK = "",
    GIT_CEILING_DIRECTORIES = home_dir,
    GIT_AUTHOR_NAME = pos_name,
    GIT_COMMITTER_NAME = pos_name,
  }
  local email_domain = opt_str((type(ctx.adapters) == "table") and ctx.adapters.commit_email_domain or nil)
    or opt_str(org_tbl.commit_email_domain)
  if email_domain then
    env.GIT_AUTHOR_EMAIL = pos_name .. "@" .. email_domain
    env.GIT_COMMITTER_EMAIL = pos_name .. "@" .. email_domain
  end
  local profile_writes = {}
  local session_transfer = nil

  if runtime_short == "codex" then
    local default_codex_home = expand_home_path("~/.codex", home_dir)
    local dst_codex_home = codex_home_for(account, opt_str(ctx.codex_home), home_dir)
    if dst_codex_home ~= default_codex_home then
      env.CODEX_HOME = dst_codex_home
    end
    -- On cross-seat carry, instruct the executor to copy & verify the rollout JSONL BEFORE committing registry.
    if mode == "carry" and session_id ~= "" and prev_runtime_short == "codex" then
      local src_codex_home = codex_home_for(prev_account, nil, home_dir)
      if src_codex_home ~= dst_codex_home then
        session_transfer = {
          kind = "codex_rollout",
          session_id = session_id,
          from_home = src_codex_home,
          to_home = dst_codex_home,
        }
      end
    end
    launch_argv[#launch_argv + 1] = "codex"
    if session_id ~= "" then
      launch_argv[#launch_argv + 1] = "resume"
      launch_argv[#launch_argv + 1] = session_id
    end
    launch_argv[#launch_argv + 1] = "-C"
    launch_argv[#launch_argv + 1] = cwd
    launch_argv[#launch_argv + 1] = "-p"
    launch_argv[#launch_argv + 1] = profile_name
    launch_argv[#launch_argv + 1] = "--no-alt-screen"
    if model then
      launch_argv[#launch_argv + 1] = "-m"
      launch_argv[#launch_argv + 1] = model
    end
    profile_writes[#profile_writes + 1] = {
      path = dst_codex_home .. "/" .. profile_name .. ".config.toml",
      mode = 384, -- 0600
      content = build_codex_profile(org_name, pos, ctx),
    }
  else
    -- claude-code (or generic harness from adapters table)
    local h = (resolved.harnesses or {})[harness_key] or { binary = runtime_short, args = {}, supports_resume = true }
    local state_dir = expand_home_path(opt_str(ctx.state_dir) or "~/.local/state/of", home_dir)
    local hook_cmd = opt_str((type(ctx.adapters) == "table") and ctx.adapters.hook_command or nil)
      or ("of-hook PreToolUse --project " .. opt_str(ctx.project_dir or "."))
    local settings_path = state_dir .. "/spawn/" .. pos_name .. ".settings.json"

    if mode == "carry" and session_id ~= "" and prev_runtime_short == "claude" then
      local src_home = claude_home_for(prev_account, home_dir)
      local dst_home = claude_home_for(account, home_dir)
      if src_home ~= dst_home then
        session_transfer = {
          kind = "session_tree",
          search_dirs = { "projects", "file-history" },
          session_id = session_id,
          from_home = src_home,
          to_home = dst_home,
        }
      end
    end

    launch_argv[#launch_argv + 1] = h.binary or "claude"
    if session_id ~= "" then
      if allocated_session then
        launch_argv[#launch_argv + 1] = "--session-id"
        launch_argv[#launch_argv + 1] = session_id
      elseif h.supports_resume ~= false then
        launch_argv[#launch_argv + 1] = "--resume"
        launch_argv[#launch_argv + 1] = session_id
      end
    end
    launch_argv[#launch_argv + 1] = "-n"
    launch_argv[#launch_argv + 1] = pos_name
    launch_argv[#launch_argv + 1] = "--settings"
    launch_argv[#launch_argv + 1] = settings_path
    if model then
      launch_argv[#launch_argv + 1] = "--model"
      launch_argv[#launch_argv + 1] = model
    end
    if account ~= "" and account ~= "default" and h.config_env and h.config_env ~= "" then
      env[h.config_env] = claude_home_for(account, home_dir)
    end
    profile_writes[#profile_writes + 1] = {
      path = settings_path,
      mode = 384, -- 0600
      content = build_claude_settings(home_dir, hook_cmd, pos),
    }
  end

  -- Build terminal session-binding command when a pane and session ID are present
  local terminal_bind_argv = nil
  if pane ~= "" and terminal_bin ~= "" and terminal_name == "herdr" and session_id ~= "" then
    local seq = tostring(ctx.seq_ns or "1")
    local source = (runtime_short == "codex") and "herdr:codex" or "herdr:claude"
    local start_src = (mode == "carry" or (session_id ~= "" and not allocated_session)) and "resume" or "startup"
    terminal_bind_argv = {
      terminal_bin, "pane", "report-agent-session", pane,
      "--source", source,
      "--agent", runtime_short,
      "--seq", seq,
      "--agent-session-id", session_id,
      "--session-start-source", start_src,
    }
  end

  -- Update holder in organization table for spawn / carry
  local new_holder = deep_copy(cur_holder)
  new_holder.kind = "agent"
  new_holder.runtime = runtime_short
  if session_id ~= "" then new_holder.session = session_id else new_holder.session = nil end
  if account ~= "" then new_holder.account = account else new_holder.account = nil end
  if cwd ~= "" then new_holder.cwd = cwd end
  if pane ~= "" then new_holder.pane = pane end
  org_tbl.positions[idx].holder = new_holder

  -- Shell-ready launch line with expanded paths (no quoted ~ literals)
  local env_parts = {}
  local env_keys = {}
  for k, _ in pairs(env) do env_keys[#env_keys + 1] = k end
  table.sort(env_keys)
  for _, k in ipairs(env_keys) do
    env_parts[#env_parts + 1] = k .. "=" .. shell_quote(env[k])
  end
  local cmd_parts = {}
  for i = 1, #launch_argv do cmd_parts[#cmd_parts + 1] = shell_quote(launch_argv[i]) end
  local launch_shell = table.concat(env_parts, " ") .. " " .. table.concat(cmd_parts, " ")

  local term = (resolved.terminals or {})[terminal_name] or {}
  local unset_env = term.clear_on_nested
  if type(unset_env) ~= "table" or #unset_env == 0 then unset_env = nil end

  return {
    ok = true,
    mode = mode,
    org = org_name,
    position = pos_name,
    harness = harness_key,
    runtime = runtime_short,
    session = session_id,
    allocated_session = allocated_session,
    needs_session_capture = needs_session_capture,
    session_transfer = session_transfer,
    account = account,
    cwd = cwd,
    pane = pane,
    env = env,
    unset_env = unset_env,
    launch_argv = launch_argv,
    launch_shell = launch_shell,
    terminal_bind_argv = terminal_bind_argv,
    profile_writes = (#profile_writes > 0) and profile_writes or nil,
    updated_holder = new_holder,
    updated_org_lua = M.render_org_lua(org_tbl),
  }
end

function M.plan_spawn(ctx, settings)
  return build_plan("spawn", ctx, settings)
end

function M.plan_carry(ctx, settings)
  return build_plan("carry", ctx, settings)
end

function M.plan_resume(ctx, settings)
  return build_plan("resume", ctx, settings)
end

return M
