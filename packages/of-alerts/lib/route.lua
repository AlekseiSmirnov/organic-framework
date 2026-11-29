-- Active-position alert routing and pre-apply config validation for `of-alerts`.
local M = {}

M.DEFAULTS = {
  default_tier          = 1,
  max_auto_attempts     = 2,
  max_allowed_attempts  = 10,
  cooldown_s            = 900,
  default_sla_unacked_s = 1800,
}

local INACTIVE_STATUSES = {
  retired    = true,
  parked     = true,
  finished   = true,
  closed     = true,
  left       = true,
  superseded = true,
}

local CUSTODY_KEYWORDS = {
  "custody",
  "treasury",
  "withdrawal",
  "signing",
  "signer",
  "private_key",
  "seed_phrase",
  "wallet_transfer",
}

local function is_nonempty(v)
  if type(v) == "string" then return v:match("%S") ~= nil end
  if type(v) == "table" then return next(v) ~= nil end
  return v ~= nil and v ~= false
end

local function is_array(t)
  if type(t) ~= "table" then return false end
  return t[1] ~= nil
end

-- Checks whether `pos` is an active position according to `active_positions`.
-- Supports:
--   nil                                    -> true (unchecked)
--   { "acme_k8s", "acme_obs" }             -> array of active names
--   { acme_k8s = true, acme_old = false }  -> boolean map
--   { acme_k8s = { status = "active" } }   -> registry status map
function M.is_active_position(active_positions, pos)
  if active_positions == nil then return true end
  if not is_nonempty(pos) then return false end
  if is_array(active_positions) then
    for _, name in ipairs(active_positions) do
      if name == pos then return true end
    end
    return false
  end
  local entry = active_positions[pos]
  if entry == nil then return false end
  if type(entry) == "boolean" then return entry end
  if type(entry) == "table" then
    local st = string.lower(tostring(entry.status or "active"))
    return not INACTIVE_STATUSES[st]
  end
  return true
end

local function match_value_exact_or_ci(actual, expected)
  if actual == nil then return false end
  local a = string.lower(tostring(actual))
  if type(expected) == "table" then
    for _, item in ipairs(expected) do
      if a == string.lower(tostring(item)) then return true end
    end
    return false
  end
  return a == string.lower(tostring(expected))
end

local function match_string_or_pattern(actual, expected)
  if actual == nil then return false end
  local a = tostring(actual)
  if type(expected) == "table" then
    for _, item in ipairs(expected) do
      if match_string_or_pattern(a, item) then return true end
    end
    return false
  end
  local e = tostring(expected)
  if a == e then return true end
  if string.lower(a) == string.lower(e) then return true end
  local ok, found = pcall(string.find, a, e)
  return ok and found ~= nil
end

local function match_pattern_in_text(haystack, expected)
  if type(expected) == "table" then
    for _, item in ipairs(expected) do
      if match_pattern_in_text(haystack, item) then return true end
    end
    return false
  end
  local needle = tostring(expected)
  if string.find(string.lower(haystack), string.lower(needle), 1, true) then
    return true
  end
  local ok, found = pcall(string.find, haystack, needle)
  return ok and found ~= nil
end

local function rule_matches(rule, signal)
  local m = type(rule.match) == "table" and rule.match or rule
  local labels = type(signal.labels) == "table" and signal.labels or {}

  if m.source ~= nil then
    if not match_value_exact_or_ci(signal.source, m.source) then return false end
  end

  if m.channel ~= nil then
    local ch = signal.channel or labels.channel_name or labels.channel_id
    if not match_string_or_pattern(ch, m.channel) then return false end
  end

  if m.severity ~= nil then
    if not match_value_exact_or_ci(signal.severity, m.severity) then return false end
  end

  if type(m.labels) == "table" then
    for k, expected in pairs(m.labels) do
      local actual = labels[k]
      if actual == nil and k == "namespace" then
        actual = signal.scope
      end
      if not match_string_or_pattern(actual, expected) then
        return false
      end
    end
  end

  if m.pattern ~= nil then
    local haystack = tostring(signal.title or "") .. "\n" .. tostring(signal.body or "")
    if not match_pattern_in_text(haystack, m.pattern) then return false end
  end

  return true
end

local function sorted_rules(rules)
  local indexed = {}
  if type(rules) ~= "table" then return indexed end
  for idx, r in ipairs(rules) do
    if type(r) == "table" then
      indexed[#indexed + 1] = {
        idx      = idx,
        priority = tonumber(r.priority) or (1000 + idx),
        rule     = r,
      }
    end
  end
  table.sort(indexed, function(a, b)
    if a.priority ~= b.priority then return a.priority < b.priority end
    return a.idx < b.idx
  end)
  return indexed
end

local function rule_touches_custody(rule)
  if rule.custody_or_money == true then return true end
  local m = type(rule.match) == "table" and rule.match or rule
  if type(m.labels) == "table" then
    for k, v in pairs(m.labels) do
      local lk = string.lower(tostring(k))
      local lv = string.lower(tostring(v))
      if lk == "custody" or lk == "money" then return true end
      for _, kw in ipairs(CUSTODY_KEYWORDS) do
        if lv:find(kw, 1, true) then return true end
      end
    end
  end
  if type(m.pattern) == "string" then
    local lp = string.lower(m.pattern)
    for _, kw in ipairs(CUSTODY_KEYWORDS) do
      if lp:find(kw, 1, true) then return true end
    end
  end
  return false
end

-- Route a normalized signal using org-declared `cfg.rules` in priority order.
-- Validates target `owner` against `cfg.active_positions`; falls back to `cfg.default_owner`
-- with warning `retired_or_unknown_route_target` rather than routing to an inactive position.
-- On fallback, never inherits Tier 2 auto-remediation, runbook, or allowed_actions onto the
-- fallback owner (downgrades 2 -> 1 with `tier2_downgraded_on_fallback`), and if `default_owner`
-- itself is inactive when `active_positions` is supplied, emits `fallback_owner_inactive` and
-- forces `tier = 0` with `escalate_to_ask = true`.
function M.route(signal, cfg)
  local sig = type(signal) == "table" and signal or {}
  local c   = type(cfg) == "table" and cfg or {}

  local warnings = {}
  local matched = nil
  local matched_name = "default"

  for _, item in ipairs(sorted_rules(c.rules)) do
    if rule_matches(item.rule, sig) then
      matched = item.rule
      matched_name = tostring(matched.id or matched.name or ("rule_" .. tostring(item.idx)))
      break
    end
  end

  local default_owner = tostring(c.default_owner or "conductor")
  local target_owner = matched and matched.owner or default_owner
  local owner = target_owner
  local fell_back = false

  local tier = matched and matched.tier
  if tier == nil then
    tier = tonumber(c.default_tier) or M.DEFAULTS.default_tier
  end

  local runbook = matched and matched.runbook or nil
  local allowed_actions = (matched and type(matched.allowed_actions) == "table") and matched.allowed_actions or {}
  local verify_probe = matched and matched.verify_probe or nil
  local fallback_downgraded = false
  local escalate_to_ask = false

  if not M.is_active_position(c.active_positions, target_owner) then
    fell_back = true
    warnings[#warnings + 1] = {
      code     = "retired_or_unknown_route_target",
      target   = target_owner,
      fallback = default_owner,
      rule     = matched_name,
      message  = string.format(
        "rule '%s' targeted inactive or unknown position '%s'; fell back to '%s'",
        matched_name, tostring(target_owner), default_owner
      ),
    }
    owner = default_owner

    -- Never inherit Tier 2 auto-remediation, runbook, or allowed_actions onto a fallback owner.
    if tier == 2 then
      tier = 1
      fallback_downgraded = true
      warnings[#warnings + 1] = {
        code     = "tier2_downgraded_on_fallback",
        target   = target_owner,
        fallback = default_owner,
        rule     = matched_name,
        message  = string.format(
          "downgraded rule '%s' from tier 2 to tier 1 on fallback to '%s' and cleared runbook/allowed_actions",
          matched_name, default_owner
        ),
      }
    end
    runbook = nil
    allowed_actions = {}
    verify_probe = nil

    -- Verify the fallback default_owner itself is active when active_positions is supplied.
    if not M.is_active_position(c.active_positions, default_owner) then
      tier = 0
      escalate_to_ask = true
      warnings[#warnings + 1] = {
        code     = "fallback_owner_inactive",
        target   = target_owner,
        fallback = default_owner,
        rule     = matched_name,
        message  = string.format(
          "fallback default_owner '%s' for rule '%s' is inactive or unknown; forcing tier 0 and escalate_to_ask",
          default_owner, matched_name
        ),
      }
    end
  end

  return {
    owner               = owner,
    tier                = tier,
    runbook             = runbook,
    allowed_actions     = allowed_actions,
    verify_probe        = verify_probe,
    max_auto_attempts   = tonumber(matched and matched.max_auto_attempts) or tonumber(c.max_auto_attempts) or M.DEFAULTS.max_auto_attempts,
    cooldown_s          = tonumber(matched and matched.cooldown_s) or tonumber(c.cooldown_s) or M.DEFAULTS.cooldown_s,
    sla_unacked_s       = tonumber(matched and matched.sla_unacked_s) or tonumber(c.default_sla_unacked_s) or M.DEFAULTS.default_sla_unacked_s,
    matched_rule        = matched_name,
    fell_back           = fell_back,
    fallback_downgraded = fallback_downgraded,
    escalate_to_ask     = escalate_to_ask,
    warnings            = warnings,
  }
end

-- Pre-apply validator for org alert routing config (`config/alerts.lua`).
-- Refuses:
--   - rules targeting retired/parked/unknown positions
--   - unbounded Tier 2 rules (missing runbook, verify_probe, allowed_actions, or finite max_auto_attempts)
--   - Tier 2 rules on custody/money paths
function M.validate_config(cfg)
  local c = type(cfg) == "table" and cfg or {}
  local findings = {}

  local function add(sev, code, rule_id, msg, fix)
    findings[#findings + 1] = {
      severity = sev,
      code     = code,
      rule     = rule_id,
      message  = msg,
      fix      = fix or "",
    }
  end

  if not is_nonempty(c.default_owner) then
    add("error", "missing_default_owner", "default",
        "alert config must declare a non-empty default_owner",
        "set default_owner to an active operations or observability keeper")
  elseif not M.is_active_position(c.active_positions, c.default_owner) then
    add("error", "retired_or_unknown_default_owner", "default",
        string.format("default_owner '%s' is not an active position", tostring(c.default_owner)),
        "update default_owner to an active position in config/organization.lua")
  end

  if is_nonempty(c.storm_owner) and not M.is_active_position(c.active_positions, c.storm_owner) then
    add("error", "retired_or_unknown_storm_owner", "storm",
        string.format("storm_owner '%s' is not an active position", tostring(c.storm_owner)),
        "update storm_owner to an active position")
  end

  local rules = type(c.rules) == "table" and c.rules or {}
  for idx, rule in ipairs(rules) do
    local rid = tostring(rule.id or rule.name or ("rule_" .. tostring(idx)))

    if not is_nonempty(rule.owner) then
      add("error", "missing_route_owner", rid,
          string.format("rule '%s' has no target owner", rid),
          "set owner to an active position")
    elseif not M.is_active_position(c.active_positions, rule.owner) then
      add("error", "retired_or_unknown_route_target", rid,
          string.format("rule '%s' targets inactive or unknown position '%s'", rid, tostring(rule.owner)),
          "reassign rule.owner to an active position")
    end

    local tier = rule.tier
    if tier == nil then tier = tonumber(c.default_tier) or M.DEFAULTS.default_tier end
    if tier ~= 0 and tier ~= 1 and tier ~= 2 then
      add("error", "invalid_tier", rid,
          string.format("rule '%s' declares invalid tier '%s' (must be 0, 1, or 2)", rid, tostring(tier)),
          "set tier to 0 (observe_only), 1 (auto_triage), or 2 (auto_remediate)")
    end

    if tier == 2 then
      if not is_nonempty(rule.runbook) then
        add("error", "tier2_missing_runbook", rid,
            string.format("Tier 2 rule '%s' must declare a runbook", rid),
            "specify runbook path/id or downgrade rule to tier = 1")
      end
      if not is_nonempty(rule.verify_probe) then
        add("error", "tier2_missing_verify_probe", rid,
            string.format("Tier 2 rule '%s' must declare a mandatory verify_probe", rid),
            "specify a read-only post-action verify_probe or downgrade rule to tier = 1")
      end
      if type(rule.allowed_actions) ~= "table" or #rule.allowed_actions == 0 then
        add("error", "tier2_missing_allowed_actions", rid,
            string.format("Tier 2 rule '%s' must declare a bounded allowed_actions list", rid),
            "enumerate explicit allowed_actions or downgrade rule to tier = 1")
      end
      local max_att = rule.max_auto_attempts
      if type(max_att) ~= "number" or max_att < 1 or max_att > M.DEFAULTS.max_allowed_attempts or math.floor(max_att) ~= max_att then
        add("error", "tier2_unbounded_attempts", rid,
            string.format("Tier 2 rule '%s' must declare bounded integer max_auto_attempts in [1, %d] (got %s)",
              rid, M.DEFAULTS.max_allowed_attempts, tostring(max_att)),
            "set max_auto_attempts = 2 (recommended)")
      end
      if rule_touches_custody(rule) then
        add("error", "tier2_custody_forbidden", rid,
            string.format("Tier 2 auto-remediation is forbidden on custody/money rule '%s'", rid),
            "downgrade to tier = 1 so custody/money alerts always verify live and escalate via of ask")
      end
    end
  end

  local errors, warns = 0, 0
  for _, f in ipairs(findings) do
    if f.severity == "error" then errors = errors + 1 else warns = warns + 1 end
  end

  return {
    ok       = (errors == 0),
    errors   = errors,
    warnings = warns,
    findings = findings,
  }
end

return M
