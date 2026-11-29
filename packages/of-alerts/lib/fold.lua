-- Pure-Lua append-only event fold and SLA breach detector for `of-alerts`.
local M = {}

M.DEFAULT_SLA_UNACKED_S = 1800

local function event_ts(ev, pl)
  return tonumber(ev.ts or ev.timestamp or pl.ts or pl.timestamp or 0) or 0
end

local function find_open(open_by_id, open_by_fp, pl)
  if pl.alert_id and open_by_id[pl.alert_id] then
    return open_by_id[pl.alert_id]
  end
  if pl.fingerprint and open_by_fp[pl.fingerprint] then
    return open_by_fp[pl.fingerprint]
  end
  return nil
end

local function list_contains(list, val)
  for _, v in ipairs(list) do
    if v == val then return true end
  end
  return false
end

local function sort_by_opened(list)
  table.sort(list, function(a, b)
    local ta = tonumber(a.opened_at) or 0
    local tb = tonumber(b.opened_at) or 0
    if ta ~= tb then return ta < tb end
    return tostring(a.alert_id or "") < tostring(b.alert_id or "")
  end)
  return list
end

-- Check projected open alerts for unacknowledged SLA breaches at `now_epoch`.
-- Returns a list of breach records targeted for escalation to conductor / owner `of ask`.
function M.check_sla(projected, now_epoch)
  local proj = type(projected) == "table" and projected or {}
  local open_list = type(proj.open) == "table" and proj.open or {}
  local now = tonumber(now_epoch) or 0
  local breaches = {}

  for _, alert in ipairs(open_list) do
    if type(alert) == "table" and alert.acked ~= true and alert.escalated ~= true then
      local sla = tonumber(alert.sla_unacked_s) or M.DEFAULT_SLA_UNACKED_S
      local opened_at = tonumber(alert.opened_at) or 0
      local age = now - opened_at
      if age > sla then
        breaches[#breaches + 1] = {
          alert_id      = alert.alert_id,
          fingerprint   = alert.fingerprint,
          owner         = alert.owner,
          severity      = alert.severity,
          title         = alert.title,
          opened_at     = opened_at,
          age_s         = age,
          sla_unacked_s = sla,
          escalate_to   = "conductor_or_owner_ask",
          reason        = "unacked_past_sla",
        }
      end
    end
  end

  table.sort(breaches, function(a, b)
    if a.age_s ~= b.age_s then return a.age_s > b.age_s end
    return tostring(a.alert_id or "") < tostring(b.alert_id or "")
  end)

  return breaches
end

-- Pure-Lua projection over canonical `of-alerts` event stream.
-- Returns { open, resolved, storms, sla_breaches, stats }.
function M.project(events, opts)
  local evs = type(events) == "table" and events or {}
  local o   = type(opts) == "table" and opts or {}
  local default_sla = tonumber(o.default_sla_unacked_s) or M.DEFAULT_SLA_UNACKED_S

  local open_by_id = {}
  local open_by_fp = {}
  local resolved_list = {}
  local storms_by_id = {}

  local stats = {
    total_signals   = 0,
    opened          = 0,
    deduped         = 0,
    flap_suppressed = 0,
    auto_remediated = 0,
    escalated       = 0,
  }

  local function close_alert(alert, ts, resolution)
    if not alert then return end
    open_by_id[alert.alert_id] = nil
    if alert.fingerprint and open_by_fp[alert.fingerprint] == alert then
      open_by_fp[alert.fingerprint] = nil
    end
    alert.status = "resolved"
    alert.resolved_at = ts
    alert.resolution = resolution or "resolved"
    resolved_list[#resolved_list + 1] = alert

    if alert.storm_id and storms_by_id[alert.storm_id] then
      local storm = storms_by_id[alert.storm_id]
      local any_open = false
      for _, member in pairs(open_by_id) do
        if member.storm_id == alert.storm_id then
          any_open = true
          break
        end
      end
      if not any_open then
        storm.status = "resolved"
        storm.resolved_at = ts
      end
    end
  end

  for idx, ev in ipairs(evs) do
    if type(ev) == "table" then
      local name = tostring(ev.name or "")
      local pl = type(ev.payload) == "table" and ev.payload or ev
      local ts = event_ts(ev, pl)

      if name == "of.signal_received" then
        stats.total_signals = stats.total_signals + 1

      elseif name == "of.alert_opened" then
        local alert_id = tostring(pl.alert_id or ("alert-" .. tostring(idx)))
        local fp = tostring(pl.fingerprint or alert_id)
        local alert = {
          alert_id      = alert_id,
          fingerprint   = fp,
          source        = pl.source or "generic",
          severity      = pl.severity or "warning",
          title         = pl.title or "",
          scope         = pl.scope or "",
          entity        = pl.entity or "",
          owner         = pl.owner or pl.storm_owner,
          tier          = pl.tier,
          opened_at     = ts,
          last_seen     = ts,
          count         = tonumber(pl.count) or 1,
          status        = "open",
          flapping      = pl.flapping == true,
          acked         = false,
          acked_at      = nil,
          escalated     = false,
          ask_id        = nil,
          sla_unacked_s = tonumber(pl.sla_unacked_s) or default_sla,
          storm_id      = pl.storm_id,
          auto_attempts = 0,
          actions       = {},
        }
        open_by_id[alert_id] = alert
        open_by_fp[fp] = alert
        stats.opened = stats.opened + 1

        if pl.storm_id then
          local sid = tostring(pl.storm_id)
          local st = storms_by_id[sid]
          if not st then
            st = {
              storm_id     = sid,
              owner        = pl.storm_owner or pl.owner,
              opened_at    = ts,
              last_seen    = ts,
              status       = "open",
              fingerprints = {},
              count        = 0,
            }
            storms_by_id[sid] = st
          end
          if type(pl.affected_fingerprints) == "table" then
            for _, afp in ipairs(pl.affected_fingerprints) do
              if not list_contains(st.fingerprints, afp) then
                st.fingerprints[#st.fingerprints + 1] = afp
              end
            end
          end
          if not list_contains(st.fingerprints, fp) then
            st.fingerprints[#st.fingerprints + 1] = fp
          end
          st.count = #st.fingerprints
          st.last_seen = ts
        end

      elseif name == "of.alert_deduped" then
        local alert = find_open(open_by_id, open_by_fp, pl)
        if alert then
          alert.count = (tonumber(alert.count) or 1) + 1
          alert.last_seen = ts
          if pl.flapping == true or pl.decision == "flap_suppressed" then
            alert.flapping = true
          end
        end
        if pl.storm_id and storms_by_id[tostring(pl.storm_id)] then
          local st = storms_by_id[tostring(pl.storm_id)]
          local fp = tostring(pl.fingerprint or "")
          if fp ~= "" and not list_contains(st.fingerprints, fp) then
            st.fingerprints[#st.fingerprints + 1] = fp
          end
          st.count = math.max(st.count, #st.fingerprints)
          st.last_seen = ts
        end
        if pl.flapping == true or pl.decision == "flap_suppressed" then
          stats.flap_suppressed = stats.flap_suppressed + 1
        else
          stats.deduped = stats.deduped + 1
        end

      elseif name == "of.alert_routed" then
        local alert = find_open(open_by_id, open_by_fp, pl)
        if alert then
          if pl.owner then alert.owner = pl.owner end
          if pl.tier ~= nil then alert.tier = pl.tier end
          if pl.runbook then alert.runbook = pl.runbook end
          if pl.verify_probe then alert.verify_probe = pl.verify_probe end
          if pl.sla_unacked_s then alert.sla_unacked_s = tonumber(pl.sla_unacked_s) end
          if pl.matched_rule then alert.matched_rule = pl.matched_rule end
          alert.routed_at = ts
        end

      elseif name == "of.alert_action" then
        local alert = find_open(open_by_id, open_by_fp, pl)
        local act = tostring(pl.action or "triage")
        if alert then
          alert.actions[#alert.actions + 1] = {
            action   = act,
            actor    = pl.actor,
            ts       = ts,
            note     = pl.note,
            ask_id   = pl.ask_id,
            verified = pl.verified,
          }
          alert.acked = true
          alert.acked_at = alert.acked_at or ts
          if act == "auto_remediate" then
            alert.auto_attempts = (alert.auto_attempts or 0) + 1
          elseif act == "escalated_to_ask" then
            alert.escalated = true
            alert.ask_id = pl.ask_id
          end
        end
        if act == "auto_remediate" then
          stats.auto_remediated = stats.auto_remediated + 1
        elseif act == "escalated_to_ask" then
          stats.escalated = stats.escalated + 1
        end
        if alert and (act == "false_positive" or act == "suppressed") and pl.close == true then
          close_alert(alert, ts, act)
        end

      elseif name == "of.alert_resolved" then
        local alert = find_open(open_by_id, open_by_fp, pl)
        if alert then
          close_alert(alert, ts, pl.resolution or "resolved")
        end
      end
    end
  end

  local open_list = {}
  for _, alert in pairs(open_by_id) do
    open_list[#open_list + 1] = alert
  end
  sort_by_opened(open_list)
  sort_by_opened(resolved_list)

  local storms_list = {}
  for _, st in pairs(storms_by_id) do
    storms_list[#storms_list + 1] = st
  end
  table.sort(storms_list, function(a, b)
    if a.opened_at ~= b.opened_at then return a.opened_at < b.opened_at end
    return tostring(a.storm_id) < tostring(b.storm_id)
  end)

  local result = {
    open         = open_list,
    resolved     = resolved_list,
    storms       = storms_list,
    sla_breaches = {},
    stats        = stats,
  }

  if o.now ~= nil then
    result.sla_breaches = M.check_sla(result, o.now)
  end

  return result
end

return M
