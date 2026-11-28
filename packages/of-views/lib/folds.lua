-- Pure-Lua incremental event-log folds matching the shared view_fold contract.
-- Each fold(rows, events) -> { [key] = new_row } (pure, deterministic, sandbox-safe).

local M = {}

local function shallow_copy(t)
  local out = {}
  if type(t) == "table" then
    for k, v in pairs(t) do
      out[k] = v
    end
  end
  return out
end

local function as_row(e, override_payload)
  local pl = override_payload
  if pl == nil then
    pl = type(e.payload) == "table" and e.payload or {}
  end
  local out = {
    event_id = e.event_id,
    ts = e.ts,
    name = e.name,
    session_id = e.session_id,
    position = e.position,
    org = e.org,
    source = e.source,
    payload = pl,
  }
  return out
end

local function parse_stream(stream)
  if type(stream) ~= "string" then
    return nil, nil
  end
  local ask, ver = string.match(stream, "^([0-9a-fA-F%-]+)@v([1-9][0-9]*)$")
  if not ask or #ask < 8 or #ask > 64 then
    return nil, nil
  end
  local n = tonumber(ver)
  if not n or #ver > 6 then
    return nil, nil
  end
  return ask, n
end

-- 1. answers (version "1"): of.agent_question_answered
function M.answers(rows, events)
  rows = type(rows) == "table" and rows or {}
  events = type(events) == "table" and events or {}
  local changed = {}
  for _, e in ipairs(events) do
    local p = type(e.payload) == "table" and e.payload or {}
    local item = {
      by = p.by,
      via = p.via,
      answer = p.answer,
      ts = e.ts,
      event_id = e.event_id,
    }
    local aids = {}
    if type(p.ask_ids) == "table" and #p.ask_ids > 0 then
      for _, aid in ipairs(p.ask_ids) do
        if type(aid) == "string" and aid ~= "" then
          aids[#aids + 1] = aid
        end
      end
    elseif type(p.ask_id) == "string" and p.ask_id ~= "" then
      aids[1] = p.ask_id
    end
    for _, aid in ipairs(aids) do
      local cur = changed[aid] or rows[aid]
      local list = {}
      local dup = false
      if type(cur) == "table" and type(cur.answers) == "table" then
        for _, x in ipairs(cur.answers) do
          if type(x) == "table" and x.event_id == item.event_id then
            dup = true
          end
          list[#list + 1] = x
        end
      end
      if not dup then
        list[#list + 1] = item
        changed[aid] = { answers = list }
      end
    end
  end
  return changed
end

-- 2. decisions (version "1"): of.decision_proposed, of.decision_accepted, of.decision_refused, of.decision_off
local FINAL_DECISION = { accepted = true, refused = true, off = true }

function M.decisions(rows, events)
  rows = type(rows) == "table" and rows or {}
  events = type(events) == "table" and events or {}
  local changed = {}
  for _, e in ipairs(events) do
    local p = type(e.payload) == "table" and e.payload or {}
    local key = p.proposal
    if type(key) == "string" and key ~= "" then
      local cur = shallow_copy(changed[key] or rows[key])
      local stream = p.stream or cur.stream
      local ask_id, version = parse_stream(stream)
      cur.org = p.org or e.org or cur.org
      cur.stream = stream
      cur.ask_id = ask_id
      cur.version = version
      local name = e.name
      if name == "of.decision_proposed" then
        if not FINAL_DECISION[cur.state] then
          cur.state = "sending"
          cur.at = e.ts
        end
        if cur.by == nil and type(p.payload) == "table" then
          cur.by = p.payload.by
        end
      elseif name == "of.decision_accepted" then
        cur.state = "accepted"
        cur.seq = p.seq
        cur.by = p.by
        cur.at = p.accepted_at or e.ts
      elseif name == "of.decision_refused" then
        cur.state = "refused"
        cur.accepted = type(p.accepted) == "table" and p.accepted.proposal or nil
        cur.at = e.ts
        cur.reason = p.reason
      elseif name == "of.decision_off" and cur.state ~= "accepted" then
        cur.state = "off"
        cur.at = e.ts
      end
      changed[key] = cur
    end
  end
  return changed
end

-- 3. pr_states (version "1"): of.pr_state
local function pr_key(pl)
  if type(pl) ~= "table" then
    return nil, nil
  end
  local repo = pl.repo or pl.repository
  local num = pl.number or pl.pr or pl.pr_number
  if type(repo) == "string" and repo ~= "" and num ~= nil then
    return repo, tostring(num)
  end
  local url = pl.url
  if type(url) == "string" then
    local r, n = string.match(url, "([^/]+/[^/]+)/pull/([0-9]+)")
    if r and n then
      return r, n
    end
  end
  return nil, nil
end

function M.pr_states(rows, events)
  rows = type(rows) == "table" and rows or {}
  events = type(events) == "table" and events or {}
  local changed = {}
  for _, e in ipairs(events) do
    local pl = type(e.payload) == "table" and e.payload or {}
    local repo, num = pr_key(pl)
    if repo and num then
      local key = tostring(e.org or "") .. "|" .. repo .. "#" .. num
      local cur = changed[key] or rows[key]
      local w_u = tostring(pl.updated_at or "")
      local w_t = tostring(e.ts or "")
      local take = false
      if cur == nil then
        take = true
      else
        local c_pl = type(cur.payload) == "table" and cur.payload or {}
        local c_u = tostring(c_pl.updated_at or "")
        local c_t = tostring(cur.ts or "")
        if w_u > c_u or (w_u == c_u and w_t >= c_t) then
          take = true
        end
      end
      if take then
        changed[key] = as_row(e)
      end
    end
  end
  return changed
end

-- 4. diffs_applied (version "1"): of.diff_applied
function M.diffs_applied(rows, events)
  events = type(events) == "table" and events or {}
  local changed = {}
  for _, e in ipairs(events) do
    if type(e.event_id) == "string" and e.event_id ~= "" then
      local pl = type(e.payload) == "table" and e.payload or {}
      local slim = {}
      if pl.id ~= nil then slim.id = pl.id end
      if pl.kind ~= nil then slim.kind = pl.kind end
      if pl.org ~= nil then slim.org = pl.org end
      changed[e.event_id] = as_row(e, slim)
    end
  end
  return changed
end

-- 5. loop_events (version "3"): development-loop events
function M.loop_events(rows, events)
  events = type(events) == "table" and events or {}
  local changed = {}
  for _, e in ipairs(events) do
    if type(e.event_id) == "string" and e.event_id ~= "" then
      changed[e.event_id] = as_row(e)
    end
  end
  return changed
end

-- 6. handover_scopes (version "1"): active accepted/blocked handovers with a scope
function M.handover_scopes(rows, events)
  rows = type(rows) == "table" and rows or {}
  events = type(events) == "table" and events or {}
  local changed = {}
  for _, e in ipairs(events) do
    local p = type(e.payload) == "table" and e.payload or {}
    local hid = p.handover_id or p.id or e.event_id
    if type(hid) == "string" and hid ~= "" then
      local cur = shallow_copy(changed[hid] or rows[hid])
      cur.id = hid
      cur.org = p.org or e.org or cur.org
      cur.from = p.from or e.position or cur.from
      cur.to = p.to or cur.to
      if p.scope ~= nil then cur.scope = p.scope end
      if p.files ~= nil then cur.files = p.files end
      local n = e.name
      if n == "of.handover_created" then
        cur.state = cur.state or "open"
        cur.ts = e.ts
      elseif n == "of.handover_accepted" then
        cur.state = "accepted"
        cur.updated_at = e.ts
      elseif n == "of.handover_blocked" then
        cur.state = "blocked"
        cur.updated_at = e.ts
      elseif n == "of.handover_closed" or n == "of.handover_completed" then
        cur.state = "closed"
        cur.updated_at = e.ts
      end
      changed[hid] = cur
    end
  end
  return changed
end

return M
