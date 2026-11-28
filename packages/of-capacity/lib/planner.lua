-- Pure-Lua rescue and harness-fallback planner.
local score = require "lib.score"
local M = {}

local function in_set(list, val)
  for _, v in ipairs(list or {}) do
    if v == val then return true end
  end
  return false
end

-- Given account rows, live sessions (`{position, config_dir, harness, last_moved_ts}`),
-- and settings/policy, produce deterministic actions (`move`, `switch_harness`, `notify_owner`).
function M.rescue_plan(rows, sessions, settings, now_ts)
  settings = settings or {}
  now_ts = now_ts or 0
  local thresholds = {
    seven_day = settings.seven_day_threshold or 90,
    five_hour = settings.five_hour_threshold or 95,
  }
  local cooldown_s = settings.cooldown_s or (type(settings.cooldown) == "number" and settings.cooldown) or 3600
  local pinned = settings.never_auto_move or {}
  local fallback_ok = settings.allow_harness_fallback ~= false

  local by_dir = {}
  for _, r in ipairs(rows or {}) do
    by_dir[r.config_dir or ""] = r
  end

  local actions = {}
  local skipped = {}

  for _, s in ipairs(sessions or {}) do
    local pos = s.position or ""
    local dir = s.config_dir or ""
    local harness = s.harness or "claude-code"
    local row = by_dir[dir]
    local hit = row and (score.exhausted(row) and "exhausted" or score.over_threshold(row, thresholds)) or nil

    if hit then
      if in_set(pinned, pos) then
        skipped[#skipped + 1] = { position = pos, reason = "never_auto_move" }
      elseif s.last_moved_ts and now_ts > 0 and (now_ts - s.last_moved_ts) < cooldown_s then
        skipped[#skipped + 1] = { position = pos, reason = "cooldown" }
      else
        local target = score.best_target(rows, { exclude = dir, harness = harness, thresholds = thresholds })
        local usable = target and (not score.exhausted(target)) and (not score.over_threshold(target, thresholds))
        if usable then
          actions[#actions + 1] = {
            action = "move",
            position = pos,
            from_dir = dir,
            to_dir = target.config_dir,
            harness = harness,
            reason = hit,
          }
        elseif fallback_ok then
          local alt_harness = (harness == "claude-code") and "codex" or "claude-code"
          local alt = score.best_target(rows, { harness = alt_harness, thresholds = thresholds })
          if alt and (not score.exhausted(alt)) and (not score.over_threshold(alt, thresholds)) then
            actions[#actions + 1] = {
              action = "switch_harness",
              position = pos,
              from_dir = dir,
              from_harness = harness,
              to_harness = alt_harness,
              to_dir = alt.config_dir,
              reason = "all " .. harness .. " accounts saturated (" .. hit .. ")",
            }
          else
            actions[#actions + 1] = {
              action = "notify_owner",
              position = pos,
              from_dir = dir,
              reason = "no healthy account available on " .. harness .. " or " .. alt_harness .. " (" .. hit .. ")",
            }
          end
        else
          actions[#actions + 1] = {
            action = "notify_owner",
            position = pos,
            from_dir = dir,
            reason = "no healthy " .. harness .. " account available (" .. hit .. ")",
          }
        end
      end
    end
  end

  return { actions = actions, skipped = skipped }
end

return M
