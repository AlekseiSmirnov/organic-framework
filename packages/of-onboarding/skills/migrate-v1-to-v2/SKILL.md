---
name: of-migrate-v1-to-v2
description: Step-by-step runbook for migrating an existing Organic Framework v1 organization to OF v2 (Bench packages, config/organization.lua, security/rules.lua, config/access.lua, of-supervisor Doors, skills sync, and verification) with zero downtime and instant rollback. Use when upgrading a v1 org or onboarding a v1 user's agent onto OF v2.
---

# Migrate an Organization from OF v1 to OF v2

Follow [`docs/migrate-v1-to-v2.md`](docs/migrate-v1-to-v2.md) end-to-end. Never delete or stop v1 until all 8 verification checks pass.

## Sequence

1. **Install v2 side-by-side (`~/of-v2/`):** binaries (`of-rs`, `of-hook-rs`, `of-server-rs`), 16 pure-Lua Bench packages (`~/of-v2/packages/`), and `of-switch` shims (`default: v1`). Never run heavy `cargo` builds on a laptop.
2. **Convert the registry with zero semantic drift:**
   - `python3 ~/of-v2/organic-framework/bin/of_org_lua.py <org-dir>` (verify `"diffs": []`)
   - `python3 ~/of-v2/organic-framework/bin/of_org_lua.py <org-dir> --apply`
3. **Author declarative v2 org files:**
   - `Benchfile` (`package "of-standard" { path = "/path/to/of-v2/packages/of-standard" }`)
   - `security/rules.lua` (protect `~/.config/<org>/**`, `~/.codex/auth.json`, `~/.codex/.credentials.json`, `~/.codex/secrets/**`, `~/.local/state/of/doors/**`)
   - `config/access.lua` (replace ad-hoc credential scripts and harness-stored tokens with `of-supervisor` Doors: `kube`/`http_proxy` on `0600` Unix socket, `github_app`, `ssh_door`, `mcp_door`)
4. **Lock and start `of-supervisor`:**
   - `of-rs bench install --project <org-dir>` & `of-rs bench validate --project <org-dir>`
   - Install and start `of-supervisor.service` (systemd on Linux / launchd on macOS); verify `curl -sf http://127.0.0.1:7429/health`.
5. **Wire harness hooks & sync skills:**
   - Point `PreToolUse` at `of-hook-rs` (ensure `OF_POSITION` and `OF_ORG` are set in pane env).
   - On Linux Codex contours: use `unix:` socket + `of-rs door bridge` for CLI HTTP doors and `~/.curlrc` (`noproxy = "127.0.0.1,localhost"`) for `kubectl port-forward` scripts.
   - Sync Bench skills to every active harness (and admin agents): `of-sync-skills --packages-dir ~/of-v2/packages --project <org-dir> --apply`.
6. **Switch over & verify all 8 gates:**
   - `of-switch set <org> v2`
   - Verify: `of-rs bench check` (`ok`), `/health` (`ok: true` + all doors), `of who` (100% named, `0` unnamed), `of-hook-rs` negative + positive tests, real-sandbox Door tests, `of send`/`of inbox --mine`/`of status`, SQLite `of.door_*` audit rows, and skill discovery.
7. **Rollback anytime:** `of-switch set <org> v1` restores v1 immediately with zero data loss.
