-- Structural validator for `of-org-topology`.
-- Validates realms, cadences, lifetime classes, 1-hop escalation (no cycles,
-- structure keeper out of ops chains), external_builder boundaries, and RFC 0007
-- single-decider ownership cells. Warn-only by default (enforce = false).
local schema = require "lib.schema"

local M = {}

local function normalize_positions(cfg)
  local out = {}
  local raw = type(cfg) == "table" and cfg.positions or {}
  if type(raw) ~= "table" then return out end
  -- Support both array-of-tables and map-by-name
  if #raw > 0 then
    for _, p in ipairs(raw) do
      if type(p) == "table" and type(p.name) == "string" then
        out[p.name] = p
      end
    end
  else
    for name, p in pairs(raw) do
      if type(p) == "table" then
        local copy = {}
        for k, v in pairs(p) do copy[k] = v end
        copy.name = copy.name or tostring(name)
        out[copy.name] = copy
      end
    end
  end
  return out
end

function M.validate(cfg, settings)
  local merged_settings = {}
  if type(cfg) == "table" and type(cfg.settings) == "table" then
    for k, v in pairs(cfg.settings) do merged_settings[k] = v end
  end
  if type(settings) == "table" then
    for k, v in pairs(settings) do merged_settings[k] = v end
  end
  local s = schema.normalize_settings(merged_settings)
  local sev = schema.severity(s, "error")

  local findings = {}
  local function add(code, msg, fix, custom_sev)
    findings[#findings + 1] = {
      severity = custom_sev or sev,
      code     = code,
      message  = msg,
      fix      = fix or "",
    }
  end

  local positions = normalize_positions(cfg)
  local names = schema.sorted_keys(positions)

  local resident_by_realm = { value = 0, ops = 0, admin = 0 }
  local cell_deciders = {}

  for _, name in ipairs(names) do
    local p = positions[name]
    if schema.is_active(p.status) then
      local realm = tostring(p.realm or ""):lower()
      local cadence = tostring(p.cadence or "resident"):lower()
      local lifetime = tostring(p.lifetime or "durable"):lower()
      local role = tostring(p.role or ""):lower()

      if realm ~= "" and not schema.REALMS[realm] then
        add("invalid_realm",
            string.format("%s has unknown realm '%s'", name, realm),
            "use one of: value, ops, admin")
      elseif realm == "" then
        add("missing_realm",
            string.format("%s does not declare a realm", name),
            "set realm = 'value' | 'ops' | 'admin'")
      end

      if not schema.CADENCES[cadence] then
        add("invalid_cadence",
            string.format("%s has unknown cadence '%s'", name, cadence),
            "use one of: resident, scheduled, on_demand, external_builder")
      end

      if not schema.LIFETIMES[lifetime] then
        add("invalid_lifetime",
            string.format("%s has unknown lifetime '%s'", name, lifetime),
            "use one of: durable, bounded, ephemeral")
      end

      -- Resident admin discipline
      if cadence == "resident" and schema.REALMS[realm] then
        resident_by_realm[realm] = resident_by_realm[realm] + 1
        if realm == "admin" and not schema.ADMIN_RESIDENT_ROLES[role] and not schema.is_nonempty(p.override_reason) then
          add("admin_resident_without_basis",
              string.format("%s is realm='admin' with cadence='resident' (role='%s')", name, role),
              "move sporadic admin/compliance roles to cadence='scheduled' or 'on_demand', or state override_reason")
        end
      end

      -- Scheduled positions need a schedule
      if cadence == "scheduled" and not schema.is_nonempty(p.schedule) then
        add("missing_schedule",
            string.format("%s has cadence='scheduled' without a schedule expression", name),
            "set schedule (e.g. cron expression or calendar trigger)")
      end

      -- External builder contract guards
      if cadence == "external_builder" then
        if p.has_live_pane == true then
          add("external_builder_has_pane",
              string.format("%s is external_builder but claims a resident pane", name),
              "remove resident pane; external_builder communicates strictly via boundary artifacts")
        end
        if type(p.prod_write_doors) == "table" and #p.prod_write_doors > 0 then
          add("external_builder_prod_doors",
              string.format("%s is external_builder with prod-write doors", name),
              "route production applies through the named ops_counterpart")
        end
        if s.require_ops_counterpart and not schema.is_nonempty(p.ops_counterpart) then
          add("missing_ops_counterpart",
              string.format("%s is external_builder without an ops_counterpart", name),
              "set ops_counterpart to a live ops position that deploys and soaks its PRs")
        elseif schema.is_nonempty(p.ops_counterpart) then
          local cp = positions[p.ops_counterpart]
          if not cp or not schema.is_active(cp.status) then
            add("inactive_ops_counterpart",
                string.format("%s points to inactive or missing ops_counterpart '%s'", name, tostring(p.ops_counterpart)),
                "assign an active ops position as ops_counterpart")
          end
        end
        if schema.is_nonempty(p.boundary) and not schema.BOUNDARIES[tostring(p.boundary):lower()] then
          add("invalid_boundary",
              string.format("%s has unknown boundary '%s'", name, tostring(p.boundary)),
              "use one of: github_pr, issue_tracker, of_handover, of_ask")
        end
      end

      -- Bounded projects must state explicit close criteria
      if lifetime == "bounded" and not schema.is_nonempty(p.close_criteria) then
        add("bounded_missing_close_criteria",
            string.format("%s has lifetime='bounded' without close_criteria", name),
            "define explicit close_criteria so bounded projects retire when done instead of becoming zombie panes")
      end

      -- Single-hop escalation target validation (supports escalates_to or reports_to alias)
      local esc = p.escalates_to or p.reports_to
      if schema.is_nonempty(esc) then
        local target_name = tostring(esc)
        local target = positions[target_name]
        if target_name == name then
          add("self_escalation",
              string.format("%s escalates to itself", name),
              "point escalates_to to a single owning coordinator or human owner")
        elseif not target or not schema.is_active(target.status) then
          add("dangling_escalation",
              string.format("%s escalates_to unknown or inactive position '%s'", name, target_name),
              "point escalates_to to an active owning position")
        else
          local trole = tostring(target.role or ""):lower()
          if realm == "ops" and schema.STRUCTURE_KEEPER_ROLES[trole] then
            add("structure_keeper_in_ops_chain",
                string.format("ops position %s escalates_to structure keeper %s", name, target_name),
                "keep the structure keeper out of operational chains; escalate ops issues to the unit owner or conductor")
          end
        end
      end

      -- RFC 0007 single-decider check across Ownership Cells
      if type(p.owns) == "table" then
        for _, cell in ipairs(p.owns) do
          if type(cell) == "table" and schema.is_nonempty(cell.system) and schema.is_nonempty(cell.method) then
            local m = tostring(cell.method):lower()
            if not schema.CELL_METHODS[m] then
              add("unknown_cell_method",
                  string.format("%s owns unknown cell method '%s' on %s", name, m, tostring(cell.system)),
                  "use a standard RFC 0007 method (research, model, build, verify, operate, measure, account, secure, data)")
            end
            if cell.decides == true then
              local key = tostring(cell.system) .. "::" .. m
              cell_deciders[key] = cell_deciders[key] or {}
              cell_deciders[key][#cell_deciders[key] + 1] = name
            end
          end
        end
      end
    end
  end

  -- Cycle detection in escalates_to graph
  for _, start in ipairs(names) do
    local p = positions[start]
    if schema.is_active(p.status) then
      local seen = {}
      local cur = start
      local steps = 0
      while cur and steps < 32 do
        if seen[cur] then
          if cur == start then
            add("escalation_cycle",
                string.format("escalation cycle detected involving %s", start),
                "break the escalates_to cycle so escalations terminate at the owner")
          end
          break
        end
        seen[cur] = true
        local node = positions[cur]
        cur = node and (node.escalates_to or node.reports_to) or nil
        steps = steps + 1
      end
    end
  end

  -- Multiple deciders on the same RFC 0007 cell
  for _, ckey in ipairs(schema.sorted_keys(cell_deciders)) do
    local decs = cell_deciders[ckey]
    if #decs > 1 then
      table.sort(decs)
      add("duplicate_cell_decider",
          string.format("cell %s has %d deciders (%s)", ckey, #decs, table.concat(decs, ", ")),
          "RFC 0007 allows multiple doers on a cell but at most one decider")
    end
  end

  -- Optional pre-apply check: refuse/warn parking a position that still owns open asks
  local open_asks = type(cfg) == "table" and type(cfg.open_asks) == "table" and cfg.open_asks or {}
  for _, a in ipairs(open_asks) do
    if type(a) == "table" and (a.state == nil or a.state == "open" or a.state == "escalated") then
      local aid = tostring(a.ref or a.event_id or a.id or "?")
      local apos = tostring(a.position or "")
      local owner = positions[apos]
      if apos == "" or not owner or not schema.is_active(owner.status) then
        add("orphan_ask",
            string.format("open ask '%s' is owned by inactive or missing position '%s'", aid, apos),
            "reassign open asks with `of asks reassign --from-position <old> --to <successor>` before applying the reorg diff")
      end
    end
  end

  -- Admin resident budget check
  if resident_by_realm.admin > s.max_resident_admin then
    add("admin_resident_budget",
        string.format("%d resident admin positions exceed budget (%d)", resident_by_realm.admin, s.max_resident_admin),
        "convert sporadic admin/compliance positions to scheduled or on_demand checklists")
  end

  local errors, warns = 0, 0
  for _, f in ipairs(findings) do
    if f.severity == "error" then errors = errors + 1 else warns = warns + 1 end
  end

  return {
    ok       = (errors == 0),
    errors   = errors,
    warnings = warns,
    summary  = {
      resident_value = resident_by_realm.value,
      resident_ops   = resident_by_realm.ops,
      resident_admin = resident_by_realm.admin,
      resident_total = resident_by_realm.value + resident_by_realm.ops + resident_by_realm.admin,
    },
    findings = findings,
  }
end

return M
