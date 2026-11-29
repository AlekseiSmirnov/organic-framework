-- Inter-realm boundary artifact validators for `of-org-topology`.
-- Enforces the 3 artifacts crossing between value, ops, admin, and external_builder:
--   1. gap_brief       (ops / measurement -> value / external_builder)
--   2. delivery_packet (value / external_builder -> ops)
--   3. decision_card   (any realm -> human owner via of-asks)
local schema = require "lib.schema"

local M = {}

local REQUIRED = {
  gap_brief = {
    { field = "impact",         hint = "measured business impact or failure mode" },
    { field = "evidence",       hint = "verifiable query, log, alert, or artifact pointer" },
    { field = "acceptance_bar", hint = "objective acceptance metric tied to an active goal" },
  },
  delivery_packet = {
    { field = "pr",             hint = "CI-green pull request URL or identifier" },
    { field = "proof",          hint = "test, benchmark, or backtest proof before deploy" },
    { field = "apply_order",    hint = "ordered deployment / apply steps" },
    { field = "verify_command", hint = "named read-only post-deploy verification command" },
    { field = "rollback",       hint = "named rollback procedure if verification fails" },
  },
  decision_card = {
    { field = "decision",       hint = "one-line decision question readable without session context" },
    { field = "why_now",        hint = "basis or real deadline for acting now" },
    { field = "options",        hint = "explicit options with consequences and recommendation" },
  },
}

function M.check_packet(artifact, settings)
  local cfg = schema.normalize_settings(settings)
  local a = type(artifact) == "table" and artifact or {}
  local kind = tostring(a.kind or "delivery_packet"):lower()
  local sev = schema.severity(cfg, "error")

  local findings = {}
  local function add(code, msg, fix)
    findings[#findings + 1] = {
      severity = sev,
      code     = code,
      message  = msg,
      fix      = fix or "",
    }
  end

  local spec = REQUIRED[kind]
  if not spec then
    add("unknown_artifact_kind",
        string.format("unknown inter-realm artifact kind '%s'", kind),
        "use one of: gap_brief, delivery_packet, decision_card")
  else
    for _, req in ipairs(spec) do
      if not schema.is_nonempty(a[req.field]) then
        add("missing_artifact_field",
            string.format("%s is missing required field '%s'", kind, req.field),
            "supply " .. req.hint)
      end
    end
  end

  if kind == "delivery_packet" and a.requires_prereqs == true and not schema.is_nonempty(a.prereqs) then
    add("missing_prereqs",
        "delivery_packet declares requires_prereqs=true but lists no prereqs",
        "list required platform grants, quotas, migrations, or config prerequisites")
  end

  local errors, warns = 0, 0
  for _, f in ipairs(findings) do
    if f.severity == "error" then errors = errors + 1 else warns = warns + 1 end
  end

  return {
    ok       = (errors == 0),
    kind     = kind,
    errors   = errors,
    warnings = warns,
    findings = findings,
  }
end

return M
