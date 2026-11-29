-- Pure-Lua harness & UI adapter catalog and spawn/hook template builder.
local M = {}

M.DEFAULTS = {
  harnesses = {
    ["claude-code"] = {
      binary = "claude",
      config_env = "CLAUDE_CONFIG_DIR",
      hook_events = { "PreToolUse", "PostToolUse", "Stop", "SessionStart", "SessionEnd", "UserPromptSubmit", "PreCompact" },
      supports_sandbox_json = true,
      supports_resume = true,
      args = { "--dangerously-skip-permissions" },
    },
    codex = {
      binary = "codex",
      config_env = "CODEX_HOME",
      hook_events = { "before_tool", "after_tool", "turn_end", "session_start" },
      supports_sandbox_json = false,
      supports_resume = true,
      args = { "--approval-mode", "full-auto" },
    },
  },
  terminals = {
    herdr = { binary = "herdr", pane_env = "HERDR_PANE_ID", clear_on_nested = { "HERDR_ENV", "HERDR_PANE_ID", "HERDR_SOCKET_PATH" } },
    tmux  = { binary = "tmux",  pane_env = "TMUX_PANE",     clear_on_nested = { "TMUX", "TMUX_PANE" } },
    plain = { binary = "",      pane_env = "",              clear_on_nested = {} },
  },
  uis = {
    cli      = { enabled = true,  kind = "terminal" },
    telegram = { enabled = false, kind = "chat" },
    slack    = { enabled = false, kind = "chat" },
  },
}

local function is_nonempty_map(t)
  if type(t) ~= "table" then return false end
  if #t > 0 then return false end
  return next(t) ~= nil
end

local function is_array(t)
  return type(t) == "table" and #t > 0
end

local function merge_tables(base, over)
  local out = {}
  for k, v in pairs(base or {}) do
    local ov = (over or {})[k]
    if is_nonempty_map(v) and type(ov) == "table" and not is_array(ov) then
      out[k] = merge_tables(v, ov)
    else
      out[k] = v
    end
  end
  for k, v in pairs(over or {}) do
    if out[k] == nil then
      out[k] = v
    elseif is_nonempty_map(base and base[k]) and type(v) == "table" and not is_array(v) then
      -- Already recursively merged above (even if override was empty `{}`)
    else
      out[k] = v
    end
  end
  return out
end

function M.resolve(org_adapters, settings)
  org_adapters = type(org_adapters) == "table" and org_adapters or {}
  settings = type(settings) == "table" and settings or {}
  local merged = merge_tables(M.DEFAULTS, org_adapters)
  merged.default_harness = org_adapters.default_harness or settings.default_harness or "claude-code"
  merged.default_terminal = org_adapters.default_terminal or settings.default_terminal or "herdr"
  merged.default_chat = org_adapters.default_chat or settings.default_chat or "cli"
  return merged
end

function M.spawn_spec(resolved, opts)
  opts = type(opts) == "table" and opts or {}
  local hname = opts.harness or resolved.default_harness or "claude-code"
  local h = (resolved.harnesses or {})[hname]
  if not h then
    return { ok = false, error = "unknown harness: " .. tostring(hname) }
  end
  local argv = { h.binary }
  local has_resume = (type(opts.resume_id) == "string" and opts.resume_id ~= "" and h.supports_resume ~= false)
  if has_resume and (hname == "codex" or h.binary == "codex") then
    argv[#argv + 1] = "resume"
    argv[#argv + 1] = opts.resume_id
  end
  for _, a in ipairs(h.args or {}) do argv[#argv + 1] = a end
  if type(opts.model) == "string" and opts.model ~= "" then
    argv[#argv + 1] = "--model"
    argv[#argv + 1] = opts.model
  end
  if has_resume and hname ~= "codex" and h.binary ~= "codex" then
    argv[#argv + 1] = "--resume"
    argv[#argv + 1] = opts.resume_id
  end
  local env = { OF_AUTOMATION = "1", SSH_AUTH_SOCK = "" }
  if type(opts.config_dir) == "string" and opts.config_dir ~= "" and type(h.config_env) == "string" and h.config_env ~= "" then
    env[h.config_env] = opts.config_dir
  end
  if type(opts.position) == "string" and opts.position ~= "" then env.OF_POSITION = opts.position end
  if type(opts.org) == "string" and opts.org ~= "" then env.OF_ORG = opts.org end

  local term = (resolved.terminals or {})[resolved.default_terminal or "herdr"] or {}
  return {
    ok = true,
    harness = hname,
    argv = argv,
    env = env,
    unset_if_nested = term.clear_on_nested or {},
    hook_events = h.hook_events or {},
  }
end

return M
