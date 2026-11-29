-- Pure-Lua glob & path matching for of-guard (expands ~, $HOME, ${HOME}).
-- Memoizes compiled glob matchers and uses O(1) prefix/exact/basename fast paths
-- so large heredoc/script commands stay well below the Lua sandbox instruction budget.
local M = {}

local COMPILE_CACHE = {}
local INDEX_CACHE = setmetatable({}, { __mode = "k" })

-- APFS / case-insensitive Unicode fold (ASCII lower + common APFS folds like U+017F long-s and U+212A Kelvin).
function M.casefold(s)
  if type(s) ~= "string" then return "" end
  local low = s:lower()
  if low:find("\197\191", 1, true) then low = low:gsub("\197\191", "s") end
  if low:find("\226\132\170", 1, true) then low = low:gsub("\226\132\170", "k") end
  return low
end

function M.expand_home(p, home)
  if type(p) ~= "string" then return "" end
  if home and home ~= "" then
    if p:find("~", 1, true) or p:find("$HOME", 1, true) or p:find("${HOME}", 1, true) then
      local h = home
      if #h > 1 then h = h:gsub("/+$", "") end
      local h_esc = h:gsub("%%", "%%%%")
      p = p:gsub("%${HOME}", h_esc):gsub("%$HOME([^A-Za-z0-9_])", h_esc .. "%1"):gsub("%$HOME$", h_esc)
      if p == "~" then return h end
      if p:sub(1, 2) == "~/" then return h .. p:sub(2) end
    end
  end
  return p
end

function M.normalize_path(p, cwd, home)
  if type(p) ~= "string" or p == "" then return "" end
  p = M.expand_home(p, home)
  if p:sub(1, 1) ~= "/" and cwd and cwd ~= "" then
    p = cwd .. "/" .. p
  end
  -- Fast path: already canonical absolute path without //, /./, or /../
  if p:sub(1, 1) == "/" and not p:find("//", 1, true) and not p:find("/.", 1, true) then
    if #p > 1 and p:sub(-1) == "/" then return p:sub(1, -2) end
    return p
  end
  local parts = {}
  for seg in p:gmatch("[^/]+") do
    if seg == ".." then
      if #parts > 0 then parts[#parts] = nil end
    elseif seg ~= "." and seg ~= "" then
      parts[#parts + 1] = seg
    end
  end
  return "/" .. table.concat(parts, "/")
end

function M.glob_to_pattern(glob, home)
  glob = M.expand_home(glob, home)
  local out = { "^" }
  local i, n = 1, #glob
  while i <= n do
    local c = glob:sub(i, i)
    if c == "*" and glob:sub(i + 1, i + 1) == "*" then
      if glob:sub(i + 2, i + 2) == "/" then
        out[#out + 1] = ".*"
        i = i + 3
      else
        out[#out + 1] = ".*"
        i = i + 2
      end
    elseif c == "*" then
      out[#out + 1] = "[^/]*"
      i = i + 1
    elseif c == "?" then
      out[#out + 1] = "[^/]"
      i = i + 1
    elseif c:match("[%^%$%(%)%%%.%[%]%+%-%?]") then
      out[#out + 1] = "%" .. c
      i = i + 1
    else
      out[#out + 1] = c
      i = i + 1
    end
  end
  out[#out + 1] = "$"
  return table.concat(out)
end

local function compile_glob(glob, home)
  local h = home or ""
  local key = h .. "\0" .. glob
  local cached = COMPILE_CACHE[key]
  if cached then return cached end

  local spec
  local has_wild_fn = function(s) return s:find("*", 1, true) ~= nil or s:find("?", 1, true) ~= nil end

  if glob:sub(1, 3) == "**/" then
    local tail = glob:sub(4)
    if not tail:find("/", 1, true) then
      if not has_wild_fn(tail) then
        spec = { kind = "basename_exact", val = tail }
      else
        spec = { kind = "basename_pat", pat = M.glob_to_pattern(tail, home) }
      end
    else
      local tail_pat = M.glob_to_pattern(tail, home):sub(2)
      spec = { kind = "star_prefix", p1 = "^" .. tail_pat, p2 = "^.*/" .. tail_pat }
    end
  elseif glob:sub(-3) == "/**" then
    local base_glob = M.expand_home(glob:sub(1, -4), home)
    if not has_wild_fn(base_glob) then
      if #base_glob > 1 then base_glob = base_glob:gsub("/+$", "") end
      spec = { kind = "prefix", val = base_glob, slash = base_glob .. "/", slen = #base_glob + 1 }
    else
      local base_pat = M.glob_to_pattern(base_glob, home):sub(1, -2)
      spec = { kind = "star_suffix", p1 = base_pat .. "$", p2 = base_pat .. "/.*$" }
    end
  else
    local expanded = M.expand_home(glob, home)
    if not has_wild_fn(expanded) then
      spec = { kind = "exact", val = expanded }
    else
      spec = { kind = "pattern", pat = M.glob_to_pattern(glob, home) }
    end
  end

  COMPILE_CACHE[key] = spec
  return spec
end

function M.match_glob(path, glob, home)
  if type(path) ~= "string" or type(glob) ~= "string" then return false end
  local spec = compile_glob(glob, home)
  local k = spec.kind
  if k == "exact" then
    return path == spec.val
  elseif k == "prefix" then
    return path == spec.val or path:sub(1, spec.slen) == spec.slash
  elseif k == "basename_exact" then
    local base = path:match("([^/]+)$") or path
    return base == spec.val
  elseif k == "basename_pat" then
    local base = path:match("([^/]+)$") or path
    return base:match(spec.pat) ~= nil
  elseif k == "pattern" then
    return path:match(spec.pat) ~= nil
  elseif k == "star_prefix" then
    return path:match(spec.p1) ~= nil or path:match(spec.p2) ~= nil
  elseif k == "star_suffix" then
    return path:match(spec.p1) ~= nil or path:match(spec.p2) ~= nil
  end
  return false
end

local function build_index(globs, home, ci)
  local by_globs = INDEX_CACHE[globs]
  if not by_globs then
    by_globs = {}
    INDEX_CACHE[globs] = by_globs
  end
  local key = (home or "") .. "\0" .. (ci and "1" or "0")
  local idx = by_globs[key]
  if idx then return idx end

  local fold = ci and M.casefold or function(x) return x end
  local has_wild = function(s) return s:find("*", 1, true) ~= nil or s:find("?", 1, true) ~= nil end

  idx = {
    exact = {},
    basename_exact = {},
    prefixes = {},
    pattern_by_base = {},
    general = {},
  }

  for _, g in ipairs(globs) do
    if type(g) == "string" and g ~= "" then
      local g_norm = ci and M.casefold(g) or g
      local spec = compile_glob(g_norm, ci and M.casefold(home or "") or home)
      local k = spec.kind
      if k == "exact" then
        if not idx.exact[spec.val] then idx.exact[spec.val] = g end
      elseif k == "basename_exact" then
        if not idx.basename_exact[spec.val] then idx.basename_exact[spec.val] = g end
      elseif k == "prefix" then
        idx.prefixes[#idx.prefixes + 1] = { val = spec.val, slash = spec.slash, slen = spec.slen, orig = g }
      elseif k == "pattern" then
        local expanded = M.expand_home(g_norm, ci and M.casefold(home or "") or home)
        local last_base = expanded:match("([^/]+)$")
        if last_base and last_base ~= "" and not has_wild(last_base) then
          local b = idx.pattern_by_base[last_base]
          if not b then
            b = {}
            idx.pattern_by_base[last_base] = b
          end
          b[#b + 1] = { pat = spec.pat, orig = g }
        else
          idx.general[#idx.general + 1] = { spec = spec, orig = g }
        end
      else
        idx.general[#idx.general + 1] = { spec = spec, orig = g }
      end
    end
  end

  idx.fold = fold
  by_globs[key] = idx
  return idx
end

function M.match_any(path, globs, home, case_insensitive)
  if type(path) ~= "string" or path == "" or type(globs) ~= "table" or #globs == 0 then
    return nil
  end
  local idx = build_index(globs, home, case_insensitive == true)
  local p = idx.fold(path)

  local hit = idx.exact[p]
  if hit then return hit end

  local base = p:match("([^/]+)$") or p
  hit = idx.basename_exact[base]
  if hit then return hit end

  local bucket = idx.pattern_by_base[base]
  if bucket then
    for i = 1, #bucket do
      if p:match(bucket[i].pat) ~= nil then return bucket[i].orig end
    end
  end

  local prefixes = idx.prefixes
  for i = 1, #prefixes do
    local pr = prefixes[i]
    if p == pr.val or p:sub(1, pr.slen) == pr.slash then return pr.orig end
  end

  local general = idx.general
  for i = 1, #general do
    local item = general[i]
    local spec = item.spec
    local k = spec.kind
    if k == "basename_pat" then
      if base:match(spec.pat) ~= nil then return item.orig end
    elseif k == "pattern" then
      if p:match(spec.pat) ~= nil then return item.orig end
    elseif k == "star_prefix" or k == "star_suffix" then
      if p:match(spec.p1) ~= nil or p:match(spec.p2) ~= nil then return item.orig end
    end
  end
  return nil
end

function M.match_denied(path, deny_globs, except_globs, home, case_insensitive)
  if except_globs and #except_globs > 0 then
    if M.match_any(path, except_globs, home, case_insensitive) then
      return nil
    end
  end
  return M.match_any(path, deny_globs, home, case_insensitive)
end

return M
