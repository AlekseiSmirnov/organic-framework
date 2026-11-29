-- Pure-Lua slim guard evaluator: checks file tools (including Codex apply_patch), Bash commands,
-- session actions, and signed grants.
local paths = require "lib.paths"
local commands = require "lib.commands"

local M = {}

local READ_TOOLS  = { Read = true, Grep = true, Glob = true }
local WRITE_TOOLS = { Write = true, Edit = true, MultiEdit = true, NotebookEdit = true }

-- Extract all file targets referenced by a Codex apply_patch or unified diff payload.
local function extract_patch_targets(text)
  local out = {}
  if type(text) ~= "string" or text == "" then return out end
  for line in text:gmatch("[^\r\n]+") do
    local p = line:match("^%*%*%* Update File:%s*(.+)$")
           or line:match("^%*%*%* Add File:%s*(.+)$")
           or line:match("^%*%*%* Delete File:%s*(.+)$")
           or line:match("^%*%*%* Move to:%s*(.+)$")
    if p then
      p = p:match("^%s*(.-)%s*$")
      if p ~= "" then out[#out + 1] = p end
    end
  end
  return out
end

local function check_file_target(tool, target, cwd, home, rules)
  if type(target) ~= "string" or target == "" then return nil end
  local ci = rules.case_insensitive == true
  local norm = paths.normalize_path(target, cwd, home)
  local hit_r = paths.match_denied(norm, rules.deny_read, rules.deny_read_except, home, ci)
  if hit_r then
    return { decision = "deny", rule = "G2",
             reason = tool .. " on protected path (" .. hit_r .. ") is denied by security/rules.lua" }
  end
  if WRITE_TOOLS[tool] then
    local hit_w = paths.match_any(norm, rules.deny_write, home, ci)
    if hit_w then
      return { decision = "deny", rule = "G21",
               reason = tool .. " on read-only protected code (" .. hit_w .. ") is denied by security/rules.lua" }
    end
  end
  return nil
end

function M.evaluate(event, rules, grants, ctx)
  ctx = type(ctx) == "table" and ctx or {}
  local cfgs = type(ctx.configs) == "table" and ctx.configs or {}
  if type(cfgs["security/rules.lua"]) == "table" then
    rules = cfgs["security/rules.lua"]
  else
    rules = type(rules) == "table" and rules or {}
  end
  local access = type(cfgs["config/access.lua"]) == "table" and cfgs["config/access.lua"] or nil
  local home = ctx.home or ""
  local cwd = (event.cwd and event.cwd ~= "") and event.cwd or (ctx.cwd or "")
  local tool = event.tool or ""
  local inp = type(event.input) == "table" and event.input or {}

  -- 1. File read/write tools against deny_read / deny_write (including multi-file apply_patch)
  if READ_TOOLS[tool] or WRITE_TOOLS[tool] then
    local target = inp.file_path or inp.notebook_path or inp.path or ""
    if target == "" and (tool == "Grep" or tool == "Glob") then
      target = cwd
    end
    local res = check_file_target(tool, target, cwd, home, rules)
    if res then return res end

    -- Codex apply_patch sends patch text without file_path; inspect every target file in the patch!
    local patch_text = inp.patch or inp.diff or (type(inp.input) == "string" and inp.input) or ""
    if patch_text ~= "" then
      for _, pt in ipairs(extract_patch_targets(patch_text)) do
        local pres = check_file_target(tool, pt, cwd, home, rules)
        if pres then return pres end
      end
    end
  end

  -- 2. Shell / Bash commands
  if tool == "Bash" then
    local pos = (event.position and event.position ~= "") and event.position or (ctx.position or "")
    local res = commands.check(inp.command or "", rules, grants, {
      home = home, cwd = cwd, position = pos, now_iso = ctx.now_iso or "",
      configs = cfgs, access = access,
    })
    if res then return res end
  end

  -- 3. Session lifecycle actions
  if event.event == "session_action" then
    local act = event.action or ""
    local policy = (rules.sessions or {})[act]
    if policy == "deny" then
      return { decision = "deny", rule = "session_policy", reason = "session action `" .. act .. "` is denied by security/rules.lua" }
    elseif policy == "ask_owner" then
      return { decision = "deny", rule = "session_policy", reason = "session action `" .. act .. "` requires owner approval (`of ask`)" }
    end
  end

  return { decision = "allow" }
end

return M
