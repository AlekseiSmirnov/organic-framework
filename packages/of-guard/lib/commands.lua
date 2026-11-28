-- Pure-Lua generic declarative command rule engine and signed org grant matcher.
-- Handles wrappers (command/env/exec/sudo/bash -c), global git flags (-C/-c), attached short-flag paths,
-- $HOME expansion, SSH jump/forward hosts, complete kubectl flags, and grant expiry/revocation.
local paths = require "lib.paths"
local M = {}

local SECRET_VAR_PARTS = {
  SECRET = true, TOKEN = true, PASSWORD = true, PASSWD = true, API_KEY = true,
  APIKEY = true, PRIVATE_KEY = true, ACCESS_KEY = true, CREDENTIAL = true, AUTH = true,
}

local WRAPPERS = { command = true, env = true, exec = true, nohup = true, nice = true, sudo = true, time = true }
local SHELLS   = { sh = true, bash = true, zsh = true, dash = true }
local SSH_SKIP_VAL = { ["-i"] = true, ["-p"] = true, ["-l"] = true, ["-F"] = true, ["-c"] = true, ["-b"] = true }
local KUBE_SKIP_VAL = {
  ["-n"] = true, ["--namespace"] = true, ["--context"] = true, ["--kubeconfig"] = true,
  ["--cluster"] = true, ["--server"] = true, ["-s"] = true, ["--token"] = true,
  ["--as"] = true, ["--user"] = true, ["-f"] = true, ["-l"] = true, ["-o"] = true,
  ["--request-timeout"] = true,
}

local function split_segments(cmd)
  local segs, cur, quote = {}, {}, nil
  local i, n = 1, #cmd
  while i <= n do
    local c = cmd:sub(i, i)
    if quote then
      cur[#cur + 1] = c
      if c == "\\" and quote == '"' and i < n then
        i = i + 1; cur[#cur + 1] = cmd:sub(i, i)
      elseif c == quote then
        quote = nil
      end
    elseif c == "'" or c == '"' then
      quote = c; cur[#cur + 1] = c
    elseif c == "\\" and i < n then
      cur[#cur + 1] = c; i = i + 1; cur[#cur + 1] = cmd:sub(i, i)
    elseif c == ";" or c == "\n" or c == "(" or c == ")" or c == "`"
           or (c == "$" and cmd:sub(i + 1, i + 1) == "(")
           or c == "&" or c == "|" then
      local s = table.concat(cur):match("^%s*(.-)%s*$")
      if s ~= "" then segs[#segs + 1] = s end
      cur = {}
      if (c == "&" or c == "|") and cmd:sub(i + 1, i + 1) == c then i = i + 1
      elseif c == "$" and cmd:sub(i + 1, i + 1) == "(" then i = i + 1 end
    else
      cur[#cur + 1] = c
    end
    i = i + 1
  end
  local tail = table.concat(cur):match("^%s*(.-)%s*$")
  if tail ~= "" then segs[#segs + 1] = tail end
  return segs
end

local function tokenize(seg)
  local toks, cur, quote = {}, {}, nil
  local i, n = 1, #seg
  while i <= n do
    local c = seg:sub(i, i)
    if quote then
      if c == "\\" and quote == '"' and i < n then
        i = i + 1; cur[#cur + 1] = seg:sub(i, i)
      elseif c == quote then
        quote = nil
      else
        cur[#cur + 1] = c
      end
    elseif c == "'" or c == '"' then
      quote = c
    elseif c == "\\" and i < n then
      i = i + 1; cur[#cur + 1] = seg:sub(i, i)
    elseif c == "<" or c == ">" then
      if #cur > 0 then toks[#toks + 1] = table.concat(cur); cur = {} end
      if seg:sub(i + 1, i + 1) == c then i = i + 1 end
    elseif c:match("%s") then
      if #cur > 0 then toks[#toks + 1] = table.concat(cur); cur = {} end
    else
      cur[#cur + 1] = c
    end
    i = i + 1
  end
  if #cur > 0 then toks[#toks + 1] = table.concat(cur) end
  return toks
end

local function strip_env_and_wrappers(toks)
  local env, idx = {}, 1
  while idx <= #toks do
    local t = toks[idx]
    if t:match("^[A-Za-z_][A-Za-z0-9_]*=") then
      local k, v = t:match("^([A-Za-z_][A-Za-z0-9_]*)=(.*)$")
      env[k] = v
      idx = idx + 1
    else
      local base = t:match("([^/]+)$") or t
      if WRAPPERS[base] and idx < #toks then
        idx = idx + 1
        while idx <= #toks and toks[idx]:sub(1, 1) == "-" do
          local fl = toks[idx]
          idx = idx + 1
          if (base == "env" and fl == "-u") or (base == "sudo" and (fl == "-u" or fl == "-g")) then
            idx = idx + 1
          end
        end
      else
        break
      end
    end
  end
  local rest = {}
  for j = idx, #toks do rest[#rest + 1] = toks[j] end
  return env, rest
end

-- Normalize global leading flags for git (`git -C /repo --no-pager commit` -> effective subcmd `commit`, cwd `/repo`)
local function effective_args(base, rest, cwd, home)
  if base ~= "git" then return rest, cwd end
  local out = { rest[1] }
  local eff_cwd = cwd
  local j = 2
  while j <= #rest do
    local a = rest[j]
    if a == "-C" and rest[j + 1] then
      eff_cwd = paths.normalize_path(rest[j + 1], eff_cwd, home)
      j = j + 2
    elseif a == "-c" or a == "--git-dir" or a == "--work-tree" then
      j = j + 2
    elseif a == "--no-pager" or a == "-p" or a == "--paginate" or a == "--bare"
        or a:sub(1, 10) == "--git-dir=" or a:sub(1, 12) == "--work-tree=" then
      j = j + 1
    else
      for k = j, #rest do out[#out + 1] = rest[k] end
      break
    end
  end
  return out, eff_cwd
end

local function is_secret_var_name(var)
  local up = tostring(var or ""):upper()
  for part in up:gmatch("[^_]+") do
    if SECRET_VAR_PARTS[part] then return var end
  end
  if up:find("API_KEY", 1, true) or up:find("PRIVATE_KEY", 1, true) or up:find("ACCESS_KEY", 1, true) then
    return var
  end
  return nil
end

local function has_secret_var(text)
  for var in text:gmatch("%${?([A-Za-z_][A-Za-z0-9_]*)}?") do
    local hit = is_secret_var_name(var)
    if hit then return hit end
  end
  return nil
end

local function matches_val(val, spec)
  if type(spec) == "string" then return val == spec end
  if type(spec) == "table" then
    for _, x in ipairs(spec) do if val == x then return true end end
  end
  return false
end

local function match_rule(rule, base, env, rest, seg, cwd, home, position)
  if rule.cmd and not matches_val(base, rule.cmd) then return nil end
  if rule.unless_env and env[rule.unless_env] and env[rule.unless_env] ~= "" then return nil end
  if rule.exempt_positions and position ~= "" and matches_val(position, rule.exempt_positions) then
    return nil
  end
  local eff, eff_cwd = effective_args(base, rest, cwd, home)
  if rule.max_args ~= nil and (#eff - 1) > rule.max_args then return nil end
  if rule.arg2 and not matches_val(eff[2], rule.arg2) then return nil end
  if rule.arg3 and not matches_val(eff[3], rule.arg3) then return nil end
  if rule.any_args then
    local found = false
    for j = 2, #eff do
      if matches_val(eff[j], rule.any_args) then found = true; break end
    end
    if not found then return nil end
  end
  if rule.unless_substrings then
    local hay = " " .. table.concat(eff, " ") .. " "
    if rule.lower then hay = hay:lower() end
    local all_ok = true
    for _, sub in ipairs(rule.unless_substrings) do
      if not hay:find(rule.lower and sub:lower() or sub, 1, true) then
        all_ok = false
        break
      end
    end
    if all_ok then return nil end
  end
  if rule.allowed_positions then
    if position ~= "" and matches_val(position, rule.allowed_positions) then
      return nil
    end
    local who = (position ~= "" and position) or "unknown"
    return rule.reason or ("position '" .. who .. "' is not authorized to run `" .. base .. "`")
  end
  if rule.secret_var then
    local sv = has_secret_var(seg)
    if not sv and base == "printenv" then
      for j = 2, #eff do
        if eff[j]:sub(1, 1) ~= "-" then
          sv = is_secret_var_name(eff[j])
          if sv then break end
        end
      end
    end
    if not sv then return nil end
    return (rule.reason or "printing secret-shaped variable") .. " ($" .. sv .. ")"
  end
  if rule.all_substrings then
    local hay = " " .. table.concat(eff, " ") .. " "
    if rule.lower then hay = hay:lower() end
    for _, sub in ipairs(rule.all_substrings) do
      if not hay:find(rule.lower and sub:lower() or sub, 1, true) then return nil end
    end
  end
  if rule.any_substrings then
    local hay = " " .. table.concat(eff, " ") .. " "
    if rule.lower then hay = hay:lower() end
    local hit = false
    for _, sub in ipairs(rule.any_substrings) do
      if hay:find(rule.lower and sub:lower() or sub, 1, true) then hit = true; break end
    end
    if not hit then return nil end
  end
  if rule.target_equals_home then
    local target = eff[3] and paths.normalize_path(eff[3], eff_cwd, home) or eff_cwd
    if home == "" or target ~= home then return nil end
  end
  if rule.pattern and not seg:match(rule.pattern) then return nil end
  return rule.reason or ("denied by rule " .. tostring(rule.id or "command_rule"))
end

local function grant_applies(g, position, now_iso)
  if g.revoked ~= nil and g.revoked ~= false and g.revoked ~= "" then return false end
  if type(g.expires) == "string" and g.expires ~= "" and type(now_iso) == "string" and now_iso ~= "" then
    if g.expires < now_iso then return false end
  end
  if type(g.subject) == "string" and g.subject ~= "" then
    return g.subject == position or g.subject == "*"
  end
  if type(g.positions) == "table" and #g.positions > 0 then
    for _, p in ipairs(g.positions) do
      if p == position or p == "*" then return true end
    end
    return false
  end
  return true
end

local function match_ssh_host(tok, host_globs, g)
  for part in tok:gmatch("[^,]+") do
    local target = part:match("@([^:%s/]+)") or part:match("^([^:%s/]+)")
    if target then
      for _, host_glob in ipairs(host_globs or {}) do
        if paths.match_glob(target:lower(), host_glob:lower(), "") then
          return { decision = "deny", rule = g.id or "grant:ssh",
                   reason = "host " .. target .. " denied by grant " .. (g.id or "") }
        end
      end
    end
  end
  return nil
end

local function check_grants(head, rest, grants, position, now_iso)
  for _, g in ipairs(grants or {}) do
    if g.effect == "deny" and type(g.scope) == "table" and grant_applies(g, position, now_iso) then
      if g.scope.cli and head == g.scope.cli.command then
        local pats = g.scope.cli.args_match
        if type(pats) ~= "table" or #pats == 0 then
          return { decision = "deny", rule = g.id or "grant:cli", reason = g.reason or ("denied by grant " .. (g.id or "")) }
        end
        local joined = table.concat(rest, " ")
        for _, pat in ipairs(pats) do
          if joined:find(pat, 1, true) then
            return { decision = "deny", rule = g.id or "grant:cli", reason = g.reason or ("denied by grant " .. (g.id or "")) }
          end
        end
      end
      if g.scope.ssh and (head == "ssh" or head == "scp" or head == "rsync") then
        local skip_next = false
        for j = 2, #rest do
          local tok = rest[j]
          if skip_next then
            skip_next = false
          elseif SSH_SKIP_VAL[tok] then
            skip_next = true
          elseif tok == "-o" then
            -- Inspect ProxyCommand inside `-o ...`
            local next_v = rest[j + 1] or ""
            if next_v:lower():find("proxycommand", 1, true) then
              for word in next_v:gmatch("%S+") do
                local res = match_ssh_host(word, g.scope.ssh.hosts, g)
                if res then return res end
              end
            end
            skip_next = true
          elseif tok:sub(1, 2) == "-J" and #tok > 2 then
            local res = match_ssh_host(tok:sub(3), g.scope.ssh.hosts, g)
            if res then return res end
          elseif tok == "-J" or tok == "-L" or tok == "-R" then
            skip_next = false
          elseif tok:sub(1, 1) ~= "-" then
            -- Also check host inside `-L 8080:host:80`
            local fwd = tok:match("^%d+:([^:%s]+):%d+$")
            local res = match_ssh_host(fwd or tok, g.scope.ssh.hosts, g)
            if res then return res end
          end
        end
      end
      if g.scope.kubectl and head == "kubectl" then
        local kverb, skip_next = nil, false
        for j = 2, #rest do
          local tok = rest[j]
          if skip_next then skip_next = false
          elseif KUBE_SKIP_VAL[tok] then skip_next = true
          elseif tok:sub(1, 1) ~= "-" then kverb = tok; break end
        end
        for _, verb in ipairs(g.scope.kubectl.verbs or {}) do
          if kverb == verb then
            return { decision = "deny", rule = g.id or "grant:kubectl",
                     reason = "kubectl " .. verb .. " denied by grant " .. (g.id or "") }
          end
        end
      end
    end
  end
  return nil
end

local function check_inner(cmd, rules, grants, ctx, depth)
  if type(cmd) ~= "string" or cmd == "" or depth > 3 then return nil end
  local home = (ctx and ctx.home) or ""
  local cwd = (ctx and ctx.cwd) or ""
  local position = (ctx and ctx.position) or ""
  local now_iso = (ctx and ctx.now_iso) or ""
  local cmd_rules = (rules and rules.command_rules) or {}

  for _, seg in ipairs(split_segments(cmd)) do
    local toks = tokenize(seg)
    local env, rest = strip_env_and_wrappers(toks)
    local head = rest[1]
    if head then
      local base = head:match("([^/]+)$") or head

      -- Recursively inspect `bash -c "..."`, `bash -ec "..."`, `sh -lc "..."` payloads
      if SHELLS[base] then
        for j = 2, #rest - 1 do
          if rest[j]:match("^%-[A-Za-z]*c$") then
            local sub_res = check_inner(rest[j + 1], rules, grants, ctx, depth + 1)
            if sub_res then return sub_res end
          end
        end
      end

      for _, rule in ipairs(cmd_rules) do
        local reason = match_rule(rule, base, env, rest, seg, cwd, home, position)
        if reason then
          return { decision = "deny", rule = rule.id or "command_rule", reason = reason }
        end
      end

      -- Check ALL tokens (including j=1 for `< ~/.ssh/id_ed25519` redirection segments!),
      -- key=value args, and attached short-flag paths (`-i~/.ssh/id_ed25519`)
      for j = 1, #rest do
        local arg = rest[j]
        local candidate = nil
        local eq = arg:find("=", 1, true)
        if eq then
          candidate = arg:sub(eq + 1)
        elseif arg:sub(1, 1) == "-" and #arg > 2 and arg:sub(2, 2) ~= "-" then
          local tail = arg:sub(3)
          if tail:sub(1, 1) == "/" or tail:sub(1, 1) == "~" or tail:sub(1, 1) == "$" then
            candidate = tail
          end
        elseif arg:sub(1, 1) ~= "-" then
          candidate = arg
        end
        if candidate and candidate ~= "" then
          local norm = paths.normalize_path(candidate, cwd, home)
          local hit = paths.match_any(norm, rules and rules.deny_read, home)
          if hit then
            return { decision = "deny", rule = "G5",
                     reason = "command references protected path (" .. hit .. ")" }
          end
        end
      end

      local gres = check_grants(base, rest, grants, position, now_iso)
      if gres then return gres end
    end
  end
  return nil
end

function M.check(cmd, rules, grants, ctx)
  return check_inner(cmd, rules, grants, ctx, 0)
end

return M
