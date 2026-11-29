-- Shared schema constants, defaults, and helpers for `of-org-topology`.
local M = {}

M.REALMS = {
  value = true,
  ops   = true,
  admin = true,
}

M.CADENCES = {
  resident         = true,
  scheduled        = true,
  on_demand        = true,
  external_builder = true,
}

M.LIFETIMES = {
  durable   = true,
  bounded   = true,
  ephemeral = true,
}

M.BOUNDARIES = {
  github_pr     = true,
  issue_tracker = true,
  of_handover   = true,
  of_ask        = true,
}

M.CELL_METHODS = {
  research = true,
  model    = true,
  build    = true,
  verify   = true,
  operate  = true,
  measure  = true,
  account  = true,
  secure   = true,
  data     = true,
}

M.ADMIN_RESIDENT_ROLES = {
  conductor        = true,
  owner            = true,
  admin_lead       = true,
  org              = true,
  structure_keeper = true,
}

M.STRUCTURE_KEEPER_ROLES = {
  org              = true,
  structure_keeper = true,
}

M.INACTIVE_STATUSES = {
  finished   = true,
  retired    = true,
  closed     = true,
  parked     = true,
  left       = true,
  superseded = true,
}

M.DEFAULTS = {
  enforce                  = false,
  effective_context_tokens = 120000,
  context_ceiling          = 1.0,
  seat_cost                = 10.0,
  dormant_seat_cost        = 14.0,
  lambda_context           = 90.0,
  lambda_comm              = 1.0,
  lambda_door              = 120.0,
  lambda_domain            = 120.0,
  lambda_release           = 12.0,
  max_resident_admin       = 2,
  max_open_owner_asks      = 15,
  stale_owner_ask_days     = 7,
  max_value_pool_share     = 0.60,
  require_ops_counterpart  = true,
  require_delivery_packet  = true,
}

function M.normalize_settings(settings)
  local s = type(settings) == "table" and settings or {}
  local out = {}
  for k, v in pairs(M.DEFAULTS) do
    if s[k] == nil then
      out[k] = v
    else
      out[k] = s[k]
    end
  end
  return out
end

function M.is_active(status)
  local st = tostring(status or "active"):lower()
  return not M.INACTIVE_STATUSES[st]
end

function M.is_nonempty(val)
  if type(val) == "string" then
    return val:match("%S") ~= nil
  elseif type(val) == "table" then
    return next(val) ~= nil
  end
  return val ~= nil and val ~= false
end

function M.severity(cfg, hard_sev)
  if cfg.enforce == true then
    return hard_sev or "error"
  end
  return "warn"
end

function M.sorted_keys(tbl)
  local keys = {}
  for k in pairs(tbl) do
    keys[#keys + 1] = k
  end
  table.sort(keys)
  return keys
end

return M
