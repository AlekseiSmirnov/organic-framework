-- Deduplication, flap dampening, storm breaker, and auto-resolve engine for `of-alerts`.
local M = {}

M.DEFAULTS = {
  coalesce_window_s = 900,
  flap_threshold    = 3,
  flap_window_s     = 3600,
  storm_threshold   = 5,
  storm_window_s    = 300,
  storm_owner       = "ops_lead",
}

local function ensure_state(state)
  local st = type(state) == "table" and state or {}
  if type(st.open) ~= "table" then st.open = {} end
  if type(st.history) ~= "table" then st.history = {} end
  if type(st.last_alert_id) ~= "table" then st.last_alert_id = {} end
  if type(st.seq) ~= "number" then st.seq = 0 end
  return st
end

local function next_id(st, prefix)
  st.seq = st.seq + 1
  return string.format("%s-%04d", prefix, st.seq)
end

local function append_history(st, fp, kind, ts)
  if type(st.history[fp]) ~= "table" then
    st.history[fp] = {}
  end
  local h = st.history[fp]
  h[#h + 1] = { kind = kind, ts = ts }
end

local function count_window_transitions(st, fp, now, window_s)
  local h = st.history[fp]
  if type(h) ~= "table" then return 0, 0 end
  local cutoff = now - window_s
  local opens, resolves = 0, 0
  for _, entry in ipairs(h) do
    if type(entry) == "table" and (tonumber(entry.ts) or 0) >= cutoff then
      if entry.kind == "open" then
        opens = opens + 1
      elseif entry.kind == "resolve" then
        resolves = resolves + 1
      end
    end
  end
  return opens, resolves
end

local function list_contains(list, val)
  for _, item in ipairs(list) do
    if item == val then return true end
  end
  return false
end

local function sorted_recent_open_fps(st, now, window_s)
  local cutoff = now - window_s
  local fps = {}
  for fp, alert in pairs(st.open) do
    if type(alert) == "table" and (tonumber(alert.opened_at) or 0) >= cutoff then
      fps[#fps + 1] = fp
    end
  end
  table.sort(fps)
  return fps
end

-- Evaluate an incoming normalized signal against dedup/flap/storm state.
-- Decisions:
--   "resolve"         - matching open alert closed on upstream recovery
--   "noop"            - resolved signal with no matching open alert
--   "dedup"           - coalesced into existing open alert within coalesce_window_s (0 wakeups)
--   "flap_suppressed" - flapping fingerprint dampened to digest only (0 wakeups)
--   "storm"           - storm breaker collapsed >= storm_threshold distinct alerts into 1 storm incident
--   "open"            - new distinct alert opened (wakes owning keeper per route/policy)
function M.evaluate(state, signal, opts)
  local st = ensure_state(state)
  local sig = type(signal) == "table" and signal or {}
  local cfg = type(opts) == "table" and opts or {}

  local fp = tostring(sig.fingerprint or "")
  local now = tonumber(cfg.now or sig.timestamp or 0) or 0
  local coalesce_window_s = tonumber(cfg.coalesce_window_s) or M.DEFAULTS.coalesce_window_s
  local flap_threshold    = tonumber(cfg.flap_threshold)    or M.DEFAULTS.flap_threshold
  local flap_window_s     = tonumber(cfg.flap_window_s)     or M.DEFAULTS.flap_window_s
  local storm_threshold   = tonumber(cfg.storm_threshold)   or M.DEFAULTS.storm_threshold
  local storm_window_s    = tonumber(cfg.storm_window_s)    or M.DEFAULTS.storm_window_s
  local storm_owner       = tostring(cfg.storm_owner or cfg.default_owner or M.DEFAULTS.storm_owner)

  local existing = st.open[fp]

  -- 1. Auto-resolve
  if sig.status == "resolved" then
    if existing then
      st.open[fp] = nil
      st.last_alert_id[fp] = existing.alert_id
      append_history(st, fp, "resolve", now)
      return {
        decision    = "resolve",
        wakeup      = false,
        alert_id    = existing.alert_id,
        storm_id    = existing.storm_id,
        fingerprint = fp,
        count       = existing.count or 1,
        flapping    = existing.flapping == true,
        event       = "of.alert_resolved",
        state       = st,
      }
    end
    return {
      decision    = "noop",
      wakeup      = false,
      fingerprint = fp,
      reason      = "no_open_alert_to_resolve",
      state       = st,
    }
  end

  -- 2. Coalesce existing open alert
  if existing then
    local age = now - (tonumber(existing.last_seen) or tonumber(existing.opened_at) or 0)
    existing.count = (tonumber(existing.count) or 1) + 1
    existing.last_seen = now
    if age <= coalesce_window_s or existing.flapping == true then
      return {
        decision    = "dedup",
        wakeup      = false,
        alert_id    = existing.alert_id,
        storm_id    = existing.storm_id,
        fingerprint = fp,
        count       = existing.count,
        flapping    = existing.flapping == true,
        event       = "of.alert_deduped",
        state       = st,
      }
    end
    -- Past coalesce window on a still-open alert: update and permit re-notification
    return {
      decision    = "open",
      wakeup      = true,
      renotify    = true,
      alert_id    = existing.alert_id,
      storm_id    = existing.storm_id,
      fingerprint = fp,
      count       = existing.count,
      flapping    = false,
      event       = "of.alert_opened",
      state       = st,
    }
  end

  -- 3. Flap dampener (same fingerprint opened/resolved >= flap_threshold times within flap_window_s)
  local prev_opens, prev_resolves = count_window_transitions(st, fp, now, flap_window_s)
  local opens_now = prev_opens + 1
  if opens_now >= flap_threshold and prev_resolves >= (flap_threshold - 1) then
    -- Reuse the fingerprint's last stable alert_id rather than inventing an orphan alert_id
    -- that would match nothing on `of.alert_deduped` replay.
    local alert_id = st.last_alert_id[fp] or next_id(st, "alert")
    st.last_alert_id[fp] = alert_id
    st.open[fp] = {
      alert_id    = alert_id,
      fingerprint = fp,
      source      = sig.source,
      title       = sig.title,
      severity    = sig.severity,
      opened_at   = now,
      last_seen   = now,
      count       = 1,
      flapping    = true,
    }
    append_history(st, fp, "open", now)
    return {
      decision    = "flap_suppressed",
      wakeup      = false,
      digest_only = true,
      flapping    = true,
      flap_count  = opens_now,
      alert_id    = alert_id,
      fingerprint = fp,
      count       = 1,
      event       = "of.alert_deduped",
      state       = st,
    }
  end

  -- 4. Storm breaker (>= storm_threshold distinct open alerts fired within storm_window_s)
  local recent_fps = sorted_recent_open_fps(st, now, storm_window_s)
  local recent_distinct = #recent_fps + 1 -- includes current new distinct fingerprint
  if recent_distinct >= storm_threshold then
    local storm = st.active_storm
    local storm_new = false

    if type(storm) ~= "table" or (now - (tonumber(storm.opened_at) or 0)) > storm_window_s then
      storm_new = true
      local fps_list = {}
      for _, rfp in ipairs(recent_fps) do
        fps_list[#fps_list + 1] = rfp
      end
      fps_list[#fps_list + 1] = fp
      local sid = next_id(st, "storm")
      storm = {
        storm_id     = sid,
        alert_id     = sid,
        opened_at    = now,
        last_seen    = now,
        owner        = storm_owner,
        fingerprints = fps_list,
        count        = #fps_list,
      }
      st.active_storm = storm
      for _, rfp in ipairs(recent_fps) do
        if st.open[rfp] then
          st.open[rfp].storm_id = storm.storm_id
        end
      end
    else
      if not list_contains(storm.fingerprints, fp) then
        storm.fingerprints[#storm.fingerprints + 1] = fp
      end
      storm.count = #storm.fingerprints
      storm.last_seen = now
    end

    -- All storm members reference the storm's stable alert_id (= storm_id) so replay
    -- attaches subsequent `of.alert_deduped` storm members to the tracked storm record.
    local alert_id = storm.alert_id or storm.storm_id
    st.last_alert_id[fp] = alert_id
    st.open[fp] = {
      alert_id    = alert_id,
      fingerprint = fp,
      source      = sig.source,
      title       = sig.title,
      severity    = sig.severity,
      opened_at   = now,
      last_seen   = now,
      count       = 1,
      flapping    = false,
      storm_id    = storm.storm_id,
    }
    append_history(st, fp, "open", now)

    return {
      decision              = "storm",
      storm_new             = storm_new,
      wakeup                = storm_new, -- wake storm_owner ONCE when storm trips, 0 wakeups for subsequent signals
      storm_id              = storm.storm_id,
      storm_owner           = storm.owner,
      affected_fingerprints = storm.fingerprints,
      affected_count        = storm.count,
      alert_id              = alert_id,
      fingerprint           = fp,
      flapping              = false,
      event                 = storm_new and "of.alert_opened" or "of.alert_deduped",
      state                 = st,
    }
  end

  -- 5. Normal open
  local alert_id = next_id(st, "alert")
  st.last_alert_id[fp] = alert_id
  st.open[fp] = {
    alert_id    = alert_id,
    fingerprint = fp,
    source      = sig.source,
    title       = sig.title,
    severity    = sig.severity,
    opened_at   = now,
    last_seen   = now,
    count       = 1,
    flapping    = false,
  }
  append_history(st, fp, "open", now)

  return {
    decision    = "open",
    wakeup      = true,
    alert_id    = alert_id,
    fingerprint = fp,
    count       = 1,
    flapping    = false,
    event       = "of.alert_opened",
    state       = st,
  }
end

return M
