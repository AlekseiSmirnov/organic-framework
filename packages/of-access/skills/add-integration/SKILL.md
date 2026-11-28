---
name: of-add-integration
description: Add any external tool, MCP server, API, database, SSH host, or CLI credential to an Organic Framework organization the OF way (declarative config/access.lua + zero-secret of-supervisor Doors + of-guard protection). Use whenever wiring a new integration, fixing agent tool access, or migrating credentials onto an agent contour.
---

# Add an Integration the OF Way

Every external capability in Organic Framework flows through **one declarative source of truth** (`config/access.lua`) and **zero-opinion `of-supervisor` Doors**. Agents never hold real credentials, never run ad-hoc credential scripts, and never store tokens inside harness configs (`~/.codex/`, `~/.claude/`).

## 1. Choose the Right Door Primitive

| Need | OF Primitive in `config/access.lua` | Transport & Secret Boundary |
|---|---|---|
| Remote or local MCP server (accounting, observability, chat, issue trackers, workflow engines) | `kind = "mcp_door"` | `of-supervisor` holds `oauth_file` (with auto-refresh) or `bearer_token_file` in `~/.config/<org>/...` (`0600`), exposes `http://127.0.0.1:<port>/d/<door_token>`, enforces `allow_tools` / `deny_tools` on `tools/list` and `tools/call`, audit-logs `of.door_mcp_call`. |
| Kubernetes / TLS REST API with per-position Bearer auth | `kind = "kube"` or `"http_proxy"` | `of-supervisor` listens on a `0600` Unix socket (`bind = "unix:~/.local/state/of/doors/<name>.sock"` — zero host TCP ports), swaps per-position door token for real Bearer token in RAM, emits zero-secret client configs. Sandbox CLIs cross Linux netns via `of-rs door bridge`. |
| Short-lived JWT-exchanged token (GitHub App, cloud OIDC) | `kind = "github_app"` or `"jwt_exchange_rs256"` | `of-supervisor` mints and caches 1h tokens purely in RAM behind `doors.sock` (`0600`). Clients use `of-rs door credential <name>` or `of-rs door env <name> <VAR> --deny-subcmd ... -- <bin>`. |
| Scoped remote execution on non-custody hosts (SSH) | `kind = "ssh_door"` or `"exec_door"` | `of-supervisor` holds the non-custody key + pinned `known_hosts` (`0600`), enforces strict per-profile host allowlist + `SSH_AUTH_SOCK=""` + `OF_AUTOMATION=1`, audit-logs `of.door_exec`. Clients invoke `of-rs door exec <door> <target> -- <cmd>`. |
| Custody keys / prod root / money movement | **Keep off the agent contour** | Stays on the owner's machine or behind an explicit owner-approved gate. Never copy `custody: true` keys onto an agent contour without explicit owner sign-off. |

## 2. Never Do This (Anti-Patterns)

- **Never** write ad-hoc credential wrapper scripts, token-refresh cron/systemd timers, or cached token files on disk.
- **Never** put upstream secrets, secret MCP URLs, or OAuth tokens inside `~/.codex/config.toml`, `~/.codex/.credentials.json`, `~/.codex/of-pos-*.config.toml`, or `~/.claude/` — harness configs must contain only zero-secret local door URLs and env paths.
- **Never** open a host loopback TCP port when a `0600` Unix socket works (loopback TCP is reachable by other OS users on a shared host and blocked inside Codex's isolated Linux netns).
- **Never** hardcode org, tool, or harness names in `of-host-rs/crates/` — keep Rust 100% generic and drive behavior from `config/access.lua` + pure-Lua Bench packages.
- **Never** print secret values, tokens, PEMs, or raw OAuth files in stdout, logs, or chat.

## 3. Standard Procedure

1. **Store the real credential outside agent reach** (`~/.config/<org>/<service>/`, directory `0700`, file `0600`).
2. **Declare the door in `config/access.lua`** with explicit least-privilege `profiles` (`positions`, `hosts`, or `allow_tools` / `deny_tools`).
3. **Protect the secret path and door-token dir in `security/rules.lua`** (`deny_read` / `deny_write`, using the `of-add-guard-rule` skill).
4. **Lock and restart**:
   - `of-rs bench install --project <org-dir>`
   - Restart `of-supervisor.service` and confirm `/health` lists the new door.
5. **Point only authorized position profiles** at the emitted zero-secret door path/URL (never globally unless `default = true`).
6. **Verify empirically inside the real sandbox** (not just a host shell!):
   - Negative test 1: wrong/missing door token → `401` / refused.
   - Negative test 2: unauthorized position or denied tool/host → blocked by door policy or `of-guard`.
   - Positive test: authorized position runs a real read-only call inside the actual harness sandbox (`workspace-write` + `network_proxy`) and succeeds.
   - Audit test: verify `of.door_*` events landed in `~/.local/state/of/stores/<org>.db`.
