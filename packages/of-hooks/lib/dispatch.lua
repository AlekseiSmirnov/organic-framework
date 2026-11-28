-- Unified hook dispatcher: runs subscribed Lua handlers in order, short-circuiting on deny (fail-closed on bad return).
local M = {}

function M.run(event, handlers, ctx)
  local warnings = {}
  local records = {}
  local inject = {}

  for _, h in ipairs(handlers or {}) do
    local res = h.fn(event, ctx)
    if type(res) ~= "table" then
      return {
        decision = "deny",
        by       = h.name or "of-hooks",
        rule     = "invalid_handler_return",
        reason   = "hook handler returned non-table (" .. type(res) .. "); failing closed",
        warnings = warnings,
        records  = records,
        inject   = inject,
      }
    end
    if type(res.records) == "table" then
      for _, r in ipairs(res.records) do records[#records + 1] = r end
    end
    if type(res.inject) == "string" and res.inject ~= "" then
      inject[#inject + 1] = res.inject
    end
    local dec = res.decision
    if dec == "deny" or dec == "stop" then
      return {
        decision = "deny",
        by       = res.by or h.name or "of-hooks",
        rule     = res.rule,
        reason   = res.reason or "denied by hook",
        warnings = warnings,
        records  = records,
        inject   = inject,
      }
    elseif dec == "warn" then
      warnings[#warnings + 1] = {
        by     = res.by or h.name or "of-hooks",
        rule   = res.rule,
        reason = res.reason or "",
      }
    elseif dec ~= "allow" and dec ~= "pass" then
      return {
        decision = "deny",
        by       = res.by or h.name or "of-hooks",
        rule     = "invalid_decision",
        reason   = "hook handler returned unknown decision " .. tostring(dec) .. "; failing closed",
        warnings = warnings,
        records  = records,
        inject   = inject,
      }
    end
  end

  return {
    decision = "allow",
    warnings = warnings,
    records  = records,
    inject   = inject,
  }
end

return M
