-- Pure-Lua declarative access compiler (`of-access`).
-- Compiles an organization's `config/access.lua` + verified `grants` into:
--   1. `door_plan(ctx)`       -> generic manifest consumed by `of-supervisor` (http_proxies + token_doors)
--   2. `resolve_position(ctx)`-> effective env/MCPs/doors for one position
--   3. `render_host(ctx)`     -> derived protected_paths, codex_domains, and nftables egress rules

local M = {}

local function get_access_config(ctx)
  if type(ctx) ~= "table" then return {} end
  if type(ctx.access) == "table" then return ctx.access end
  local configs = ctx.configs
  if type(configs) == "table" then
    local entry = configs["config/access.lua"]
    if type(entry) == "table" and type(entry.values) == "table" then
      return entry.values
    end
    for _, v in pairs(configs) do
      if type(v) == "table" and type(v.values) == "table" and type(v.values.doors) == "table" then
        return v.values
      end
    end
  end
  return {}
end

local function grant_matches_position(g, position)
  if type(g.subject) == "string" and g.subject ~= "" then
    return g.subject == position or g.subject == "*"
  end
  if type(g.positions) == "table" and #g.positions > 0 then
    for _, p in ipairs(g.positions) do
      if p == position or p == "*" then return true end
    end
    return false
  end
  local gpos = g.position or g.to or g.holder
  if type(gpos) == "string" and gpos ~= "" then
    return gpos == position or gpos == "*"
  end
  return false
end

local function has_grant(grants, position, grant_id, now_iso)
  if not grant_id or grant_id == "" then return true end
  if type(grants) ~= "table" then return false end
  for _, g in ipairs(grants) do
    if type(g) == "table" then
      local revoked = g.revoked ~= nil and g.revoked ~= false and g.revoked ~= ""
      local expired = type(g.expires) == "string" and g.expires ~= ""
        and type(now_iso) == "string" and now_iso ~= "" and g.expires <= now_iso
      local is_deny = g.effect == "deny"
      if not revoked and not expired and not is_deny and grant_matches_position(g, position) then
        local gid = g.id or g.grant_id
        local gscope = type(g.scope) == "string" and g.scope or nil
        if gid == grant_id or g.system == grant_id or gscope == grant_id then
          return true
        end
      end
    end
  end
  return false
end

local function list_contains(arr, val)
  if type(arr) ~= "table" then return false end
  for _, v in ipairs(arr) do
    if v == val then return true end
  end
  return false
end

--- Build the generic supervisor DoorManifest from `config/access.lua`.
function M.door_plan(ctx)
  local cfg = get_access_config(ctx)
  local doors = cfg.doors or {}
  local state_dir = (ctx and ctx.state_dir) or "~/.local/state/of"
  local grants = (ctx and ctx.grants) or {}
  local now_iso = (ctx and ctx.now_iso) or ""

  local http_proxies = {}
  local token_doors = {}
  local exec_doors = {}
  local mcp_doors = {}

  -- Deterministic key order
  local names = {}
  for k in pairs(doors) do names[#names + 1] = k end
  table.sort(names)

  for _, name in ipairs(names) do
    local d = doors[name]
    if type(d) == "table" then
      if d.kind == "kube" or d.kind == "http_proxy" then
        local profiles = {}
        local pnames = {}
        for pk in pairs(d.profiles or {}) do pnames[#pnames + 1] = pk end
        table.sort(pnames)
        for _, pk in ipairs(pnames) do
          local p = d.profiles[pk]
          if type(p) == "table" then
            local allowed_ids = {}
            for _, pos in ipairs(p.positions or {}) do
              if has_grant(grants, pos, p.require_grant, now_iso) then
                allowed_ids[#allowed_ids + 1] = pos
              end
            end
            profiles[#profiles + 1] = {
              name = pk,
              source_client_config = p.source_client_config or p.kubeconfig,
              ca_pem_path = p.ca_pem_path,
              bearer_token_path = p.bearer_token_path,
              auth_header_prefix = p.auth_header_prefix or d.auth_header_prefix,
              headers_json_file = p.headers_json_file,
              header_map = p.header_map,
              token_helper_cmd = p.token_helper_cmd,
              token_ttl_seconds = p.token_ttl_seconds,
              default = (p.default == true) or (d.default_profile == pk),
              identities = (#allowed_ids > 0) and allowed_ids or nil,
            }
          end
        end
        http_proxies[#http_proxies + 1] = {
          name = name,
          bind = d.bind or "127.0.0.1:18320",
          upstream_host = d.upstream_host,
          upstream_port = d.upstream_port or 443,
          upstream_sni = d.upstream_sni or d.upstream_host,
          use_system_roots = (d.use_system_roots == true) or nil,
          auth_header_prefix = d.auth_header_prefix,
          allowed_methods = (type(d.allowed_methods) == "table" and #d.allowed_methods > 0) and d.allowed_methods or nil,
          deny_path_patterns = (type(d.deny_path_patterns) == "table" and #d.deny_path_patterns > 0) and d.deny_path_patterns or nil,
          context_name = d.context_name or d.cluster or name,
          emit_client_configs_dir = d.emit_client_configs_dir or (state_dir .. "/doors/" .. name),
          default_symlink_path = d.default_symlink_path,
          profiles = (#profiles > 0) and profiles or nil,
        }
      elseif d.kind == "github_app" or d.kind == "jwt_exchange_rs256" then
        local extra = d.extra_headers or {}
        if d.kind == "github_app" then
          if not extra["Accept"] then extra["Accept"] = "application/vnd.github+json" end
          if not extra["X-GitHub-Api-Version"] then extra["X-GitHub-Api-Version"] = "2022-11-28" end
        end
        local allowed_ids = {}
        for _, pos in ipairs(d.positions or d.identities or {}) do
          if has_grant(grants, pos, d.require_grant, now_iso) then
            allowed_ids[#allowed_ids + 1] = pos
          end
        end
        token_doors[#token_doors + 1] = {
          name = name,
          kind = "jwt_exchange_rs256",
          issuer = tostring(d.app_id or d.issuer or ""),
          pem_path = d.pem_path,
          exchange_host = d.exchange_host or "api.github.com",
          exchange_port = d.exchange_port or 443,
          exchange_path = d.exchange_path or ("/app/installations/" .. tostring(d.installation_id or "") .. "/access_tokens"),
          ttl_seconds = d.ttl_seconds or 3300,
          credential_host = d.credential_host or "github.com",
          credential_username = d.credential_username or "x-access-token",
          extra_headers = extra,
          emit_tokens_dir = d.emit_tokens_dir or (state_dir .. "/doors/" .. name),
          identities = (#allowed_ids > 0) and allowed_ids or nil,
        }
      elseif d.kind == "ssh_door" or d.kind == "exec_door" then
        local profiles = {}
        local pnames = {}
        for pk in pairs(d.profiles or {}) do pnames[#pnames + 1] = pk end
        table.sort(pnames)
        for _, pk in ipairs(pnames) do
          local p = d.profiles[pk]
          if type(p) == "table" then
            local allowed_ids = {}
            for _, pos in ipairs(p.positions or {}) do
              if has_grant(grants, pos, p.require_grant, now_iso) then
                allowed_ids[#allowed_ids + 1] = pos
              end
            end
            profiles[#profiles + 1] = {
              name = pk,
              identity_file = p.identity_file or p.key_path,
              known_hosts_file = p.known_hosts_file or d.known_hosts_file,
              default_user = p.default_user or p.user or "root",
              hosts = p.hosts or {},
              identities = (#allowed_ids > 0) and allowed_ids or nil,
              timeout_seconds = p.timeout_seconds or 60,
            }
          end
        end
        exec_doors[#exec_doors + 1] = {
          name = name,
          emit_tokens_dir = d.emit_tokens_dir or (state_dir .. "/doors/" .. name),
          profiles = (#profiles > 0) and profiles or nil,
        }
      elseif d.kind == "mcp_door" then
        local profiles = {}
        local pnames = {}
        for pk in pairs(d.profiles or {}) do pnames[#pnames + 1] = pk end
        table.sort(pnames)
        for _, pk in ipairs(pnames) do
          local p = d.profiles[pk]
          if type(p) == "table" then
            local allowed_ids = {}
            if (p.default == true or d.default_profile == pk) and (not p.require_grant or p.require_grant == "") then
              allowed_ids[#allowed_ids + 1] = "default"
            end
            for _, pos in ipairs(p.positions or {}) do
              if has_grant(grants, pos, p.require_grant, now_iso) then
                allowed_ids[#allowed_ids + 1] = pos
              end
            end
            profiles[#profiles + 1] = {
              name = pk,
              identities = (#allowed_ids > 0) and allowed_ids or nil,
              allow_tools = (type(p.allow_tools) == "table" and #p.allow_tools > 0) and p.allow_tools or nil,
              deny_tools = (type(p.deny_tools) == "table" and #p.deny_tools > 0) and p.deny_tools or nil,
            }
          end
        end
        mcp_doors[#mcp_doors + 1] = {
          name = name,
          bind = d.bind,
          upstream_url = d.upstream_url,
          oauth_file = d.oauth_file,
          bearer_token_file = d.bearer_token_file,
          headers_helper_cmd = d.headers_helper_cmd,
          emit_tokens_dir = d.emit_tokens_dir or (state_dir .. "/doors/mcp/" .. name),
          default_compat_path = d.default_compat_path,
          profiles = (#profiles > 0) and profiles or nil,
        }
      end
    end
  end

  return {
    socket = cfg.socket or (state_dir .. "/doors/doors.sock"),
    http_proxies = (#http_proxies > 0) and http_proxies or nil,
    token_doors = (#token_doors > 0) and token_doors or nil,
    exec_doors = (#exec_doors > 0) and exec_doors or nil,
    mcp_doors = (#mcp_doors > 0) and mcp_doors or nil,
  }
end

--- Resolve effective env vars, kubeconfig path, and MCPs for a single position.
function M.resolve_position(ctx)
  local cfg = get_access_config(ctx)
  local doors = cfg.doors or {}
  local position = (ctx and ctx.position) or "default"
  local state_dir = (ctx and ctx.state_dir) or "~/.local/state/of"
  local grants = (ctx and ctx.grants) or {}
  local now_iso = (ctx and ctx.now_iso) or ""

  local env = {}
  local mcps = {}
  local profiles = {}

  local door_names = {}
  for k in pairs(doors) do door_names[#door_names + 1] = k end
  table.sort(door_names)

  for _, name in ipairs(door_names) do
    local d = doors[name]
    if type(d) == "table" then
      local pnames = {}
      for pk in pairs(d.profiles or {}) do pnames[#pnames + 1] = pk end
      table.sort(pnames)

      if d.kind == "kube" or d.kind == "http_proxy" then
        local chosen = nil
        local matched_identity = nil
        local fallback_profile = d.default_profile
        for _, pk in ipairs(pnames) do
          local p = d.profiles[pk]
          if type(p) == "table" then
            if p.default == true and not fallback_profile then
              fallback_profile = pk
            end
            if list_contains(p.positions, position) and has_grant(grants, position, p.require_grant, now_iso) then
              chosen = pk
              matched_identity = position
              break
            end
          end
        end
        if not chosen and fallback_profile then
          local fp = d.profiles and d.profiles[fallback_profile]
          if type(fp) ~= "table" or has_grant(grants, position, fp.require_grant, now_iso) then
            chosen = fallback_profile
            matched_identity = "default"
          end
        end
        if chosen and matched_identity then
          local emit_dir = d.emit_client_configs_dir or (state_dir .. "/doors/" .. name)
          profiles[name] = { profile = chosen, identity = matched_identity }
          if d.kind == "kube" then
            env["KUBECONFIG"] = emit_dir .. "/" .. matched_identity .. ".kubeconfig"
          end
        end
      elseif d.kind == "mcp_http" then
        if d.default == true or list_contains(d.positions, position) then
          local mname = d.mcp_name or name
          mcps[mname] = { url = d.url, mode = d.mode or "read-only" }
        end
      elseif d.kind == "mcp_door" then
        local chosen = nil
        local matched_identity = nil
        local fallback_profile = d.default_profile
        for _, pk in ipairs(pnames) do
          local p = d.profiles[pk]
          if type(p) == "table" then
            if p.default == true and not fallback_profile then
              fallback_profile = pk
            end
            if list_contains(p.positions, position) and has_grant(grants, position, p.require_grant, now_iso) then
              chosen = pk
              matched_identity = position
              break
            end
          end
        end
        if not chosen and fallback_profile then
          local fp = d.profiles and d.profiles[fallback_profile]
          if type(fp) ~= "table" or has_grant(grants, position, fp.require_grant, now_iso) then
            chosen = fallback_profile
            matched_identity = "default"
          end
        end
        if chosen and matched_identity then
          local emit_dir = d.emit_tokens_dir or (state_dir .. "/doors/mcp/" .. name)
          local mname = d.mcp_name or name
          profiles[name] = { profile = chosen, identity = matched_identity }
          mcps[mname] = { url_file = emit_dir .. "/" .. matched_identity .. ".url", mode = chosen }
        end
      elseif d.kind == "ssh_door" or d.kind == "exec_door" then
        for _, pk in ipairs(pnames) do
          local p = d.profiles[pk]
          if type(p) == "table" and list_contains(p.positions, position) and has_grant(grants, position, p.require_grant, now_iso) then
            local host_names = {}
            for hname in pairs(p.hosts or {}) do host_names[#host_names + 1] = hname end
            table.sort(host_names)
            profiles[name] = { profile = pk, identity = position, hosts = host_names }
            break
          end
        end
      elseif d.kind == "slack_door" then
        local matched = {}
        for _, pk in ipairs(pnames) do
          local p = d.profiles[pk]
          if type(p) == "table" and list_contains(p.positions, position) and has_grant(grants, position, p.require_grant, now_iso) then
            matched[#matched + 1] = {
              profile = pk,
              channels = p.channels or {},
              verbs = p.verbs or { "read" },
              require_approval = (p.require_approval == true),
              allow_mentions = (p.allow_mentions == true),
              rate_limit = p.rate_limit,
            }
          end
        end
        if #matched > 0 then
          profiles[name] = matched
          if d.url then
            mcps[name] = { url = d.url, mode = "scoped" }
          end
        end
      end
    end
  end

  return {
    position = position,
    profiles = profiles,
    env = env,
    mcps = mcps,
  }
end

--- Batch-resolve effective env/MCPs/doors for a list of position names in one Lua call.
function M.resolve_all_positions(ctx)
  ctx = type(ctx) == "table" and ctx or {}
  local out = {}
  for _, pos in ipairs(ctx.positions or {}) do
    if type(pos) == "string" and pos ~= "" then
      out[pos] = M.resolve_position({
        access = ctx.access,
        configs = ctx.configs,
        state_dir = ctx.state_dir,
        grants = ctx.grants,
        now_iso = ctx.now_iso,
        position = pos,
      })
    end
  end
  return out
end

--- Render host artifacts (protected secret paths, Codex proxy domains, nftables egress) from config/access.lua.
function M.render_host(ctx)
  local cfg = get_access_config(ctx)
  local doors = cfg.doors or {}
  local egress = cfg.egress or {}

  local protected = {}
  local seen = {}
  local function add_prot(p)
    if type(p) == "string" and p ~= "" and not seen[p] then
      seen[p] = true
      protected[#protected + 1] = p
    end
  end

  for _, d in pairs(doors) do
    if type(d) == "table" then
      add_prot(d.pem_path)
      add_prot(d.token_path)
      add_prot(d.read_token_path)
      add_prot(d.write_token_path)
      add_prot(d.oauth_file)
      add_prot(d.bearer_token_file)
      add_prot(d.headers_helper_cmd)
      for _, p in pairs(d.profiles or {}) do
        if type(p) == "table" then
          add_prot(p.source_client_config or p.kubeconfig)
          add_prot(p.bearer_token_path)
          add_prot(p.headers_json_file)
          add_prot(p.identity_file or p.key_path)
        end
      end
    end
  end
  for _, p in ipairs(cfg.extra_protected_paths or {}) do
    add_prot(p)
  end
  table.sort(protected)

  return {
    protected_paths = protected,
    codex_domains = egress.allow_domains or {},
    deny_endpoints = egress.deny_endpoints or {},
  }
end

return M
