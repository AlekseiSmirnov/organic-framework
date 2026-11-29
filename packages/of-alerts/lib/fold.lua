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
    if type(alert) == "table" and alert.acked ~= true and alert.escalated ~= true and alert.digest_only ~= true then
      local sla = tonumber(alert.sla_unacked_s) or M.DEFAULT_SLA_UNACKED_S
      local opened_at = tonumber(alert.opened_at) or 0
      local deadline = tonumber(alert.sla_deadline) or (opened_at + sla)
      local age = now - opened_at
      if now > deadline then
        breaches[#breaches + 1] = {
          alert_id      = alert.alert_id,
          fingerprint   = alert.fingerprint,
          owner         = alert.owner,
          severity      = alert.severity,
          title         = alert.title,
          opened_at     = opened_at,
          sla_deadline  = deadline,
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

local function remove_resolved(resolved_list, target)
  for i = #resolved_list, 1, -1 do
    if resolved_list[i] == target then
      table.remove(resolved_list, i)
      return true
    end
  end
  return false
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
  local resolved_by_id = {}
  local resolved_by_fp = {}
  local storms_by_id = {}

  local stats = {
    total_signals   = 0,
    opened          = 0,
    deduped         = 0,
    flap_suppressed = 0,
    auto_remediated = 0,
    escalated       = 0,
  }

  local function touch_storm(sid, pl, fp, ts, alert_id)
    local st = storms_by_id[sid]
    if not st then
      st = {
        storm_id     = sid,
        alert_id     = alert_id,
        owner        = pl.storm_owner or pl.owner,
        opened_at    = ts,
        last_seen    = ts,
        last_seen_at = ts,
        status       = "open",
        fingerprints = {},
        count        = 0,
      }
      storms_by_id[sid] = st
    else
      if not st.alert_id and alert_id then st.alert_id = alert_id end
      if st.status == "resolved" then
        st.status = "open"
        st.resolved_at = nil
      end
    end
    if type(pl.affected_fingerprints) == "table" then
      for _, afp in ipairs(pl.affected_fingerprints) do
        if type(afp) == "string" and afp ~= "" then
          if not list_contains(st.fingerprints, afp) then
            st.fingerprints[#st.fingerprints + 1] = afp
          end
          if open_by_fp[afp] and not open_by_fp[afp].storm_id then
            open_by_fp[afp].storm_id = sid
          end
        end
      end
    end
    if type(fp) == "string" and fp ~= "" and not list_contains(st.fingerprints, fp) then
      st.fingerprints[#st.fingerprints + 1] = fp
    end
    st.count = math.max(st.count, #st.fingerprints)
    st.last_seen = ts
    st.last_seen_at = ts
    return st
  end

  local function close_alert(alert, ts, resolution)
    if not alert then return end
    open_by_id[alert.alert_id] = nil
    if alert.fingerprint and open_by_fp[alert.fingerprint] == alert then
      open_by_fp[alert.fingerprint] = nil
    end
    if type(alert.member_fingerprints) == "table" then
      for _, mfp in ipairs(alert.member_fingerprints) do
        if open_by_fp[mfp] == alert then
          open_by_fp[mfp] = nil
        end
      end
    end
    alert.status = "resolved"
    alert.resolved_at = ts
    alert.resolution = resolution or "resolved"
    resolved_list[#resolved_list + 1] = alert
    resolved_by_id[alert.alert_id] = alert
    if alert.fingerprint then
      resolved_by_fp[alert.fingerprint] = alert
    end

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
        local existing = open_by_id[alert_id] or (pl.renotify == true and open_by_fp[fp] or nil)

        if existing then
          -- Re-notification for an already-open alert: preserve opened_at, acked/acked_at,
          -- actions, escalated/ask_id, and SLA clock (sla_unacked_s / sla_deadline).
          existing.count = math.max((tonumber(existing.count) or 1) + 1, tonumber(pl.count) or 0)
          existing.last_seen = ts
          existing.last_seen_at = ts
          existing.renotify_count = (tonumber(existing.renotify_count) or 0) + 1
          if pl.storm_id then
            local sid = tostring(pl.storm_id)
            existing.storm_id = existing.storm_id or sid
            touch_storm(sid, pl, fp, ts, existing.alert_id)
          end
        else
          local sla_unacked_s = tonumber(pl.sla_unacked_s) or default_sla
          local sla_deadline = tonumber(pl.sla_deadline) or (ts + sla_unacked_s)
          local alert = {
            alert_id            = alert_id,
            fingerprint         = fp,
            source              = pl.source or "generic",
            severity            = pl.severity or "warning",
            title               = pl.title or "",
            scope               = pl.scope or "",
            entity              = pl.entity or "",
            owner               = pl.owner or pl.storm_owner,
            tier                = pl.tier,
            opened_at           = ts,
            last_seen           = ts,
            last_seen_at        = ts,
            count               = tonumber(pl.count) or 1,
            status              = "open",
            flapping            = pl.flapping == true,
            digest_only         = pl.digest_only == true,
            acked               = false,
            acked_at            = nil,
            escalated           = false,
            ask_id              = nil,
            sla_unacked_s       = sla_unacked_s,
            sla_deadline        = sla_deadline,
            storm_id            = pl.storm_id,
            member_fingerprints = pl.storm_id and { fp } or nil,
            auto_attempts       = 0,
            actions             = {},
          }
          open_by_id[alert_id] = alert
          open_by_fp[fp] = alert
          stats.opened = stats.opened + 1

          if pl.storm_id then
            local sid = tostring(pl.storm_id)
            touch_storm(sid, pl, fp, ts, alert_id)
          end
        end

      elseif name == "of.alert_deduped" then
        local is_flap = (pl.flapping == true or pl.decision == "flap_suppressed")
        local alert = find_open(open_by_id, open_by_fp, pl)
        local sid = pl.storm_id and tostring(pl.storm_id) or nil
        if not alert and sid and storms_by_id[sid] then
          local st = storms_by_id[sid]
          if st.alert_id and open_by_id[st.alert_id] then
            alert = open_by_id[st.alert_id]
          end
        end

        if alert then
          alert.count = (tonumber(alert.count) or 1) + 1
          alert.last_seen = ts
          alert.last_seen_at = ts
          if is_flap then
            alert.flapping = true
            if pl.flap_count ~= nil then
              alert.flap_count = tonumber(pl.flap_count)
            end
          end
          local fp = tostring(pl.fingerprint or "")
          if sid and fp ~= "" then
            if type(alert.member_fingerprints) ~= "table" then
              alert.member_fingerprints = { alert.fingerprint }
            end
            if not list_contains(alert.member_fingerprints, fp) then
              alert.member_fingerprints[#alert.member_fingerprints + 1] = fp
            end
            open_by_fp[fp] = alert
          end
        elseif is_flap then
          -- Flap-suppressed recurrence after a prior resolve: attach cleanly to the
          -- fingerprint's prior tracked alert (re-activating it as flapping / digest_only)
          -- so subsequent dedups and resolves match it on replay.
          local aid = pl.alert_id and tostring(pl.alert_id) or nil
          local fp = pl.fingerprint and tostring(pl.fingerprint) or nil
          local prev = (aid and resolved_by_id[aid]) or (fp and resolved_by_fp[fp]) or nil
          if prev then
            remove_resolved(resolved_list, prev)
            prev.status = "open"
            prev.resolved_at = nil
            prev.resolution = nil
            prev.flapping = true
            prev.digest_only = true
            prev.count = (tonumber(prev.count) or 1) + 1
            prev.last_seen = ts
            prev.last_seen_at = ts
            prev.flap_count = tonumber(pl.flap_count) or ((tonumber(prev.flap_count) or 0) + 1)
            open_by_id[prev.alert_id] = prev
            if prev.fingerprint then open_by_fp[prev.fingerprint] = prev end
            alert = prev
          else
            local new_id = aid or ("alert-" .. tostring(idx))
            local new_fp = fp or new_id
            local sla_unacked_s = tonumber(pl.sla_unacked_s) or default_sla
            alert = {
              alert_id      = new_id,
              fingerprint   = new_fp,
              source        = pl.source or "generic",
              severity      = pl.severity or "warning",
              title         = pl.title or "",
              scope         = pl.scope or "",
              entity        = pl.entity or "",
              owner         = pl.owner,
              tier          = pl.tier,
              opened_at     = ts,
              last_seen     = ts,
              last_seen_at  = ts,
              count         = tonumber(pl.count) or 1,
              status        = "open",
              flapping      = true,
              digest_only   = true,
              flap_count    = tonumber(pl.flap_count) or 1,
              acked         = false,
              acked_at      = nil,
              escalated     = false,
              ask_id        = nil,
              sla_unacked_s = sla_unacked_s,
              sla_deadline  = ts + sla_unacked_s,
              storm_id      = sid,
              auto_attempts = 0,
              actions       = {},
            }
            open_by_id[new_id] = alert
            open_by_fp[new_fp] = alert
          end
        end

        if sid then
          local fp = tostring(pl.fingerprint or "")
          touch_storm(sid, pl, fp, ts, alert and alert.alert_id or (pl.alert_id and tostring(pl.alert_id) or sid))
        end

        if is_flap then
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
          if pl.sla_unacked_s then
            alert.sla_unacked_s = tonumber(pl.sla_unacked_s)
            alert.sla_deadline = (tonumber(alert.opened_at) or 0) + alert.sla_unacked_s
          end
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
          local fp = pl.fingerprint and tostring(pl.fingerprint) or nil
          if fp and type(alert.member_fingerprints) == "table" and #alert.member_fingerprints > 1 then
            local remaining = {}
            for _, mfp in ipairs(alert.member_fingerprints) do
              if mfp ~= fp then
                remaining[#remaining + 1] = mfp
              end
            end
            alert.member_fingerprints = remaining
            if open_by_fp[fp] == alert then
              open_by_fp[fp] = nil
            end
            alert.last_seen = ts
            alert.last_seen_at = ts
            if alert.storm_id and storms_by_id[alert.storm_id] then
              local st = storms_by_id[alert.storm_id]
              st.last_seen = ts
              st.last_seen_at = ts
            end
            if #remaining == 0 then
              close_alert(alert, ts, pl.resolution or "resolved")
            end
          else
            close_alert(alert, ts, pl.resolution or "resolved")
          end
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
