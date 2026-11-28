# Zero-Secret Doors (`of-access` + `of-supervisor`)

In OF v2, external credentials never enter agent sandboxes or harness config files (`~/.codex/`, `~/.claude/`). Every organization declares its external integrations once in `config/access.lua` (compiled by the pure-Lua `of-access` Bench package), and `of-supervisor` exposes zero-secret local **Doors** with per-position tokens and SQLite audit logging (`~/.local/state/of/stores/<org>.db`).

## Door Primitives

### 1. `kube` / `http_proxy` (REST, Watch, SPDY `port-forward`, WebSocket `exec`)
- **Use for:** Kubernetes APIs and internal TLS REST endpoints needing per-position Bearer tokens.
- **Transport:** `bind = "unix:~/.local/state/of/doors/k8s.sock"` (`0600`, zero host TCP ports). Emits zero-secret per-position client configs with path-prefix tokens (`/d/<door_token>`). Clients inside isolated network namespaces bridge to the Unix socket via `of-rs door bridge`.
- **Audit event:** `of.door_request` (`actor`, `door`, `profile`, `method`, `path`).

### 2. `github_app` / `jwt_exchange_rs256` (Short-Lived Token Broker)
- **Use for:** Non-admin GitHub Apps or any RS256 JWT → Bearer exchange.
- **Transport:** `doors.sock` (`0600`). Mints and caches short-lived tokens strictly in supervisor RAM (zero token files or refresh timers on disk).
- **Client usage:**
  - `git` credential helper: `of-rs door credential <name>`
  - CLI wrapper: `of-rs door env <name> GH_TOKEN --deny-subcmd "auth token" -- /usr/bin/gh "$@"`
- **Audit event:** `of.door_token_mint`.

### 3. `ssh_door` / `exec_door` (Scoped Remote Execution & Streaming SSH Transport)
- **Use for:** Allowlisted remote commands, piped binary streams (`tar | ssh`, `gzip`), `rsync`, `scp -O`, and Ansible playbooks over SSH with pinned `known_hosts`, `SSH_AUTH_SOCK=""`, and `OF_AUTOMATION=1`.
- **Privilege separation:** Declare separate doors for separate privilege levels — for example `ssh` (read-only fleet diagnostics) vs `ssh-gw` (gateway write) vs `ssh-ops` (service host write). Supports per-host `user@ip` entries in `hosts`.
- **Client usage:**
  - Single-command RPC: `of-rs door exec <door> <target> -- <command>` (auto-resolves `~/.local/state/of/doors/<door>/<OF_POSITION>.token`).
  - Streaming SSH-compatible transport (8-bit clean stdin/stdout/stderr, drop-in for `RSYNC_RSH`, `ANSIBLE_SSH_EXECUTABLE`, `scp -O -S`, and binary pipes): `of-rs door ssh <door> [ssh-opts...] <target> <command...>` (client-supplied `-i`/`-l`/`-o`/`user@` are safely ignored because the supervisor enforces the profile's own key, user, pinned `known_hosts`, and host allowlist).
- **Audit event:** `of.door_exec` (`actor`, `door`, `profile`, `target`, `host`, `cmd`, `exit_code`, plus `stream`, `bytes_in`, `bytes_out` for streaming sessions).

### 4. `mcp_door` (Audited Remote/Local MCP Proxy with OAuth Auto-Refresh & Tool Policy)
- **Use for:** Any HTTP/SSE MCP server (accounting, observability, chat, issue trackers, workflow engines).
- **Capabilities:**
  - Holds `oauth_file` (`0600`, automatically refreshes `refresh_token` and atomically persists rotated tokens; supplies `server_url` or use `upstream_url`) or `bearer_token_file` (requires explicit `upstream_url = "https://..."`) strictly outside agent sandboxes.
  - Exposes restart-stable per-position local URLs (`http://127.0.0.1:<port>/d/<door_token>`) so harnesses hold zero upstream URLs or tokens.
  - Enforces `allow_tools` and `deny_tools` globs on both `tools/list` (hiding disallowed tools) and `tools/call` (returning JSON-RPC `-32001`).
- **Audit event:** `of.door_mcp_call` (`actor`, `door`, `profile`, `method`, `tool`, `status`, `decision`).

## Declarative Harness Profile Compilation (`of-sync-profiles`)

Once `of-supervisor` is running and has emitted per-position door configs/URLs, run `of-sync-profiles --project <org-dir>` to deterministically generate `0600` Codex profiles (`~/.codex/of-pos-<name>.config.toml`) from `Benchfile.lock` (`config/organization.lua` + `of-access:resolve_all_positions`):

```bash
of-sync-profiles --project /path/to/org --dry-run --diff
of-sync-profiles --project /path/to/org
```

## Example `config/access.lua`

```lua
return {
  doors = {
    github = {
      kind = "github_app",
      app_id = 123456,
      installation_id = 789012,
      pem_path = "~/.config/acme/github-app/private-key.pem",
      ttl_seconds = 3300,
    },

    k8s = {
      kind = "kube",
      cluster = "acme-k8s",
      context_name = "acme-k8s",
      bind = "unix:~/.local/state/of/doors/k8s.sock",
      upstream_host = "192.0.2.10",
      upstream_port = 6443,
      default_profile = "ro",
      default_symlink_path = "~/.kube/config",
      profiles = {
        ro = {
          kubeconfig = "~/.config/acme/kube/ro.kubeconfig",
          default = true,
          positions = { "acme_org", "k8s_keeper" },
        },
      },
    },

    books_mcp = {
      kind = "mcp_door",
      bind = "127.0.0.1:18321",
      oauth_file = "~/.config/acme/books/oauth.json",
      profiles = {
        ["books-ro"] = {
          positions = { "books_keeper" },
          deny_tools = { "*create*", "*update*", "*delete*", "*post*", "*void*" },
        },
      },
    },

    ssh = {
      kind = "ssh_door",
      known_hosts_file = "~/.config/acme/ssh/known_hosts",
      profiles = {
        ["hosts-ro"] = {
          identity_file = "~/.config/acme/ssh/hosts-ro.ed25519",
          default_user = "hosts-ro",
          positions = { "hosts_keeper", "net_keeper" },
          hosts = { ["node-1"] = "192.0.2.20" },
        },
      },
    },
  },
}
```
