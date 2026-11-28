-- Pure-Lua account headroom, tier-weighted capacity, and target ranking.
local M = {}

M.TIER_WEEK_USD = {
  default_claude_ai      = 20,
  default_claude_max_5x  = 100,
  default_claude_max_20x = 200,
  codex_plus             = 20,
  codex_team             = 30,
  codex_pro              = 200,
  codex_enterprise       = 200,
  plus                   = 20,
  team                   = 30,
  pro                    = 200,
}

local function win_util(row, name)
  local w = (row.windows or {})[name]
  if type(w) == "table" and type(w.utilization) == "number" then
    return w.utilization
  end
  return nil
end

function M.headroom(row)
  if not row or not row.logged_in then return nil end
  local u5 = win_util(row, "five_hour")
  local u7 = win_util(row, "seven_day")
  local worst = nil
  if u5 ~= nil then worst = u5 end
  if u7 ~= nil and (worst == nil or u7 > worst) then worst = u7 end
  if worst == nil then return nil end
  return 100 - worst
end

function M.free_capacity(row, usd_override)
  local h = M.headroom(row)
  if h == nil then return nil end
  local usd = usd_override or row.week_usd or M.TIER_WEEK_USD[row.tier] or M.TIER_WEEK_USD.default_claude_ai
  return h * usd
end

function M.exhausted(row)
  if not row or not row.logged_in then return true end
  if row.rejected then return true end
  local h = M.headroom(row)
  return h ~= nil and h <= 0
end

function M.over_threshold(row, thresholds)
  if not row or not row.logged_in then return nil end
  thresholds = thresholds or { seven_day = 90, five_hour = 95 }
  for _, w in ipairs({ "seven_day", "five_hour" }) do
    local u = win_util(row, w)
    local lim = thresholds[w] or 90
    if u ~= nil and u >= lim then
      return string.format("%s %.0f%% >= %.0f%%", w, u, lim)
    end
  end
  return nil
end

function M.rank_targets(rows, opts)
  opts = opts or {}
  local exclude = opts.exclude or ""
  local harness = opts.harness
  local thresholds = opts.thresholds or { seven_day = 90, five_hour = 95 }
  local cands = {}
  for _, r in ipairs(rows or {}) do
    local dir = r.config_dir or ""
    local h_ok = (not harness) or ((r.harness or "claude-code") == harness)
    if dir ~= exclude and h_ok and M.headroom(r) ~= nil then
      cands[#cands + 1] = {
        row = r,
        exhausted = M.exhausted(r) and 1 or 0,
        over = M.over_threshold(r, thresholds) and 1 or 0,
        free_cap = M.free_capacity(r) or 0,
        seven_day = win_util(r, "seven_day") or 0,
      }
    end
  end
  table.sort(cands, function(a, b)
    if a.exhausted ~= b.exhausted then return a.exhausted < b.exhausted end
    if a.over ~= b.over then return a.over < b.over end
    if a.free_cap ~= b.free_cap then return a.free_cap > b.free_cap end
    if a.seven_day ~= b.seven_day then return a.seven_day < b.seven_day end
    return (a.row.config_dir or "") < (b.row.config_dir or "")
  end)
  return cands
end

function M.best_target(rows, opts)
  local ranked = M.rank_targets(rows, opts)
  return ranked[1] and ranked[1].row or nil
end

return M
