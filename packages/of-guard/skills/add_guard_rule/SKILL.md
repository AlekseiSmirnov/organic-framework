---
name: of-add-guard-rule
description: Add or update a protective rule in Organic Framework's security/rules.lua (deny_read, deny_write, command_rules, allowed_positions), re-lock Benchfile.lock, and verify both allow and deny behavior with of-hook-rs. Use whenever locking down a new credential path, CLI command, or position boundary.
---

# Add a Guard Rule (`add_guard_rule`)

Guard rules live declaratively in `<org>/security/rules.lua` and are enforced fail-closed by `of-guard` through `of-hook-rs` and `of-supervisor`.

## 1. Pick the Right Rule Type

- **Secret files / credential dirs / door token stores**: add glob patterns to `deny_read` (and `deny_write` for owner-only config files) — e.g.:
  - `"~/.config/<org>/**"`
  - `"~/.codex/auth.json"`, `"~/.codex/.credentials.json"`, `"~/.codex/secrets/**"`
  - `"~/.local/state/of/doors/mcp/**"`
- **Dangerous command patterns**: add `{ id = "<RULE-ID>", cmd = "<bin>", pattern = "<lua-pattern>", reason = "..." }` to `command_rules`.
- **Position-scoped CLI allowlists**:
  - **Preferred for Door-backed CLIs (single source of truth)**: add `{ id = "<ORG>-CLI-<TOOL>", cmd = "<bin>", allow_from_door = "<door_name>", reason = "..." }` (or `allow_from_doors = { "<door1>", "<door2>" }`). `of-guard` reads `doors.<door_name>.profiles.*.positions` directly from locked `config/access.lua` (and merges any explicit `allowed_positions`), eliminating Door-vs-Guard allowlist drift.
  - **Static CLI allowlists (non-door tools)**: add `{ id = "<ORG>-CLI-<TOOL>", cmd = "<bin>", allowed_positions = { ... }, reason = "..." }`.

## 2. Rules for Writing Safe Guards

- **Fail closed**: if `OF_POSITION` is empty or unknown, `allowed_positions` rules must deny.
- **Never leak secret values** in rule reasons, warnings, or audit payloads — name only the protected path pattern or rule ID.
- **No bypasses**: never rely on agents "remembering" not to read a secret file if a path rule can block it mechanically.
- **Keep `Benchfile.lock` in sync**: editing `security/rules.lua` without running `of-rs bench install` intentionally causes `lock_drift` deny (fail-closed integrity check).

## 3. Procedure & Mandatory Verification

1. Edit `<org>/security/rules.lua`.
2. Re-lock: `of-rs bench install --project <org>`.
3. Restart `of-supervisor.service` so the live hook socket loads the new locked policy.
4. **Empirically test BOTH outcomes with `of-hook-rs`** before calling it done:
   - **Negative test (must exit `2` with `"decision":"deny"` and your rule ID)**:
     ```bash
     OF_POSITION=<unauthorized_pos> of-hook-rs run --project <org> --event before_tool --harness codex \
       <<< '{"tool_name":"Bash","tool_input":{"command":"<blocked command>"},"cwd":"<org>"}'
     ```
   - **Positive test (must exit `0` with `"decision":"allow"`)** for an authorized position or benign command so the rule doesn't over-block normal work.
5. Commit `security/rules.lua` and `Benchfile.lock` together with your `Position: <name>` trailer.
