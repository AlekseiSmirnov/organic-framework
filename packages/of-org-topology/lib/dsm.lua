-- Pure-Lua Design Structure Matrix (DSM) + Working-Set J(P) Topology Calculator.
-- Computes the mathematical cost of any organization partition P = {C_1, ..., C_K}:
--   J(P) = Overload(C) + CommCut(P) + Boundary(P) + SeatTax(P)
-- Supports external_builder atoms (zero OF resident seat/context load; cut-coupling
-- across the boundary seam still counted so PR handoff cost stays visible).
local schema = require "lib.schema"

local M = {}

local function edge_key(a, b)
  if a < b then return a .. "\0" .. b else return b .. "\0" .. a end
end

local function build_edge_map(edges)
  local emap = {}
  if type(edges) ~= "table" then return emap end
  for _, e in ipairs(edges) do
    if type(e) == "table" and type(e.a) == "string" and type(e.b) == "string" and e.a ~= e.b then
      local k = edge_key(e.a, e.b)
      emap[k] = (emap[k] or 0) + (tonumber(e.weight) or 0)
    end
  end
  return emap
end

local function build_atom_map(atoms)
  local amap = {}
  if type(atoms) ~= "table" then return amap end
  if #atoms > 0 then
    for _, a in ipairs(atoms) do
      if type(a) == "table" and type(a.id) == "string" then
        amap[a.id] = a
      end
    end
  else
    for id, a in pairs(atoms) do
      if type(a) == "table" then
        local copy = {}
        for k, v in pairs(a) do copy[k] = v end
        copy.id = copy.id or tostring(id)
        amap[copy.id] = copy
      end
    end
  end
  return amap
end

local function atom_hot_ws(atom)
  if atom.hot_ws_tokens ~= nil then
    return tonumber(atom.hot_ws_tokens) or 0
  end
  local ws14 = tonumber(atom.ws_14d_tokens) or 0
  local base = tonumber(atom.base_tokens) or 10000
  local frac = tonumber(atom.hot_fraction) or 0.10
  return frac * ws14 + base
end

local function cluster_hot_ws(cl, amap, emap)
  local base = 0.0
  local max_single = 0.0
  for _, id in ipairs(cl) do
    local a = amap[id]
    if a then
      local w = atom_hot_ws(a)
      base = base + w
      if w > max_single then max_single = w end
    end
  end
  if #cl <= 1 then return base end

  -- Shared-context credit ONLY proportional to genuine internal co-change/coupling edges.
  local credit = 0.0
  for i = 1, #cl do
    for j = i + 1, #cl do
      local ew = emap[edge_key(cl[i], cl[j])] or 0
      if ew > 0 then
        local frac = math.min(0.15, ew / 150.0)
        local wi = amap[cl[i]] and atom_hot_ws(amap[cl[i]]) or 0
        local wj = amap[cl[j]] and atom_hot_ws(amap[cl[j]]) or 0
        credit = credit + frac * math.min(wi, wj)
      end
    end
  end
  local eff = base - credit
  if eff < max_single then return max_single end
  return eff
end

local function round1(x)
  return math.floor(x * 10 + 0.5) / 10
end

local function round2(x)
  return math.floor(x * 100 + 0.5) / 100
end

function M.score(input, settings)
  local inp = type(input) == "table" and input or {}
  local cfg = schema.normalize_settings(settings or inp.settings)

  local amap = build_atom_map(inp.atoms)
  local emap = build_edge_map(inp.edges)
  local high_doors = {}
  if type(inp.high_doors) == "table" then
    for _, d in ipairs(inp.high_doors) do high_doors[tostring(d)] = true end
  end

  local clusters = type(inp.clusters) == "table" and inp.clusters or {}
  local atom_to_cluster = {}
  local resident_k = 0
  local external_k = 0

  local overload = 0.0
  local boundary = 0.0
  local seat = 0.0
  local max_ratio = 0.0
  local conflicts = 0
  local cluster_reports = {}

  for idx, cl in ipairs(clusters) do
    local members = type(cl) == "table" and (cl.atoms or cl) or {}
    local is_external = (type(cl) == "table" and tostring(cl.cadence or ""):lower() == "external_builder")
    if not is_external and #members > 0 then
      local all_ext = true
      for _, id in ipairs(members) do
        local a = amap[id]
        if not a or tostring(a.cadence or "resident"):lower() ~= "external_builder" then
          all_ext = false
          break
        end
      end
      is_external = all_ext
    end

    for _, id in ipairs(members) do
      atom_to_cluster[id] = idx
    end

    local ws = cluster_hot_ws(members, amap, emap)
    local ratio = (cfg.effective_context_tokens > 0) and (ws / cfg.effective_context_tokens) or 0

    if is_external then
      external_k = external_k + 1
    else
      resident_k = resident_k + 1
      if ratio > max_ratio then max_ratio = ratio end
      if ratio > 1.0 then
        overload = overload + cfg.lambda_context * ((ratio - 1.0) ^ 2)
      end

      -- Boundary checks: distinct high-blast-radius Doors, distinct domains, independent releases
      local seen_high_doors = {}
      local high_door_cnt = 0
      local seen_domains = {}
      local domain_cnt = 0
      local seen_rels = {}
      local rel_cnt = 0
      local comb_turns = 0
      local comb_commits = 0

      for _, id in ipairs(members) do
        local a = amap[id]
        if a then
          local d = tostring(a.door or "")
          if d ~= "" and high_doors[d] and not seen_high_doors[d] then
            seen_high_doors[d] = true
            high_door_cnt = high_door_cnt + 1
          end
          local dom = tostring(a.domain or "")
          if dom ~= "" and not seen_domains[dom] then
            seen_domains[dom] = true
            domain_cnt = domain_cnt + 1
          end
          local rel = tostring(a.release or "")
          if rel ~= "" and rel ~= "none" and not seen_rels[rel] then
            seen_rels[rel] = true
            rel_cnt = rel_cnt + 1
          end
          comb_turns = comb_turns + (tonumber(a.turns_7d) or 0)
          comb_commits = comb_commits + (tonumber(a.commits_60d) or 0)
        end
      end

      if high_door_cnt > 1 then
        boundary = boundary + cfg.lambda_door * (high_door_cnt - 1)
        conflicts = conflicts + (high_door_cnt - 1)
      end
      if domain_cnt > 1 then
        boundary = boundary + cfg.lambda_domain * (domain_cnt - 1)
        conflicts = conflicts + (domain_cnt - 1)
      end
      if rel_cnt > 1 then
        boundary = boundary + cfg.lambda_release * (rel_cnt - 1)
      end

      seat = seat + cfg.seat_cost
      if comb_turns <= 2 and comb_commits < 30 then
        seat = seat + cfg.dormant_seat_cost
      end
    end

    local sorted_members = {}
    for _, id in ipairs(members) do sorted_members[#sorted_members + 1] = id end
    table.sort(sorted_members)
    cluster_reports[#cluster_reports + 1] = {
      atoms          = sorted_members,
      cadence        = is_external and "external_builder" or "resident",
      hot_ws_tokens  = math.floor(ws + 0.5),
      context_ratio  = round2(ratio),
    }
  end

  -- Cut-coupling across cluster boundaries (including external_builder seams)
  local comm = 0.0
  local edges = type(inp.edges) == "table" and inp.edges or {}
  for _, e in ipairs(edges) do
    if type(e) == "table" then
      local ca = atom_to_cluster[e.a]
      local cb = atom_to_cluster[e.b]
      if ca ~= nil and cb ~= nil and ca ~= cb then
        comm = comm + cfg.lambda_comm * (tonumber(e.weight) or 0)
      end
    end
  end

  local total = overload + comm + boundary + seat
  return {
    K_resident = resident_k,
    K_external = external_k,
    J          = round1(total),
    overload   = round1(overload),
    comm       = round1(comm),
    boundary   = round1(boundary),
    seat       = round1(seat),
    max_ratio  = round2(max_ratio),
    conflicts  = conflicts,
    clusters   = cluster_reports,
  }
end

-- Fast single-cluster cost breakdown (used by both M.score and incremental O(N^3) M.optimize).
local function eval_single_cluster(members, amap, emap, high_doors, cfg)
  local ws = cluster_hot_ws(members, amap, emap)
  local ratio = (cfg.effective_context_tokens > 0) and (ws / cfg.effective_context_tokens) or 0
  local ov = (ratio > 1.0) and (cfg.lambda_context * ((ratio - 1.0) ^ 2)) or 0.0

  local seen_high, high_cnt = {}, 0
  local seen_dom, dom_cnt = {}, 0
  local seen_rel, rel_cnt = {}, 0
  local comb_turns, comb_commits = 0, 0

  for _, id in ipairs(members) do
    local a = amap[id]
    if a then
      local d = a.door
      if d and d ~= "" and high_doors[d] and not seen_high[d] then
        seen_high[d] = true
        high_cnt = high_cnt + 1
      end
      local dom = a.domain
      if dom and dom ~= "" and not seen_dom[dom] then
        seen_dom[dom] = true
        dom_cnt = dom_cnt + 1
      end
      local rel = a.release
      if rel and rel ~= "" and rel ~= "none" and not seen_rel[rel] then
        seen_rel[rel] = true
        rel_cnt = rel_cnt + 1
      end
      comb_turns = comb_turns + (tonumber(a.turns_7d) or 0)
      comb_commits = comb_commits + (tonumber(a.commits_60d) or 0)
    end
  end

  local bnd = 0.0
  local conf = 0
  if high_cnt > 1 then
    bnd = bnd + cfg.lambda_door * (high_cnt - 1)
    conf = conf + (high_cnt - 1)
  end
  if dom_cnt > 1 then
    bnd = bnd + cfg.lambda_domain * (dom_cnt - 1)
    conf = conf + (dom_cnt - 1)
  end
  if rel_cnt > 1 then
    bnd = bnd + cfg.lambda_release * (rel_cnt - 1)
  end

  local seat = cfg.seat_cost
  if comb_turns <= 2 and comb_commits < 30 then
    seat = seat + cfg.dormant_seat_cost
  end

  return {
    ws        = ws,
    ratio     = ratio,
    overload  = ov,
    boundary  = bnd,
    seat      = seat,
    conflicts = conf,
    total     = ov + bnd + seat,
  }
end

local function cross_edge_weight(cl_a, cl_b, emap)
  local w = 0.0
  for _, a in ipairs(cl_a) do
    for _, b in ipairs(cl_b) do
      local ew = emap[edge_key(a, b)]
      if ew then w = w + ew end
    end
  end
  return w
end

-- Greedy constrained agglomerative DSM sweep from N resident atoms down to min_k.
-- Uses exact O(1) incremental delta-J per pair so 50+ atom orgs optimize well inside the Lua sandbox cap.
function M.optimize(input, settings)
  local inp = type(input) == "table" and input or {}
  local cfg = schema.normalize_settings(settings or inp.settings)
  local amap = build_atom_map(inp.atoms)
  local emap = build_edge_map(inp.edges)
  local high_doors = {}
  if type(inp.high_doors) == "table" then
    for _, d in ipairs(inp.high_doors) do high_doors[tostring(d)] = true end
  end

  local ids = schema.sorted_keys(amap)
  local cur = {}
  local cur_stats = {}
  local fixed_external = {}

  for _, id in ipairs(ids) do
    local a = amap[id]
    if tostring(a.cadence or "resident"):lower() == "external_builder" then
      fixed_external[#fixed_external + 1] = { atoms = { id }, cadence = "external_builder" }
    else
      local members = { id }
      cur[#cur + 1] = { atoms = members, cadence = "resident" }
      cur_stats[#cur_stats + 1] = eval_single_cluster(members, amap, emap, high_doors, cfg)
    end
  end

  local min_k = tonumber(inp.min_k) or math.max(2, math.floor(#cur / 3))
  if min_k > #cur then min_k = #cur end

  local function combine(res_cls)
    local all = {}
    for _, c in ipairs(res_cls) do all[#all + 1] = c end
    for _, c in ipairs(fixed_external) do all[#all + 1] = c end
    return all
  end

  local function copy_clusters(cls)
    local out = {}
    for _, c in ipairs(cls) do
      local ac = {}
      for _, id in ipairs(c.atoms) do ac[#ac + 1] = id end
      out[#out + 1] = { atoms = ac, cadence = c.cadence }
    end
    return out
  end

  -- Initial totals
  local tot_ov, tot_bnd, tot_seat, tot_conf, max_r = 0.0, 0.0, 0.0, 0, 0.0
  for _, st in ipairs(cur_stats) do
    tot_ov = tot_ov + st.overload
    tot_bnd = tot_bnd + st.boundary
    tot_seat = tot_seat + st.seat
    tot_conf = tot_conf + st.conflicts
    if st.ratio > max_r then max_r = st.ratio end
  end
  local tot_comm = 0.0
  local edges = type(inp.edges) == "table" and inp.edges or {}
  for _, e in ipairs(edges) do
    if type(e) == "table" and amap[e.a] and amap[e.b] and e.a ~= e.b then
      tot_comm = tot_comm + cfg.lambda_comm * (tonumber(e.weight) or 0)
    end
  end

  local tot_j = tot_ov + tot_comm + tot_bnd + tot_seat
  local best_j = tot_j
  local best_clusters = copy_clusters(cur)
  local best_step = "init"

  local frontier = {
    {
      K_resident = #cur,
      K_external = #fixed_external,
      J          = round1(tot_j),
      overload   = round1(tot_ov),
      comm       = round1(tot_comm),
      boundary   = round1(tot_bnd),
      seat       = round1(tot_seat),
      max_ratio  = round2(max_r),
      conflicts  = tot_conf,
      step       = "init",
    },
  }

  -- Resolve hard context_ceiling filter (ratio <= 10.0 multiplies effective_context_tokens;
  -- values > 10.0 are treated directly as a token ceiling; default 1.0 == effective_context_tokens).
  local raw_ceiling = inp.context_ceiling
  if raw_ceiling == nil then raw_ceiling = cfg.context_ceiling end
  local max_ws_tokens = nil
  if raw_ceiling ~= nil and raw_ceiling ~= false then
    local cnum = tonumber(raw_ceiling)
    if cnum and cnum > 0 then
      if cnum <= 10.0 then
        max_ws_tokens = cnum * cfg.effective_context_tokens
      else
        max_ws_tokens = cnum
      end
    end
  end

  while #cur > min_k do
    local best_delta = nil
    local pick_i, pick_j, pick_merged, pick_st, pick_cw = nil, nil, nil, nil, 0.0

    for i = 1, #cur do
      local st_i = cur_stats[i]
      for j = i + 1, #cur do
        local st_j = cur_stats[j]
        local merged = {}
        for _, id in ipairs(cur[i].atoms) do merged[#merged + 1] = id end
        for _, id in ipairs(cur[j].atoms) do merged[#merged + 1] = id end
        local st_m = eval_single_cluster(merged, amap, emap, high_doors, cfg)
        -- Hard context_ceiling filter: never propose a merge whose combined hot working set
        -- exceeds context_ceiling (default 1.0 * effective_context_tokens / B_eff).
        if max_ws_tokens == nil or st_m.ws <= max_ws_tokens then
          local cw = cfg.lambda_comm * cross_edge_weight(cur[i].atoms, cur[j].atoms, emap)
          local delta = (st_m.total - st_i.total - st_j.total) - cw
          if best_delta == nil or delta < best_delta then
            best_delta = delta
            pick_i, pick_j = i, j
            pick_merged = merged
            pick_st = st_m
            pick_cw = cw
          end
        end
      end
    end

    if pick_i == nil then break end
    local label = "merge(" .. table.concat(cur[pick_i].atoms, "+") .. ", " .. table.concat(cur[pick_j].atoms, "+") .. ")"
    table.sort(pick_merged)

    local st_i, st_j = cur_stats[pick_i], cur_stats[pick_j]
    tot_ov   = tot_ov   + (pick_st.overload  - st_i.overload  - st_j.overload)
    tot_bnd  = tot_bnd  + (pick_st.boundary  - st_i.boundary  - st_j.boundary)
    tot_seat = tot_seat + (pick_st.seat      - st_i.seat      - st_j.seat)
    tot_conf = tot_conf + (pick_st.conflicts - st_i.conflicts - st_j.conflicts)
    tot_comm = tot_comm - pick_cw
    tot_j    = tot_ov + tot_comm + tot_bnd + tot_seat

    -- Replace pick_i with merged and remove pick_j
    cur[pick_i] = { atoms = pick_merged, cadence = "resident" }
    cur_stats[pick_i] = pick_st
    table.remove(cur, pick_j)
    table.remove(cur_stats, pick_j)

    max_r = 0.0
    for _, st in ipairs(cur_stats) do
      if st.ratio > max_r then max_r = st.ratio end
    end

    frontier[#frontier + 1] = {
      K_resident = #cur,
      K_external = #fixed_external,
      J          = round1(tot_j),
      overload   = round1(tot_ov),
      comm       = round1(tot_comm),
      boundary   = round1(tot_bnd),
      seat       = round1(tot_seat),
      max_ratio  = round2(max_r),
      conflicts  = tot_conf,
      step       = label,
    }

    if tot_j < best_j then
      best_j = tot_j
      best_clusters = copy_clusters(cur)
      best_step = label
    end
  end

  local opt_full = M.score({
    atoms      = inp.atoms,
    edges      = inp.edges,
    high_doors = inp.high_doors,
    clusters   = combine(best_clusters),
  }, cfg)

  return {
    optimal_K_resident = opt_full.K_resident,
    optimal_K_external = opt_full.K_external,
    optimal_J          = opt_full.J,
    optimal_step       = best_step,
    optimal            = opt_full,
    frontier           = frontier,
  }
end

return M
