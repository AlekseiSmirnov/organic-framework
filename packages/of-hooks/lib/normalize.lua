-- Normalize raw harness hook payloads (Claude Code, Codex, generic) into one canonical OF hook event.
local M = {}

local EVENT_MAP = {
  PreToolUse       = "before_tool",
  PostToolUse      = "after_tool",
  Stop             = "turn_end",
  SessionStart     = "session_start",
  SessionEnd       = "session_end",
  UserPromptSubmit = "prompt_submitted",
  PreCompact       = "before_compact",
  -- Already canonical
  before_tool      = "before_tool",
  after_tool       = "after_tool",
  turn_end         = "turn_end",
  session_start    = "session_start",
  session_end      = "session_end",
  session_action   = "session_action",
  prompt_submitted = "prompt_submitted",
  before_compact   = "before_compact",
}

-- Unconditional cross-harness tool name normalization
local TOOL_ALIAS_MAP = {
  shell        = "Bash",
  exec_command = "Bash",
  local_shell  = "Bash",
  bash         = "Bash",
  read_file    = "Read",
  write_file   = "Write",
  apply_patch  = "Edit",
  LS           = "Glob",
}

function M.normalize(raw_event, payload, harness)
  payload = type(payload) == "table" and payload or {}
  local kind = EVENT_MAP[raw_event] or raw_event or "unknown"
  local h = (type(harness) == "string" and harness ~= "") and harness
            or payload.harness or (payload.thread_id and "codex" or "claude-code")
  local raw_tool = payload.tool_name or payload.tool or ""
  local tool = TOOL_ALIAS_MAP[raw_tool] or raw_tool
  local inp = type(payload.tool_input) == "table" and payload.tool_input
              or (type(payload.input) == "table" and payload.input or {})
  local norm_input = {}
  for k, v in pairs(inp) do norm_input[k] = v end
  if not norm_input.command and type(inp.cmd) == "string" then
    norm_input.command = inp.cmd
  end
  if not norm_input.file_path and type(inp.path) == "string" then
    norm_input.file_path = inp.path
  end

  return {
    event        = kind,
    raw_event    = raw_event,
    harness      = h,
    tool         = tool,
    action       = payload.action or "",
    input        = norm_input,
    session      = payload.session_id or payload.thread_id or "",
    position     = payload.position or "",
    org          = payload.org or "",
    cwd          = payload.cwd or "",
    prompt       = payload.prompt or "",
    last_message = payload.last_assistant_message or payload.last_message or "",
  }
end

return M
