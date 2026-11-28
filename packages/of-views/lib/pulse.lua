-- Pure-Lua periodic pulse evaluator: stale/dead-end asks, escalation checks, stalled positions.
-- Runs natively inside `of-rs listen` with zero Python.

local M = {}

local function parse_iso_approx(ts)
  if type(ts) ~= "string" then return nil end
  local y, mo, d, h, mi, s = ts:match("^(%d%d%d%d)%-(%d%d)%-(%d%d)T(%d%d):(%d%d):(%d%d)")
  if not y then return nil end
  -- Approximate UTC epoch seconds (good to <1 day accuracy across months, exact for diffs within same month)
  local yn, mon, dn = tonumber(y), tonumber(mo), tonumber(d)
  local hn, min, sn = tonumber(h), tonumber(mi), tonumber(s)
  local days_before_month = { 0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334 }
  local leaps = math.floor((yn - 1969) / 4)
  if (yn % 4 == 0) and mon > 2 then leaps = leaps + 1 end
  local days = (yn - 1970) * 365 + leaps + (days_before_month[mon] or 0) + (dn - 1)
  return days * 86400 + hn * 3600 + min * 60 + sn
end

function M.evaluate(input)
  input = type(input) == "table" and input or {}
  local now = tonumber(input.now_epoch) or 0
  local asks = type(input.asks) == "table" and input.asks or {}
  local positions = type(input.positions) == "table" and input.positions or {}
  local stale_s = tonumber(input.stale_s) or (4 * 3600)
  local dead_end_s = tonumber(input.dead_end_s) or (24 * 3600)
  local escalate_s = tonumber(input.escalate_s) or (2 * 3600)

  local open_count = 0
  local stale = {}
  local dead_end = {}
  local escalation_due = {}

  for _, a in ipairs(asks) do
    if a.state == "open" then
      open_count = open_count + 1
      local t0 = parse_iso_approx(a.ts)
      local age = (t0 and now > t0) and (now - t0) or 0
      if age >= dead_end_s then
        dead_end[#dead_end + 1] = { event_id = a.event_id, ref = a.ref, position = a.position, age_s = math.floor(age) }
      elseif age >= stale_s then
        stale[#stale + 1] = { event_id = a.event_id, ref = a.ref, position = a.position, age_s = math.floor(age) }
      end
      if a.to and a.to ~= "founder" and a.to ~= "" and age >= escalate_s then
        escalation_due[#escalation_due + 1] = {
          event_id = a.event_id,
          ref = a.ref,
          position = a.position,
          to = a.to,
          age_s = math.floor(age),
        }
      end
    end
  end

  local waiting_owner = {}
  for _, p in ipairs(positions) do
    if p.state == "waiting" and (p.waiting_on == "founder" or p.waiting_on == "owner") then
      waiting_owner[#waiting_owner + 1] = {
        position = p.name,
        kind = "waiting_owner",
        on = p.waiting_on,
      }
    end
  end

  return {
    summary = {
      open_asks = open_count,
      stale_asks = #stale,
      dead_end_asks = #dead_end,
      escalation_due = #escalation_due,
      waiting_owner = #waiting_owner,
    },
    stale = stale,
    dead_end = dead_end,
    escalation_due = escalation_due,
    positions = waiting_owner,
  }
end

return M
