-- Pure-Lua view-model builder for Studio (web UI, terminal dashboard, chat digests).
local M = {}

M.DEFAULT_PANELS = { "questions", "positions", "capacity", "handovers" }

local URGENCY_RANK = { blocking = 1, high = 2, normal = 3, low = 4 }

function M.build_board(data, views_cfg, settings)
  data = type(data) == "table" and data or {}
  views_cfg = type(views_cfg) == "table" and views_cfg or {}
  settings = type(settings) == "table" and settings or {}

  local panels = views_cfg.panels or M.DEFAULT_PANELS
  local max_cards = settings.max_cards or 100
  local OPEN_STATES = { open = true, escalated = true, claimed = true }
  local open_asks = {}
  for _, a in ipairs(data.asks or {}) do
    local is_open = (a.state ~= nil and OPEN_STATES[a.state])
      or (a.state == nil and a.state_class ~= "closed")
    if is_open then
      open_asks[#open_asks + 1] = a
    end
  end
  table.sort(open_asks, function(a, b)
    local ra = URGENCY_RANK[a.blocking and "blocking" or (a.urgency or "normal")] or 3
    local rb = URGENCY_RANK[b.blocking and "blocking" or (b.urgency or "normal")] or 3
    if ra ~= rb then return ra < rb end
    return (a.ts or a.created_at or "") < (b.ts or b.created_at or "")
  end)
  if #open_asks > max_cards then
    local trimmed = {}
    for i = 1, max_cards do trimmed[i] = open_asks[i] end
    open_asks = trimmed
  end

  local active_positions = 0
  for _, p in ipairs(data.positions or {}) do
    if (p.status or "active") == "active" then active_positions = active_positions + 1 end
  end

  return {
    default_panel = views_cfg.default_panel or settings.default_panel or "questions",
    panels = panels,
    summary = {
      open_asks = #open_asks,
      blocking_asks = (function()
        local n = 0
        for _, a in ipairs(open_asks) do if a.blocking then n = n + 1 end end
        return n
      end)(),
      active_positions = active_positions,
      open_handovers = #(data.handovers or {}),
    },
    cards = open_asks,
  }
end

return M
