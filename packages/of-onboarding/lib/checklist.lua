-- Pure-Lua dynamic onboarding checklist: checks only what the org's installed packages actually declare.
local M = {}

function M.evaluate(state, settings)
  state = type(state) == "table" and state or {}
  local present = {}
  for _, p in ipairs(state.files or {}) do present[p] = true end

  -- Required files come dynamically from the host's Benchfile.lock inspection (no hardcoded org opinions!)
  local expected = state.expected_files
  if type(expected) ~= "table" or #expected == 0 then
    expected = {
      { path = "Benchfile",      next_step = "create Benchfile" },
      { path = "Benchfile.lock", next_step = "run `of bench install`" },
    }
  end

  local missing = {}
  for _, item in ipairs(expected) do
    local p = type(item) == "table" and item.path or tostring(item)
    local step = type(item) == "table" and item.next_step or ("create or generate " .. p)
    if not present[p] then
      missing[#missing + 1] = { path = p, next_step = step }
    end
  end

  if state.has_active_keeper == false then
    missing[#missing + 1] = {
      path = "config/organization.lua",
      next_step = "add at least one active structure keeper position",
    }
  end

  return {
    ready = (#missing == 0),
    missing = missing,
  }
end

return M
