-- Pure-Lua ask lifecycle projector and owner-queue grouper.
-- Mirrors `view_asks` + `view_ask_groups` semantics with zero Python.

local M = {}

local function trim(s)
  if type(s) ~= "string" then return "" end
  return (s:gsub("^%s+", ""):gsub("%s+$", ""))
end

local function bare_to(to, org)
  if type(to) ~= "string" or trim(to) == "" then return "founder" end
  local t = trim(to)
  local o, p = t:match("^([^:]+):(.+)$")
  if o and p then return p end
  return t
end

local function extract_text(pl)
  if type(pl) ~= "table" then return "" end
  if type(pl.questions) == "table" and type(pl.questions[1]) == "table" and type(pl.questions[1].question) == "string" then
    return pl.questions[1].question
  end
  if type(pl.text) == "string" and #pl.text > 0 then return pl.text end
  if type(pl.question) == "string" and #pl.question > 0 then return pl.question end
  if type(pl.snippet) == "string" and #pl.snippet > 0 then return pl.snippet end
  return ""
end

local function extract_options(pl)
  if type(pl) ~= "table" then return {} end
  if type(pl.questions) == "table" and type(pl.questions[1]) == "table" and type(pl.questions[1].options) == "table" then
    return pl.questions[1].options
  end
  if type(pl.options) == "table" then return pl.options end
  return {}
end

local function ask_kind(r)
  local pl = type(r.payload) == "table" and r.payload or {}
  if r.name == "of.permission_request" then
    return "permission"
  end
  local det = pl.detected_by
  if det == "blocked" then
    return "blocked:" .. tostring(pl.blocked_type or "dialog")
  elseif det == "declared" then
    return "question (declared)"
  elseif pl.source == "pane" then
    return "question (pane)"
  else
    return "question (heuristic)"
  end
end

local function parse_stream(stream)
  if type(stream) ~= "string" then return nil, nil end
  local ask, ver = stream:match("^([0-9a-fA-F%-]+)@v([1-9][0-9]*)$")
  if not ask then return nil, nil end
  return ask, tonumber(ver)
end

local function tokens(text)
  local set = {}
  local count = 0
  -- Split on whitespace and ASCII punctuation so UTF-8/non-ASCII words stay intact
  local lower = string.lower(tostring(text or ""))
  for w in lower:gmatch("[^%s%p]+") do
    if #w >= 2 and not set[w] then
      set[w] = true
      count = count + 1
    end
  end
  return set, count
end

local function jaccard(a_set, a_cnt, b_set, b_cnt)
  if a_cnt == 0 or b_cnt == 0 then return 0.0 end
  local inter = 0
  for k in pairs(a_set) do
    if b_set[k] then inter = inter + 1 end
  end
  if inter == 0 then return 0.0 end
  local union = a_cnt + b_cnt - inter
  if union <= 0 then return 0.0 end
  return inter / union
end

local function older_version(answered_ver, ask)
  if type(answered_ver) ~= "number" then return false end
  return answered_ver < (ask.version or 1)
end

local function suffix_refs(asks)
  local by = {}
  for _, a in ipairs(asks) do
    local plain = a.ref_plain or a.ref
    if type(plain) == "string" and #plain > 0 then
      a.ref_plain = plain
      by[plain] = by[plain] or {}
      by[plain][#by[plain] + 1] = a
    end
  end
  for plain, same in pairs(by) do
    table.sort(same, function(x, y) return tostring(x.event_id) < tostring(y.event_id) end)
    for k, a in ipairs(same) do
      if k == 1 then
        a.ref = plain
      else
        a.ref = plain .. string.char(string.byte("a") + (k - 1))
      end
    end
  end
end

function M.project_and_group(events)
  events = type(events) == "table" and events or {}
  -- Sort by (ts, event_id)
  table.sort(events, function(a, b)
    local ta, tb = tostring(a.ts or ""), tostring(b.ts or "")
    if ta ~= tb then return ta < tb end
    return tostring(a.event_id or "") < tostring(b.event_id or "")
  end)

  -- Apply prompt_origin corrections upfront
  local fixed_origin = {}
  for _, r in ipairs(events) do
    if r.name == "of.prompt_origin" and type(r.payload) == "table" and r.payload.event_id then
      fixed_origin[r.payload.event_id] = r.payload.origin
    end
  end

  local asks = {}
  local by_id = {}
  local open_by_session = {}

  local function close_ask(a, state, closer_id, closer_ts, closer_kind)
    if not a then return end
    if a.state ~= "open" and a.state ~= "candidate" and a.state ~= "claimed" then
      return
    end
    a.state = state
    a.closed_by = closer_id
    a.closed_at = closer_ts
    a.closed_by_kind = closer_kind
    if a.session_id and open_by_session[a.session_id] == a then
      open_by_session[a.session_id] = nil
    end
  end

  for _, r in ipairs(events) do
    local name = r.name
    local pl = type(r.payload) == "table" and r.payload or {}
    local sid = r.session_id

    if name == "of.prompt_origin" then
      -- already applied
    elseif name == "of.agent_question" or name == "of.permission_request" then
      if not (name == "of.agent_question" and pl.subagent == true) then
        local kind = ask_kind(r)
        local det = pl.detected_by
        local is_heur = (kind == "question (heuristic)")
        local init_state = is_heur and "candidate" or "open"
        -- Supersede earlier heuristic/permission in same session
        if sid and open_by_session[sid] then
          local prev = open_by_session[sid]
          if prev.kind == "question (heuristic)" or prev.kind == "permission" then
            close_ask(prev, "superseded", r.event_id, r.ts, name)
          end
        end
        local is_task = (pl.task ~= nil and pl.task ~= false and pl.task ~= "")
        local a = {
          event_id = r.event_id,
          ts = r.ts,
          org = r.org,
          session_id = sid,
          position = r.position or pl.from_position,
          kind = is_task and "task" or kind,
          task = is_task,
          steps = is_task and tostring(pl.steps or pl.task or "") or nil,
          command = is_task and pl.command or nil,
          claimed_at = nil,
          claim = nil,
          text = extract_text(pl),
          options = extract_options(pl),
          state = init_state,
          to = bare_to(pl.to, r.org),
          blocking = (not is_task) and (pl.blocking == true),
          ref = pl.ref,
          ref_plain = pl.ref,
          version = 1,
          delegation = pl.delegation,
          detected_by = det,
          host_id = r.host_id,
        }
        asks[#asks + 1] = a
        by_id[a.event_id] = a
        if sid and init_state == "open" then
          open_by_session[sid] = a
        end
      end
    elseif name == "of.ask_ref" then
      local a = pl.ask_id and by_id[pl.ask_id] or nil
      if a and type(pl.ref) == "string" and #pl.ref > 0 and not a.ref then
        a.ref = pl.ref
        a.ref_plain = pl.ref
      end
    elseif name == "of.ask_reassigned" then
      local a = pl.ask_id and by_id[pl.ask_id] or nil
      local new_pos = type(pl.to_position) == "string" and trim(pl.to_position) or ""
      if a and new_pos ~= "" and (a.state == "open" or a.state == "escalated" or a.state == "claimed") then
        local r_org = type(r.org) == "string" and trim(r.org) or ""
        local a_org = type(a.org) == "string" and trim(a.org) or ""
        local org_ok = (r_org == "" or a_org == "" or r_org == a_org)
        local from_pos = type(pl.from_position) == "string" and trim(pl.from_position) or ""
        local cur_pos = type(a.position) == "string" and trim(a.position) or ""
        local from_ok = (from_pos == "" or from_pos == cur_pos)
        if org_ok and from_ok then
          a.reassigned_from = a.reassigned_from or a.position
          a.position = new_pos
          a.reassigned_at = r.ts
          if type(pl.reason) == "string" and #pl.reason > 0 then
            a.reassigned_reason = pl.reason
          end
        end
      end
    elseif name == "of.ask_amended" then
      local a = pl.ask_id and by_id[pl.ask_id] or nil
      if a and a.state == "open" and not a.claimed_at then
        local same_author = (not a.position or not r.position or a.position == r.position)
        local same_host = (not a.host_id or not r.host_id or a.host_id == r.host_id or r.host_id == "of-server")
        local raw_v = pl.version
        local new_v = nil
        if raw_v == nil then
          new_v = (a.version or 1) + 1
        elseif type(raw_v) == "number" and math.floor(raw_v) == raw_v then
          new_v = raw_v
        end
        if same_author and same_host and new_v and new_v > (a.version or 1) then
          if type(pl.text) == "string" then a.text = pl.text end
          if type(pl.options) == "table" then a.options = pl.options end
          if pl.blocking ~= nil and not a.task then a.blocking = pl.blocking == true end
          if a.task and type(pl.task) == "string" then a.steps = pl.task end
          if a.task and pl.command ~= nil then a.command = pl.command end
          a.version = new_v
        end
      end
    elseif name == "of.agent_question_judged" then
      local a = pl.ask_id and by_id[pl.ask_id] or nil
      if a and a.state == "candidate" then
        if pl.is_question == true or pl.open == true
          or pl.verdict == "owner_question" or pl.verdict == "question"
          or pl.filed_as == "owner_question" then
          a.state = "open"
          if a.session_id then open_by_session[a.session_id] = a end
        else
          close_ask(a, "not_a_question", r.event_id, r.ts, name)
        end
      end
    elseif name == "of.agent_question_answered" then
      local ids = {}
      if type(pl.ask_ids) == "table" and #pl.ask_ids > 0 then
        ids = pl.ask_ids
      elseif pl.ask_id then
        ids = { pl.ask_id }
      end
      local st = (pl.verdict == "not_a_question") and "not_a_question" or "answered"
      local ans_ver = tonumber(pl.version)
      for _, aid in ipairs(ids) do
        local a = by_id[aid]
        if a and not older_version(ans_ver, a) then
          if a.task and a.state == "open" and st ~= "not_a_question" then
            -- Task cards remain open as claimed until the asker verifies completion (done_task)
            local by = tostring(pl.by or r.position or "")
            local is_recipient = (by == "" or by == "founder" or by == "owner" or by == a.to or by == a.position)
            if is_recipient then
              a.claimed_at = r.ts
              a.claim = tostring(pl.answer or "done"):sub(1, 200)
            end
          else
            close_ask(a, st, r.event_id, r.ts, name)
          end
        end
      end
    elseif name == "of.decision_accepted" and pl.kind == "answer" and r.host_id == "of-server" then
      local aid, stream_ver = parse_stream(pl.stream)
      local a = aid and by_id[aid] or nil
      if a and not older_version(stream_ver or tonumber(pl.version), a) then
        local st = (pl.verdict == "not_a_question") and "not_a_question" or "answered"
        if a.task and a.state == "open" and st ~= "not_a_question" then
          a.claimed_at = r.ts
          a.claim = tostring(pl.answer or "done"):sub(1, 200)
        else
          close_ask(a, st, r.event_id, r.ts, name)
        end
      end
    elseif name == "of.state_declared" and (pl.done_task or pl.reopen_task) then
      local is_done = (type(pl.done_task) == "string" and pl.done_task ~= "")
      local raw_tid = is_done and pl.done_task or pl.reopen_task
      if type(raw_tid) == "string" and raw_tid ~= "" then
        local tid = raw_tid
        for _, a in ipairs(asks) do
          local same_asker = (not a.position or not r.position or a.position == r.position)
          if a.task and a.state == "open" and same_asker
            and (a.event_id == tid or a.ref == tid or a.ref_plain == tid or (#tid >= 8 and a.event_id:sub(-#tid) == tid)) then
            if is_done then
              close_ask(a, "done", r.event_id, r.ts, name)
            else
              a.claimed_at = nil
              a.claim = nil
              a.reopened = tostring(pl.note or ""):sub(1, 300)
              a.reopened_at = r.ts
            end
          end
        end
      end
    elseif name == "of.ask_withdrawn" then
      local aid = pl.ask_id or pl.event_id
      if aid and by_id[aid] then
        close_ask(by_id[aid], "withdrawn", r.event_id, r.ts, name)
      end
    elseif name == "of.ask_escalated" then
      local aid = pl.ask_id
      if aid and by_id[aid] and by_id[aid].state == "open" then
        close_ask(by_id[aid], "escalated", r.event_id, r.ts, name)
      end
    elseif name == "of.permission_denied" or (name == "of.permission_resolved" and pl.outcome == "denied") then
      local aid = pl.reply_to or pl.ask_id
      if aid and by_id[aid] then
        close_ask(by_id[aid], "denied", r.event_id, r.ts, name)
      elseif sid and open_by_session[sid] and open_by_session[sid].kind == "permission" then
        close_ask(open_by_session[sid], "denied", r.event_id, r.ts, name)
      end
    elseif name == "of.session_end" then
      if sid and open_by_session[sid] then
        local a = open_by_session[sid]
        if a.kind ~= "question (declared)" then
          close_ask(a, "expired", r.event_id, r.ts, name)
        end
      end
    elseif name == "of.turn_end" then
      if sid and open_by_session[sid] and open_by_session[sid].kind == "permission" then
        close_ask(open_by_session[sid], "answered", r.event_id, r.ts, name)
      end
    elseif name == "of.human_prompt" then
      local origin = fixed_origin[r.event_id] or pl.origin
      if origin ~= "scheduled" and origin ~= "relay" and sid and open_by_session[sid] then
        local a = open_by_session[sid]
        if a.kind == "question (heuristic)" or a.kind == "question (pane)" then
          close_ask(a, "answered", r.event_id, r.ts, name)
        end
      end
    end
  end

  suffix_refs(asks)

  -- Group open founder asks
  local for_owner = {}
  for _, a in ipairs(asks) do
    if a.state == "open" and (a.to == "founder" or a.to == "" or a.to == nil) then
      for_owner[#for_owner + 1] = a
    end
  end

  local groups = {}
  for _, a in ipairs(for_owner) do
    local tset, tcnt = tokens(a.text)
    local placed = false
    for _, g in ipairs(groups) do
      if g.org == a.org and g.kind == a.kind and jaccard(g._tset, g._tcnt, tset, tcnt) >= 0.6 then
        g.ask_ids[#g.ask_ids + 1] = a.event_id
        local who = a.position or "unknown"
        local seen_who = false
        for _, w in ipairs(g.who) do if w == who then seen_who = true end end
        if not seen_who then g.who[#g.who + 1] = who end
        placed = true
        break
      end
    end
    if not placed then
      groups[#groups + 1] = {
        since = a.ts,
        kind = a.kind,
        text = a.text,
        org = a.org,
        who = { a.position or "unknown" },
        ask_ids = { a.event_id },
        first = { ref = a.ref, options = a.options, position = a.position, event_id = a.event_id },
        _tset = tset,
        _tcnt = tcnt,
      }
    end
  end

  local clean_groups = {}
  for _, g in ipairs(groups) do
    clean_groups[#clean_groups + 1] = {
      since = g.since,
      kind = g.kind,
      text = g.text,
      who = g.who,
      ask_ids = g.ask_ids,
      first = g.first,
    }
  end

  return {
    asks = asks,
    groups = clean_groups,
  }
end

return M
