-- Pure-Lua glob & path matching for of-guard (expands ~, $HOME, ${HOME}).
local M = {}

function M.expand_home(p, home)
  if type(p) ~= "string" then return "" end
  if home and home ~= "" then
    local h = home
    if #h > 1 then h = h:gsub("/+$", "") end
    local h_esc = h:gsub("%%", "%%%%")
    p = p:gsub("%${HOME}", h_esc):gsub("%$HOME([^A-Za-z0-9_])", h_esc .. "%1"):gsub("%$HOME$", h_esc)
    if p == "~" then return h end
    if p:sub(1, 2) == "~/" then return h .. p:sub(2) end
  end
  return p
end

function M.normalize_path(p, cwd, home)
  if type(p) ~= "string" or p == "" then return "" end
  p = M.expand_home(p, home)
  if p:sub(1, 1) ~= "/" and cwd and cwd ~= "" then
    p = cwd .. "/" .. p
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

function M.match_glob(path, glob, home)
  if type(path) ~= "string" or type(glob) ~= "string" then return false end
  if glob:sub(1, 3) == "**/" then
    local tail = glob:sub(4)
    local tail_pat = M.glob_to_pattern(tail, home):sub(2)
    return path:match("^" .. tail_pat) ~= nil or path:match("^.*/" .. tail_pat) ~= nil
  end
  if glob:sub(-3) == "/**" then
    local base_glob = glob:sub(1, -4)
    local base_pat = M.glob_to_pattern(base_glob, home):sub(1, -2) -- drop trailing "$"
    return path:match(base_pat .. "$") ~= nil or path:match(base_pat .. "/.*$") ~= nil
  end
  return path:match(M.glob_to_pattern(glob, home)) ~= nil
end

function M.match_any(path, globs, home)
  for _, g in ipairs(globs or {}) do
    if M.match_glob(path, g, home) then return g end
  end
  return nil
end

return M
