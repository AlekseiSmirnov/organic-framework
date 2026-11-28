-- Pure-Lua OS sandbox compiler: compiles security/rules.lua into:
--   1) Real Linux bwrap arguments (DNS/TLS /etc, allow_unix_sockets, workspace-scoped deny_write,
--      explicit/heuristic file vs dir deny_read masks, workspace secret files, --clearenv)
--   2) macOS Seatbelt (.sb) profile (escaped paths + /System/Volumes/Data aliases) + Claude Code sandbox JSON
local paths = require "lib.paths"
local M = {}

local function literal_prefix(glob, home)
  local p = paths.expand_home(glob, home)
  if p:sub(1, 1) ~= "/" then return nil end
  local cut = p:find("[%*%?]", 1)
  if cut then
    p = p:sub(1, cut - 1):gsub("/+$", "")
  end
  if p == "" or p == "/" then return nil end
  return p
end

local KNOWN_DOT_DIRS = {
  [".ssh"] = true, [".aws"] = true, [".config"] = true, [".codex"] = true,
  [".docker"] = true, [".local"] = true, [".gnupg"] = true, [".kube"] = true,
}

local function is_file_like(glob, resolved, opts)
  if opts and type(opts.file_paths) == "table" and opts.file_paths[resolved] then return true end
  if opts and type(opts.dir_paths) == "table" and opts.dir_paths[resolved] then return false end
  if type(glob) ~= "string" or glob:find("[%*%?]") then return false end
  if resolved:sub(-2) == ".d" then return false end
  local base = resolved:match("([^/]+)$") or ""
  if base == ".env" or base:sub(1, 5) == ".env." or base == ".netrc" or base == ".pgpass" then
    return true
  end
  if base:sub(1, 1) == "." and KNOWN_DOT_DIRS[base] then
    return false
  end
  return base:find("%.", 2) ~= nil
    or base:match("^id_") ~= nil
    or base:match("_rsa$") ~= nil
    or base:match("_ed25519$") ~= nil
    or base == "passwd"
    or base == "credentials"
end

local function is_under(p, root)
  if not p or not root or root == "" then return false end
  root = root:gsub("/+$", "")
  return p == root or p:sub(1, #root + 1) == root .. "/"
end

local function sb_escape(s)
  return tostring(s):gsub("\\", "\\\\"):gsub('"', '\\"'):gsub("[\r\n]", "")
end

function M.compile_bwrap(rules, opts)
  opts = opts or {}
  local home = opts.home or "/home/of"
  local workspace = opts.workspace or home
  local scratch = opts.scratch or (home .. "/.local/state/of/scratch")

  local args = {
    "--unshare-all",
  }
  if not opts.no_network then
    args[#args + 1] = "--share-net"
  end
  for _, a in ipairs({
    "--unshare-user", "--disable-userns", "--die-with-parent", "--new-session",
    "--clearenv",
    "--setenv", "HOME", home,
    "--setenv", "PATH", "/usr/local/bin:/usr/bin:/bin",
    "--setenv", "OF_AUTOMATION", "1",
    "--setenv", "SSH_AUTH_SOCK", "",
    "--ro-bind", "/usr", "/usr",
    "--ro-bind", "/bin", "/bin",
    "--ro-bind", "/lib", "/lib",
    "--ro-bind-try", "/lib64", "/lib64",
    "--ro-bind-try", "/etc/resolv.conf", "/etc/resolv.conf",
    "--ro-bind-try", "/etc/hosts", "/etc/hosts",
    "--ro-bind-try", "/etc/ssl", "/etc/ssl",
    "--ro-bind-try", "/etc/ca-certificates", "/etc/ca-certificates",
    "--dev", "/dev",
    "--proc", "/proc",
    "--tmpfs", "/tmp",
    "--bind", workspace, workspace,
    "--bind", scratch, scratch,
  }) do
    args[#args + 1] = a
  end

  -- Bind allow_unix_sockets parent directories so agents can reach hook.sock
  local sock_seen = {}
  for _, s in ipairs((rules and rules.allow_unix_sockets) or opts.allow_unix_sockets or {}) do
    local sp = paths.expand_home(s, home)
    local dir = sp:match("^(.+)/[^/]+$")
    if dir and dir ~= "" and not sock_seen[dir] then
      sock_seen[dir] = true
      args[#args + 1] = "--bind-try"
      args[#args + 1] = dir
      args[#args + 1] = dir
    end
  end

  local deny_read_list = {}
  local deny_read_seen = {}
  for _, g in ipairs((rules and rules.deny_read) or {}) do
    local d = literal_prefix(g, home)
    if d and not deny_read_seen[d] then
      deny_read_seen[d] = true
      deny_read_list[#deny_read_list + 1] = { path = d, is_file = is_file_like(g, d, opts) }
    end
  end
  -- Also mask any host-discovered workspace secret files (e.g. matching **/.env, **/*.pem, **/*.key)
  for _, f in ipairs(opts.workspace_secret_files or {}) do
    if type(f) == "string" and f ~= "" and not deny_read_seen[f] then
      deny_read_seen[f] = true
      deny_read_list[#deny_read_list + 1] = { path = f, is_file = true }
    end
  end

  local function covered_by_deny_read(p)
    for _, item in ipairs(deny_read_list) do
      if is_under(p, item.path) then return true end
    end
    return false
  end

  -- 1. Apply deny_write ONLY for paths inside writable roots (never leak unrelated outside dirs into the jail!)
  local deny_write_seen = {}
  for _, g in ipairs((rules and rules.deny_write) or {}) do
    local d = literal_prefix(g, home)
    local inside_writable = is_under(d, workspace) or is_under(d, scratch)
    if d and inside_writable and not deny_write_seen[d] and not covered_by_deny_read(d) then
      deny_write_seen[d] = true
      args[#args + 1] = "--ro-bind-try"
      args[#args + 1] = d
      args[#args + 1] = d
    end
  end

  -- 2. Apply deny_read LAST so masks ALWAYS override earlier mounts
  for _, item in ipairs(deny_read_list) do
    if item.is_file then
      args[#args + 1] = "--ro-bind"
      args[#args + 1] = "/dev/null"
      args[#args + 1] = item.path
    else
      args[#args + 1] = "--tmpfs"
      args[#args + 1] = item.path
    end
  end

  return {
    platform = "linux",
    runtime = "bwrap",
    args = args,
    allow_egress = (rules and rules.allow_egress) or {},
  }
end

function M.compile_macos(rules, opts)
  opts = opts or {}
  local home = opts.home or "/Users/user"
  local deny_read = {}
  local deny_write = {}
  for _, g in ipairs((rules and rules.deny_read) or {}) do
    deny_read[#deny_read + 1] = paths.expand_home(g, home)
  end
  for _, g in ipairs((rules and rules.deny_write) or {}) do
    deny_write[#deny_write + 1] = paths.expand_home(g, home)
  end
  local sockets = {}
  for _, s in ipairs((rules and rules.allow_unix_sockets) or opts.allow_unix_sockets or {}) do
    sockets[#sockets + 1] = paths.expand_home(s, home)
  end

  local sb = {
    "(version 1)",
    '(import "bsd.sb")',
    "(allow default)",
  }
  local function emit_deny(op, d, is_file)
    local esc = sb_escape(d)
    local kind = is_file and "literal" or "subpath"
    sb[#sb + 1] = string.format('(deny %s (%s "%s"))', op, kind, esc)
    if d:sub(1, 7) == "/Users/" then
      sb[#sb + 1] = string.format('(deny %s (%s "/System/Volumes/Data%s"))', op, kind, esc)
    end
  end

  for _, g in ipairs((rules and rules.deny_read) or {}) do
    local d = literal_prefix(g, home)
    if d then emit_deny("file-read*", d, is_file_like(g, d, opts)) end
  end
  for _, g in ipairs((rules and rules.deny_write) or {}) do
    local d = literal_prefix(g, home)
    if d then emit_deny("file-write*", d, is_file_like(g, d, opts)) end
  end

  return {
    platform = "darwin",
    seatbelt = table.concat(sb, "\n") .. "\n",
    claude_sandbox = {
      enabled = true,
      filesystem = { denyRead = deny_read, denyWrite = deny_write },
      network = {
        allowedDomains = (rules and rules.allow_egress) or {},
        allowUnixSockets = sockets,
      },
    },
  }
end

function M.compile(platform, rules, opts)
  if platform == "darwin" or platform == "macos" then
    return M.compile_macos(rules, opts)
  end
  return M.compile_bwrap(rules, opts)
end

return M
