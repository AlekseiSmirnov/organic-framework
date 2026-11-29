-- Live runtime topology & queue health audits for `of-org-topology`.
-- Complements `of-diagnose/lib/org_health.lua` with:
--   1. cadence_mismatch        (idle resident panes that should be scheduled/on_demand)
--   2. orphan_work             (open work whose owner left/parked or external_builder lacks ops_counterpart)
--   3. founder_queue_drag      (open owner asks pileup / stale dead-end cards)
--   4. quota_pool_contention   (value realm starving a subscription pool shared with ops)
--   5. missing_delivery_packet (value/external_builder -> ops handoffs missing required fields)
--   6. unclosed_bounded_project(bounded project active past its expected completion/staleness)
local schema  = require "lib.schema"
local handoff = require "lib.handoff"

local M = {}

function M.audit(snap, settings)
  local cfg = schema.normalize_settings(settings)
  local s = type(snap) == "table" and snap or {}
  local sev = schema.severity(cfg, "error")

  local findings = {}
  local function add(code, msg, fix, custom_sev)
    findings[#findings + 1] = {
      severity = custom_sev or sev,
      code     = code,
      message  = msg,
      fix      = fix or "",
    }
  end

  local pos_by_name = {}
  local positions = type(s.positions) == "table" and s.positions or {}
  for _, p in ipairs(positions) do
    if type(p) == "table" and type(p.name) == "string" then
      pos_by_name[p.name] = p
      if schema.is_active(p.status) then
        local cadence = tostring(p.cadence or "resident"):lower()
        local realm = tostring(p.realm or ""):lower()
        local lifetime = tostring(p.lifetime or "durable"):lower()
        local turns = tonumber(p.turns_7d) or 0
        local commits = tonumber(p.commits_30d) or 0

        -- 1. Cadence mismatch: resident position sitting dormant
        if cadence == "resident" and p.has_live_pane == true and turns <= 1 and commits < 5 then
          local hint = (realm == "admin")
            and "reclassify to cadence='scheduled' or 'on_demand' with Bench checklists"
            or "park or reclassify to cadence='on_demand' / bounded project instead of holding a resident pane"
          add("cadence_mismatch",
              string.format("%s (%s/%s) is resident with live pane but had %d turns/7d and %d commits/30d",
                p.name, realm ~= "" and realm or "?", lifetime, turns, commits),
              hint)
        end

        -- 6. Unclosed bounded project
        if lifetime == "bounded" and p.mandate_done == true then
          add("unclosed_bounded_project",
              string.format("bounded position %s has mandate_done=true but is still active", p.name),
              "close the bounded project and retire its pane so it does not become a zombie resident")
        end
      end
    end
  end

  -- 2. Orphan works
  local works = type(s.works) == "table" and s.works or {}
  for _, w in ipairs(works) do
    if type(w) == "table" and schema.is_active(w.status) then
      local wid = tostring(w.id or w.name or "?")
      local owner_name = tostring(w.owner or "")
      local owner = pos_by_name[owner_name]
      if owner_name == "" or not owner or not schema.is_active(owner.status) then
        add("orphan_work",
            string.format("open work '%s' has missing or inactive owner '%s'", wid, owner_name),
            "reassign work to an active owner or park it explicitly")
      elseif tostring(owner.cadence or ""):lower() == "external_builder" then
        local cp_name = tostring(w.ops_counterpart or owner.ops_counterpart or "")
        local cp = pos_by_name[cp_name]
        if cp_name == "" or not cp or not schema.is_active(cp.status) then
          add("orphan_work",
              string.format("external_builder work '%s' (owner=%s) has no active ops_counterpart", wid, owner_name),
              "assign an active ops_counterpart to deploy, soak, and monitor this work")
        end
      end
    end
  end

  -- 3. Founder queue drag + 3b. Orphaned asks under inactive/parked/missing positions
  local open_asks = type(s.open_asks) == "table" and s.open_asks or {}
  for _, a in ipairs(open_asks) do
    if type(a) == "table" and (a.state == nil or a.state == "open" or a.state == "escalated") then
      local aid = tostring(a.ref or a.event_id or a.id or "?")
      local apos = tostring(a.position or "")
      local owner = pos_by_name[apos]
      if apos == "" or not owner or not schema.is_active(owner.status) then
        add("orphan_ask",
            string.format("open ask '%s' belongs to missing or inactive position '%s'", aid, apos),
            "reassign open asks with `of asks reassign --from-position <old> --to <successor>` and add <old> to successor aliases before parking")
      end
    end
  end

  local asks = type(s.owner_asks) == "table" and s.owner_asks or nil
  if asks then
    local open_cnt = tonumber(asks.open_count) or 0
    local stale_cnt = tonumber(asks.stale_count) or 0
    if open_cnt > cfg.max_open_owner_asks then
      add("founder_queue_drag",
          string.format("%d open owner asks exceed healthy queue budget (%d)", open_cnt, cfg.max_open_owner_asks),
          "batch and triage open cards with the conductor; withdraw obsolete asks")
    end
    if stale_cnt > 0 then
      add("founder_queue_drag",
          string.format("%d owner asks have been open >%d days", stale_cnt, cfg.stale_owner_ask_days),
          "re-confirm why-now basis or withdraw stale cards instead of letting them pile up")
    end
  end

  -- 4. Quota pool contention (value bursts starving shared ops pool)
  local pools = type(s.quota_pools) == "table" and s.quota_pools or {}
  for _, pool in ipairs(pools) do
    if type(pool) == "table" then
      local pname = tostring(pool.name or "default")
      local val_tok = tonumber(pool.value_tokens) or 0
      local ops_tok = tonumber(pool.ops_tokens) or 0
      local adm_tok = tonumber(pool.admin_tokens) or 0
      local total = val_tok + ops_tok + adm_tok
      if total > 0 and ops_tok > 0 then
        local share = val_tok / total
        if share > cfg.max_value_pool_share then
          add("quota_pool_contention",
              string.format("quota pool '%s' is shared with ops, and value realm consumed %.0f%% (>%.0f%% limit)",
                pname, share * 100, cfg.max_value_pool_share * 100),
              "separate heavy value-creation builds into a dedicated quota_pool or external_builder cadence")
        end
      end
    end
  end

  -- 5. Missing delivery packets on cross-realm rollouts
  if cfg.require_delivery_packet then
    local handoffs = type(s.handoffs) == "table" and s.handoffs or {}
    for _, h in ipairs(handoffs) do
      if type(h) == "table" then
        local chk = handoff.check_packet(h, cfg)
        if not chk.ok or chk.warnings > 0 then
          local hid = tostring(h.id or h.pr or "?")
          add("missing_delivery_packet",
              string.format("cross-realm handoff '%s' (%s) failed contract check (%d missing fields)",
                hid, chk.kind, #chk.findings),
              "complete all required fields on gap_brief / delivery_packet / decision_card before handoff")
        end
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
