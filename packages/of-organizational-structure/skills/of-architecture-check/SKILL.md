---
name: of-architecture-check
description: Design and review gate for Organic Framework changes, admin/builder work, and organization setup. Enforces the 5 OF v2 invariants: zero-opinion Rust kernel, pure-Lua Bench packages, contour isolation, harness independence, and real-sandbox verification. Use before implementing new platform primitives, host setup, or org integrations.
---

# Organic Framework Architecture Check

Run this checklist before building or modifying any OF platform feature, host setup, or organization integration (especially as an admin/builder agent, `of_architect`, or `<org>_org`).

## The 5 Non-Negotiable OF Invariants

1. **Zero-Opinion Rust Kernel (`of-host-rs/crates/`)**
   - Rust provides only generic primitives: Lua sandbox/Bench lock verification, hook bus, SQLite event store, and generic Doors (`http_proxy`, `token_door`, `exec_door`, `mcp_door`, `door bridge`).
   - Rust must have **0 matches** on the Purity Audit: never hardcode package names (`of-access`, `of-guard`, `of-asks`, `of-adapters`, `of-standard`), organization names, tool names (`kubectl`, `grafana`, `github`), or harness names (`claude`, `codex`, `herdr`).
   - Run `grep -rnE "of-access|of-guard|of-asks|of-adapters|of-standard|kubectl|grafana|github|claude|codex|herdr" of-host-rs/crates/` (plus your organization's own names) before every build.

2. **Pure-Lua Bench Packages + Declarative Org Config**
   - All domain policy, door schemas, guard rules, and org structure live in pure-Lua Bench packages (`packages/of-*/`) and org-owned `config/*.lua` + `security/rules.lua`.
   - Every change to locked packages or org configs is cryptographically sealed in `Benchfile.lock` via `of-rs bench install`.
   - Framework material stays in the framework repo; org-specific data, names, hosts, and registries stay strictly in that org's repo.

3. **Strict Contour Isolation**
   - One organization per OS user (`0700` home), separate `herdr`, `of-server`, `of-supervisor`, and secret stores.
   - Prefer `0600` Unix sockets over loopback TCP ports (loopback TCP is reachable by other OS users on a shared host and blocked inside isolated Linux sandbox netns).
   - Keep `custody: true` credentials off agent contours unless explicitly approved by the owner.

4. **Harness Independence**
   - Never lock credentials, OAuth tokens, or policy inside one harness's private config (`~/.codex/.credentials.json`, `~/.codex/config.toml`, `~/.claude/`).
   - Credentials belong to `of-supervisor` (`0600` under `~/.config/<org>/`); harnesses receive only zero-secret door endpoints and generated profiles.

5. **Empirical Verification Inside the Real Sandbox**
   - A check passing in a host SSH shell does **not** prove it works inside a sandboxed agent pane (`workspace-write` + `unshare --net` + `network_proxy` + `PreToolUse` hook).
   - Always test the final path end-to-end inside an ephemeral sandboxed session of the target position, checking both negative (denied/401) and positive (allowed + audit event recorded) cases.
   - Never run heavy builds (`cargo`, `docker`, test suites) locally on a laptop — run them on the designated remote build host or CI.
