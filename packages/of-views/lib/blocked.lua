-- Pure-Lua blocking-dialog detector for terminal panes.
-- Input: screen text (last ~40 lines). Output: nil or { type, fingerprint, snippet, to, options }.

local M = {}

local function djb2_hex(s)
  local h = 5381
  for i = 1, #s do
    h = (h * 33 + string.byte(s, i)) % 4294967296
  end
  return string.format("%08x", h)
end

local function trim(s)
  return (s:gsub("^%s+", ""):gsub("%s+$", ""))
end

local function tail_lines(screen, n)
  local lines = {}
  for line in (screen .. "\n"):gmatch("([^\n]*)\n") do
    lines[#lines + 1] = line
  end
  local out = {}
  local start = math.max(1, #lines - n + 1)
  for i = start, #lines do
    out[#out + 1] = lines[i]
  end
  return out
end

function M.detect(screen)
  if type(screen) ~= "string" or #trim(screen) == 0 then
    return nil
  end
  local lines = tail_lines(screen, 40)
  local joined = table.concat(lines, "\n")
  local lower = string.lower(joined)

  local btype = nil
  local to = "founder"
  if lower:find("mcp server needs authentication", 1, true)
    or lower:find("authenticate with", 1, true)
    or lower:find("oauth login required", 1, true) then
    btype = "mcp_auth"
  elseif lower:find("hit your limit", 1, true)
    or lower:find("usage limit reached", 1, true)
    or lower:find("rate limit reached", 1, true) then
    btype = "limit"
  elseif lower:find("sign in to", 1, true)
    or lower:find("login required", 1, true)
    or lower:find("paste code here", 1, true) then
    btype = "login"
  elseif lower:find("do you want to proceed?", 1, true)
    or lower:find("allow once", 1, true)
    or lower:find("yes, allow", 1, true) then
    btype = "permission"
  end

  if not btype then
    return nil
  end

  local snippet_lines = {}
  for i = math.max(1, #lines - 8), #lines do
    local t = trim(lines[i])
    if #t > 0 then
      snippet_lines[#snippet_lines + 1] = t
    end
  end
  local snippet = table.concat(snippet_lines, "\n")
  if #snippet > 400 then
    snippet = snippet:sub(1, 400)
  end

  return {
    type = btype,
    to = to,
    fingerprint = btype .. ":" .. djb2_hex(snippet),
    snippet = snippet,
  }
end

return M
