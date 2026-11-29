-- Pure-Lua organization health & anti-bureaucracy analyzer (`of-diagnose`).
-- Flags brief bloat, position/pane sprawl, system fragmentation, coordinator ping-pong,
-- and broadcast fan-out so organizations stay lean and execution-focused.
local M = {}

local COORD_ROLES = {
  coordinator = true,
  conductor = true,
  dispatcher = true,
  org = true,
  owner = true,
  ["unit_owner"] = true,
}

local function is_coordinator_role(role)
  if type(role) ~= "string" then return false end
  local r = role:lower()
  if COORD_ROLES[r] then return true end
  return r:find("owner", 1, true) ~= nil
    or r:find("coordinator", 1, true) ~= nil
    or r:find("conductor", 1, true) ~= nil
    or r:find("dispatcher", 1, true) ~= nil
end

function M.audit(snap, settings)
  snap = type(snap) == "table" and snap or {}
  settings = type(settings) == "table" and settings or {}

  local max_brief = tonumber(settings.max_brief_bytes) or 3072
  local err_brief = tonumber(settings.error_brief_bytes) or 12288
  local max_active = tonumber(settings.max_active_positions) or 20
  local max_per_sys = tonumber(settings.max_positions_per_system) or 4
  local max_msgs_per_turn = tonumber(settings.max_msgs_per_turn) or 1.5
  local max_coord_share = tonumber(settings.max_coordinator_msg_share) or 0.50

  local findings = {}
  local function add(sev, code, msg, fix)
    findings[#findings + 1] = { severity = sev, code = code, message = msg, fix = fix or "" }
  end

  local positions = snap.positions or {}
  local active_count = 0
  local resident_count = 0
  local dormant_resident = 0
  local by_sys = {}
  local total_msgs_out = 0
  local coord_msgs_out = 0
  local bloated_briefs = 0

  for _, p in ipairs(positions) do
    if type(p) == "table" then
      local st = tostring(p.status or "active"):lower()
      if st ~= "finished" and st ~= "retired" and st ~= "closed" and st ~= "parked" then
        active_count = active_count + 1
        local name = tostring(p.name or "?")
        local sys = tostring(p.system or "")
        if sys ~= "" then
          by_sys[sys] = (by_sys[sys] or 0) + 1
        end

        local bsz = tonumber(p.brief_bytes) or 0
        if bsz > max_brief then
          bloated_briefs = bloated_briefs + 1
          local sev = (bsz > err_brief) and "error" or "warn"
          add(sev, "brief_bloat",
              string.format("%s brief is %d bytes (budget <= %d bytes)", name, bsz, max_brief),
              "trim brief to mandate/systems/goals (<2 KB) and move procedures to Bench skills")
        end

        local turns = tonumber(p.turns_7d) or 0
        local msgs_out = tonumber(p.msgs_out_7d) or 0
        total_msgs_out = total_msgs_out + msgs_out
        if is_coordinator_role(p.role) then
          coord_msgs_out = coord_msgs_out + msgs_out
        end

        if p.has_live_pane == true then
          resident_count = resident_count + 1
          if turns <= 1 then
            dormant_resident = dormant_resident + 1
          end
        end

        if turns >= 5 and msgs_out > 0 then
          local ratio = msgs_out / turns
          if ratio > max_msgs_per_turn then
            add("warn", "broadcast_fanout",
                string.format("%s sent %d messages in %d turns (%.2f msgs/turn > %.2f)",
                  name, msgs_out, turns, ratio, max_msgs_per_turn),
                "enforce 1-hop reporting (single owner only) and use `of send --fyi` for status")
          end
        end
      end
    end
  end

  if active_count > max_active then
    add("warn", "position_sprawl",
        string.format("%d active positions exceed lean budget (%d)", active_count, max_active),
        "consolidate micro-positions into full-vertical owners and use parallel subagents")
  end

  if resident_count >= 10 and (dormant_resident / resident_count) >= 0.50 then
    add("warn", "dormant_panes",
        string.format("%d of %d live panes had <=1 turn in 7d", dormant_resident, resident_count),
        "park sporadic roles and run them on-demand or as subagents instead of resident panes")
  end

  local sys_names = {}
  for s in pairs(by_sys) do sys_names[#sys_names + 1] = s end
  table.sort(sys_names)
  for _, s in ipairs(sys_names) do
    if by_sys[s] > max_per_sys then
      add("warn", "system_fragmentation",
          string.format("system %s is split across %d active positions (budget <= %d)", s, by_sys[s], max_per_sys),
          "merge narrow component positions into one owning engineer + parallel subagents")
    end
  end

  if total_msgs_out >= 30 then
    local share = coord_msgs_out / total_msgs_out
    if share > max_coord_share then
      add("warn", "coordinator_overhead",
          string.format("coordinator/owner roles generated %.0f%% of outbound messages (%d/%d)",
            share * 100, coord_msgs_out, total_msgs_out),
          "keep structure keeper out of ops loops and remove intermediate dispatcher relays")
    end
  end

  local errors, warns = 0, 0
  for _, f in ipairs(findings) do
    if f.severity == "error" then errors = errors + 1
    elseif f.severity == "warn" then warns = warns + 1 end
  end

  return {
    ok = (errors == 0),
    errors = errors,
    warnings = warns,
    summary = {
      active_positions = active_count,
      resident_panes = resident_count,
      dormant_resident_panes = dormant_resident,
      bloated_briefs = bloated_briefs,
      total_msgs_out_7d = total_msgs_out,
      coordinator_msgs_out_7d = coord_msgs_out,
    },
    findings = findings,
  }
end

return M
