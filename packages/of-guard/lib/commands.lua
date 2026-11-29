-- Pure-Lua generic declarative command rule engine and signed org grant matcher.
-- Handles wrappers (command/env/exec/sudo/bash -c), global git flags (-C/-c), attached short-flag paths,
-- $HOME expansion, SSH jump/forward hosts, complete kubectl flags, and grant expiry/revocation.
local paths = require "lib.paths"
local M = {}

local SECRET_VAR_PARTS = {
  SECRET = true, TOKEN = true, PASSWORD = true, PASSWD = true, API_KEY = true,
  APIKEY = true, PRIVATE_KEY = true, ACCESS_KEY = true, CREDENTIAL = true, AUTH = true,
}

local WRAPPERS = { command = true, env = true, exec = true, nohup = true, nice = true, sudo = true, time = true, timeout = true }
local SHELLS   = { sh = true, bash = true, zsh = true, dash = true }
local SSH_SKIP_VAL = { ["-i"] = true, ["-p"] = true, ["-l"] = true, ["-F"] = true, ["-c"] = true, ["-b"] = true }
local KUBE_SKIP_VAL = {
  ["-n"] = true, ["--namespace"] = true, ["--context"] = true, ["--kubeconfig"] = true,
  ["--cluster"] = true, ["--server"] = true, ["-s"] = true, ["--token"] = true,
  ["--as"] = true, ["--as-group"] = true, ["--user"] = true, ["-f"] = true, ["-l"] = true,
  ["-o"] = true, ["--request-timeout"] = true, ["-v"] = true, ["--v"] = true,
  ["--certificate-authority"] = true, ["--client-certificate"] = true, ["--client-key"] = true,
  ["--cache-dir"] = true, ["--username"] = true, ["--password"] = true,
}

local function split_segments(cmd)
  local segs, cur, quote = {}, {}, nil
  local i, n = 1, #cmd
  while i <= n do
    local c = cmd:sub(i, i)
    if quote then
      if quote == '"' and c == "\\" and i < n then
        cur[#cur + 1] = c
        i = i + 1; cur[#cur + 1] = cmd:sub(i, i)
      elseif quote == '"' and c == "$" and cmd:sub(i + 1, i + 1) == "(" then
        -- Extract nested `$(...)` command substitution inside double quotes and evaluate recursively.
        local start_i = i + 2
        local pdepth, j, inner_q = 1, start_i, nil
        while j <= n and pdepth > 0 do
          local cj = cmd:sub(j, j)
          if inner_q then
            if inner_q == '"' and cj == "\\" and j < n then
              j = j + 1
            elseif cj == inner_q then
              inner_q = nil
            end
          elseif cj == "'" or cj == '"' then
            inner_q = cj
          elseif cj == "(" then
            pdepth = pdepth + 1
          elseif cj == ")" then
            pdepth = pdepth - 1
          end
          j = j + 1
        end
        local inner = cmd:sub(start_i, pdepth == 0 and (j - 2) or n)
        for _, sub in ipairs(split_segments(inner)) do
          segs[#segs + 1] = sub
        end
        i = j - 1
      elseif quote == '"' and c == "`" then
        local j = i + 1
        while j <= n do
          local cj = cmd:sub(j, j)
          if cj == "\\" and j < n then j = j + 2
          elseif cj == "`" then break
          else j = j + 1 end
        end
        local inner = cmd:sub(i + 1, j - 1)
        for _, sub in ipairs(split_segments(inner)) do
          segs[#segs + 1] = sub
        end
        i = j
      else
        cur[#cur + 1] = c
        if c == quote then
          quote = nil
        end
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
  local toks, write_targets, cur, quote = {}, {}, {}, nil
  local expect_write = false
  local function flush()
    if #cur > 0 then
      local tok = table.concat(cur)
      cur = {}
      toks[#toks + 1] = tok
      if expect_write then
        write_targets[#write_targets + 1] = tok
        expect_write = false
      end
    end
  end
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
      -- Handle fd prefixes like `1>`, `2>`, `&>`
      if c == ">" and #cur == 1 and (cur[1] == "1" or cur[1] == "2" or cur[1] == "&") then
        cur = {}
      else
        flush()
      end
      if c == ">" then
        expect_write = true
        local nxt = seg:sub(i + 1, i + 1)
        if nxt == ">" or nxt == "|" or nxt == "&" then
          i = i + 1
          if nxt == "&" then expect_write = false end -- e.g., 2>&1
        end
      else
        if seg:sub(i + 1, i + 1) == "<" then i = i + 1 end
      end
    elseif c:match("%s") then
      flush()
    else
      cur[#cur + 1] = c
    end
    i = i + 1
  end
  flush()
  return toks, write_targets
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
          if fl == "--" then break end
          if (base == "env" and (fl == "-u" or fl == "-C" or fl == "-S"))
             or (base == "nice" and fl == "-n")
             or (base == "timeout" and (fl == "-s" or fl == "-k" or fl == "--signal" or fl == "--kill-after"))
             or (base == "sudo" and (fl == "-u" or fl == "-g" or fl == "-C" or fl == "-h" or fl == "-p")) then
            idx = idx + 1
          end
        end
        if base == "timeout" and idx <= #toks and toks[idx]:match("^%d") then
          idx = idx + 1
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
    elseif a:sub(1, 2) == "-C" and #a > 2 then
      eff_cwd = paths.normalize_path(a:sub(3), eff_cwd, home)
      j = j + 1
    elseif a == "-c" or a == "--git-dir" or a == "--work-tree" then
      j = j + 2
    elseif (a:sub(1, 2) == "-c" and #a > 2)
        or a == "--no-pager" or a == "-p" or a == "--paginate" or a == "--bare"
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

local function collect_positions(target, spec)
  if type(spec) == "string" and spec ~= "" then
    target[spec] = true
  elseif type(spec) == "table" then
    for _, x in ipairs(spec) do
      if type(x) == "string" and x ~= "" then
        target[x] = true
      end
    end
  end
end

local function resolve_allowed_positions(rule, access_cfg)
  local has_spec = rule.allowed_positions ~= nil
    or rule.allow_from_door ~= nil
    or rule.allow_from_doors ~= nil
  if not has_spec then return nil end

  local allowed = {}
  collect_positions(allowed, rule.allowed_positions)

  local door_names = {}
  if type(rule.allow_from_door) == "string" and rule.allow_from_door ~= "" then
    door_names[#door_names + 1] = rule.allow_from_door
  elseif type(rule.allow_from_door) == "table" then
    for _, dn in ipairs(rule.allow_from_door) do
      if type(dn) == "string" and dn ~= "" then door_names[#door_names + 1] = dn end
    end
  end
  if type(rule.allow_from_doors) == "string" and rule.allow_from_doors ~= "" then
    door_names[#door_names + 1] = rule.allow_from_doors
  elseif type(rule.allow_from_doors) == "table" then
    for _, dn in ipairs(rule.allow_from_doors) do
      if type(dn) == "string" and dn ~= "" then door_names[#door_names + 1] = dn end
    end
  end

  local doors = type(access_cfg) == "table" and type(access_cfg.doors) == "table" and access_cfg.doors or nil
  if doors then
    for _, dn in ipairs(door_names) do
      local d = doors[dn]
      if type(d) == "table" then
        if d.default == true then
          allowed["*"] = true
        end
        collect_positions(allowed, d.positions)
        collect_positions(allowed, d.identities)
        if type(d.profiles) == "table" then
          for _, prof in pairs(d.profiles) do
            if type(prof) == "table" then
              collect_positions(allowed, prof.positions)
            end
          end
        end
      end
    end
  end
  return allowed
end

local function match_rule(rule, base, env, rest, seg, cwd, home, position, access_cfg)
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
  local allowed_pos = resolve_allowed_positions(rule, access_cfg)
  if allowed_pos then
    if position ~= "" and (allowed_pos[position] or allowed_pos["*"]) then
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
          elseif tok:sub(1, 2) == "-o" and #tok > 2 then
            local opt_v = tok:sub(3)
            if opt_v:lower():find("proxycommand", 1, true) then
              for word in opt_v:gmatch("%S+") do
                local res = match_ssh_host(word, g.scope.ssh.hosts, g)
                if res then return res end
              end
            end
          elseif tok:sub(1, 2) == "-J" and #tok > 2 then
            local res = match_ssh_host(tok:sub(3), g.scope.ssh.hosts, g)
            if res then return res end
          elseif (tok:sub(1, 2) == "-L" or tok:sub(1, 2) == "-R" or tok:sub(1, 2) == "-W") and #tok > 2 then
            local spec = tok:sub(3)
            local fwd = spec:match("^[^:]*:([^:%s]+):%d+$") or spec:match("^([^:%s]+):%d+$")
            local res = match_ssh_host(fwd or spec, g.scope.ssh.hosts, g)
            if res then return res end
          elseif tok == "-J" or tok == "-L" or tok == "-R" or tok == "-W" then
            skip_next = false
          elseif tok:sub(1, 1) ~= "-" then
            -- Also check host inside `-L 8080:host:80` or `-W host:22`
            local fwd = tok:match("^[^:]*:([^:%s]+):%d+$") or tok:match("^([^:%s]+):%d+$")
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
  if type(cmd) ~= "string" or cmd == "" then return nil end
  if depth > 3 then
    return {
      decision = "deny",
      rule = "depth_limit",
      reason = "nested shell command exceeds maximum inspection depth",
    }
  end
  local home = (ctx and ctx.home) or ""
  local cwd = (ctx and ctx.cwd) or ""
  local position = (ctx and ctx.position) or ""
  local now_iso = (ctx and ctx.now_iso) or ""
  local access_cfg = (ctx and ctx.access) or (ctx and type(ctx.configs) == "table" and ctx.configs["config/access.lua"]) or nil
  local cmd_rules = {}
  for _, r in ipairs((rules and rules.command_rules) or {}) do cmd_rules[#cmd_rules + 1] = r end
  for _, r in ipairs((rules and rules.deny_commands) or {}) do cmd_rules[#cmd_rules + 1] = r end
  local checked_candidates = {}

  for _, seg in ipairs(split_segments(cmd)) do
    local toks, write_targets = tokenize(seg)
    local env, rest = strip_env_and_wrappers(toks)

    -- Check env-prefix assignment values against deny_read (e.g. KUBECONFIG=~/.kube/admin.yaml)
    for _, v in pairs(env) do
      if type(v) == "string" and v ~= "" then
        local norm = paths.normalize_path(v, cwd, home)
        local hit = paths.match_any(norm, rules and rules.deny_read, home)
        if hit then
          return {
            decision = "deny",
            rule = "G5",
            reason = "command environment references protected path (" .. hit .. ")",
          }
        end
      end
    end

    local ci = rules and rules.case_insensitive == true
    local deny_read_except = rules and rules.deny_read_except or nil

    -- Check shell write-redirection targets (`>`, `>>`, `>|`) against deny_write and deny_read
    for _, wt in ipairs(write_targets) do
      if type(wt) == "string" and wt ~= "" then
        local norm = paths.normalize_path(wt, cwd, home)
        local whit = paths.match_any(norm, rules and rules.deny_write, home, ci)
        if whit then
          return {
            decision = "deny",
            rule = "deny_write",
            reason = "shell redirection writes to protected path (" .. whit .. ")",
          }
        end
        local rhit = paths.match_denied(norm, rules and rules.deny_read, deny_read_except, home, ci)
        if rhit then
          return {
            decision = "deny",
            rule = "G5",
            reason = "shell redirection references protected path (" .. rhit .. ")",
          }
        end
      end
    end

    local head = rest[1]
    if head then
      local base = head:match("([^/]+)$") or head
      if ci then base = base:lower() end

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
        local reason = match_rule(rule, base, env, rest, seg, cwd, home, position, access_cfg)
        if reason then
          return { decision = "deny", rule = rule.id or "command_rule", reason = reason }
        end
      end

      -- File-mutating commands also check operands against deny_write (not just `>` redirects).
      local WRITE_CMDS = {
        cp = true, mv = true, rm = true, rmdir = true, ln = true, install = true,
        tee = true, chmod = true, chown = true, chflags = true, touch = true,
        truncate = true, dd = true, sed = true, perl = true, python = true, python3 = true,
      }
      local is_write_cmd = WRITE_CMDS[base] == true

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
        if candidate and candidate ~= "" and not checked_candidates[candidate] then
          checked_candidates[candidate] = true
          local norm = paths.normalize_path(candidate, cwd, home)
          local hit = paths.match_denied(norm, rules and rules.deny_read, deny_read_except, home, ci)
          if hit then
            return { decision = "deny", rule = "G5",
                     reason = "command references protected path (" .. hit .. ")" }
          end
          if is_write_cmd then
            local whit = paths.match_any(norm, rules and rules.deny_write, home, ci)
            if whit then
              return { decision = "deny", rule = "G21",
                       reason = "command `" .. base .. "` modifies protected path (" .. whit .. ")" }
            end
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
