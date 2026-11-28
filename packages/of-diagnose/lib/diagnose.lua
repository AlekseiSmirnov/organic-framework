-- Pure-Lua diagnostic engine: turns raw host facts into prioritized findings + fix commands.
local M = {}

function M.analyze(snap, settings)
  snap = type(snap) == "table" and snap or {}
  settings = type(settings) == "table" and settings or {}
  local findings = {}

  local function add(sev, code, msg, fix)
    findings[#findings + 1] = { severity = sev, code = code, message = msg, fix = fix or "" }
  end

  -- 1. Benchfile.lock drift
  for _, d in ipairs(snap.lock_drift or {}) do
    local sev = (settings.strict_lock ~= false) and "error" or "warn"
    add(sev, "lock_drift",
        string.format("%s (%s): %s", d.package or "?", d.file or "?", d.reason or "drifted"),
        "of bench install")
  end

  -- 2. Stale / dead pane sessions
  for _, s in ipairs(snap.stale_sessions or {}) do
    add("warn", "stale_session",
        string.format("position %s has stale session in pane %s", s.position or "?", s.pane or "?"),
        "of spawn --resume " .. (s.position or ""))
  end

  -- 3. Overdue blocking owner asks
  local stale_s = settings.stale_ask_s or (type(settings.stale_ask_after) == "number" and settings.stale_ask_after) or 86400
  for _, a in ipairs(snap.open_asks or {}) do
    if a.blocking and (a.age_s or 0) >= stale_s then
      add("warn", "overdue_blocking_ask",
          string.format("blocking ask %s (%s) open for %dh", a.id or "?", a.position or "?", math.floor((a.age_s or 0) / 3600)),
          "of asks --open")
    end
  end

  -- 4. Saturated accounts with no healthy sibling
  if snap.all_accounts_saturated then
    add("error", "capacity_exhausted",
        "all configured model accounts are at or above threshold",
        "of capacity status --no-probe")
  end

  -- 5. Unowned systems in organization structure
  for _, sys in ipairs(snap.unowned_systems or {}) do
    add("warn", "unowned_system",
        string.format("system %s has no active owner position", tostring(sys)),
        "edit config/organization.lua and run `of bench install`")
  end

  local errors, warns = 0, 0
  for _, f in ipairs(findings) do
    if f.severity == "error" then errors = errors + 1
    elseif f.severity == "warn" then warns = warns + 1 end
  end

  return {
    ok = (errors == 0),
    errors = errors,
    warnings = warns,
    findings = findings,
  }
end

return M
