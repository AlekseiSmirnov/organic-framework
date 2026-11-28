---
name: of-use-doors
description: Understand and use Organic Framework zero-secret Doors (kubectl, gh/git, SSH exec doors, and MCP doors) as an operational agent inside a contour, and handle denials or missing scopes cleanly. Use when a tool call is blocked by of-guard, returns 401/denied, or needs expanded access.
---

# Using Organic Framework Doors

In an Organic Framework contour, your sandbox holds **zero raw secrets** by design. All external access is brokered by `of-supervisor` Doors scoped to your canonical position (`OF_POSITION`).

## How Your Tools Work

- **Kubernetes (`kubectl`)**: Your `KUBECONFIG` points to a zero-secret per-position door config backed by `of-supervisor`'s `0600` Unix socket (`k8s.sock`). You cannot read secrets (`can-i get secrets` is `no`) and only positions on the org's CLI allowlist may invoke `kubectl`.
- **Git & GitHub (`gh`, `git`)**: Authenticated automatically via short-lived in-RAM installation tokens from `of-supervisor`'s `doors.sock`. `gh auth token` is intentionally disabled.
- **Scoped SSH (`of-rs door exec` / `of-rs door ssh`)**: Authorized positions run allowlisted remote commands via `of-rs door exec <door> <target> -- <command>`, or 8-bit clean streaming transfers (`tar | ...`, `RSYNC_RSH`, `ANSIBLE_SSH_EXECUTABLE`, `scp -O -S`) via `of-rs door ssh <door> [ssh-opts...] <target> <command...>`. Only hosts listed for your profile are reachable; raw SSH keys are never readable in your sandbox.
- **Scoped MCP Servers**: Local door URLs (`http://127.0.0.1:<port>/d/<token>`) broker upstream auth in `of-supervisor` RAM and enforce per-profile `allow_tools` / `deny_tools`. Every call is audit-logged.

## When Access Is Denied

1. **Never attempt to work around `of-guard`** or inspect `~/.config/`, `~/.codex/auth.json`, `~/.codex/.credentials.json`, `~/.ssh/`, or `~/.local/state/of/doors/`.
2. **Identify why it was denied**:
   - `of-hook deny (...)` → blocked by `security/rules.lua` (outside your position's CLI or path boundary).
   - `tool_denied_by_door_policy` / `401` / `host not allowlisted` → outside your profile in `config/access.lua`.
   - `connection refused` on a remote IP → blocked by contour egress policy (`nftables` or Codex domain allowlist).
3. **Route cleanly**:
   - If the action belongs to another keeper (e.g. `k8s_keeper`, `hosts_keeper`, `sec_keeper`), send them a concise `of send` request with the exact evidence.
   - If your position legitimately needs the new scope, request a declarative change to `config/access.lua` / `security/rules.lua` via your organization's structure keeper (`<org>_org`) and declare your status (`of status waiting --on <position>`).
