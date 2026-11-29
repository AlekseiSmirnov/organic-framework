# Migrating an Organization from OF v1 to OF v2

Status: **ready for user organizations**.

This guide is written for an organization already running **Organic Framework v1** (`registry/positions.yaml`, Python `bin/of`, `of-server`, `of-relay`, `of-listen`) — and specifically for **the agent (structure keeper or admin agent)** executing the migration with the owner's approval.

## 0. How v1 and v2 Coexist (Zero-Downtime Strangler-Fig)

OF v2 does **not** require a flag-day rewrite or closing your running sessions:

- **One dispatcher (`of-dispatch`)** sits in `~/.local/bin/of` and reads `~/.config/of/implementations.yaml` + `~/.config/of/orgs.yaml`.
- **`default: v1` stays active** while you migrate one organization at a time (`implementation: v2` on that org's entry in `~/.config/of/orgs.yaml`).
- **Your existing v1 infrastructure stays untouched:** `herdr` panes, `of-server`, `of-relay`, `of-listen`, `of.db`, ClickHouse, `registry/grants.yaml`, and `registry/positions.yaml` continue to work normally.
- **Instant rollback:** `of-switch set <org> v1` returns the organization to v1 immediately with zero data loss.

### What Changes in v2

| Layer | OF v1 | OF v2 |
|---|---|---|
| Organization structure | `registry/positions.yaml` | `config/organization.lua` (evaluated inside Bench's closed Lua sandbox; `positions.yaml` kept in sync during transition) |
| Packages & rules | Python modules in `bin/` | 18 pure-Lua Bench packages (`of-standard`, `of-views`, `of-studio`, `of-org-topology`, `of-alerts`, ...) cryptographically sealed in `Benchfile.lock` |
| Guard (`PreToolUse`) | Python `of_guard.py` | Compiled Rust `of-hook-rs` + `of-supervisor` (`hook.sock`), evaluating org `security/rules.lua` fail-closed |
| External credentials & tools | Ad-hoc scripts, env vars, or harness-local tokens | Declarative `config/access.lua` + generic zero-secret `of-supervisor` Doors ([`doors.md`](doors.md)) |
| Agent guidance | Long prose in `AGENTS.md` | Progressive-disclosure Bench package `skills/*/SKILL.md` synced to Claude Code / Codex / AGY |

---

## 1. Prerequisites & Installing v2 Binaries + Packages

Keep v1 untouched at its existing path (for example `~/organic-framework`). Install v2 side-by-side (for example under `~/of-v2/`):

**Quick install (prebuilt release tarball with SHA-256 verification — installs `of-rs`, `of-hook`, `of-server`, and all 18 Bench packages to `~/of-v2/`):**

```bash
curl -fsSL https://raw.githubusercontent.com/organic-framework/organic-framework/main/scripts/install-v2.sh | sh
```

> **Note:** For a standalone v2 host (Step 9 `of-rs init`), `install-v2.sh` is everything you need. Only if you are running a **side-by-side v1/v2 transition** using the optional Python `of-switch` / `of_org_lua.py` helpers in steps 1.2–1.3 below, also clone the repository into `~/of-v2/organic-framework/`.

Or install manually from a build host / release tarball:

1. **Install the Rust host binaries** (`of-rs`, `of-hook`, `of-server`) into `~/of-v2/bin/` and symlink into `~/.local/bin/`:
   - Build `of-host-rs` (`cargo build --release --workspace`) on a **remote build host or CI** (never run heavy `cargo` builds on a laptop), or unpack a release tarball for your OS/architecture. Note that Cargo outputs `target/release/of-hook` (symlinked as `~/.local/bin/of-hook-rs` below).
   - Verify the **Rust Purity Audit** on any custom build (must return `0` matches — Rust carries zero org, package, tool, or harness names):
     ```bash
     grep -rnEi "of-access|of-guard|of-asks|of-adapters|of-standard|kubectl|grafana|github|claude|codex|herdr" of-host-rs/crates/
     ```
   - Link the binaries:
     ```bash
     mkdir -p ~/.local/bin
     ln -sfn ~/of-v2/bin/of-rs     ~/.local/bin/of-rs
     ln -sfn ~/of-v2/bin/of-hook   ~/.local/bin/of-hook-rs
     ln -sfn ~/of-v2/bin/of-server ~/.local/bin/of-server-rs
     ```
2. **Install the 18 pure-Lua Bench packages** into `~/of-v2/packages/` (including `of-standard`, `of-access`, `of-guard`, `of-hooks`, `of-asks`, `of-adapters`, `of-organizational-structure`, `of-onboarding`, `of-views`, `of-studio`, `of-org-topology`, `of-alerts`, etc.), and if using the optional v1/v2 side-by-side switcher, place the repository at `~/of-v2/organic-framework/` and Python Bench at `~/.local/share/bench`:
   ```bash
   mkdir -p ~/.local/share
   ln -sfn ~/of-v2/bench ~/.local/share/bench
   ```
3. **Register both implementations** with `of-switch`:
   ```bash
   ~/of-v2/organic-framework/bin/of-switch add v1 ~/organic-framework --description "Legacy OF v1" --default
   ~/of-v2/organic-framework/bin/of-switch add v2 ~/of-v2/organic-framework --bench ~/of-v2/bench --description "Organic Lua + Bench + Rust v2"
   ~/of-v2/organic-framework/bin/of-switch install-shims --bin-dir ~/.local/bin --apply
   ~/of-v2/organic-framework/bin/of-switch check
   ```

---

## 2. Convert Your Organization Repository (Declarative v2 Layout)

Run every step inside your organization's repository (`ORG_DIR`, e.g. `~/acme/org`). Nothing in v1 breaks while you prepare these files.

### 2a. Convert `registry/positions.yaml` → `config/organization.lua` (Zero-Drift Verified)

`bin/of_org_lua.py` renders `registry/positions.yaml` into Lua and round-trip verifies it through Bench's sandboxed Lua reader before writing:

```bash
# Dry-run first (must report `"diffs": []`):
python3 ~/of-v2/organic-framework/bin/of_org_lua.py "$ORG_DIR"

# Write config/organization.lua once diffs is empty:
python3 ~/of-v2/organic-framework/bin/of_org_lua.py "$ORG_DIR" --apply
```

> **Important:** In v2, `of who`, `of status`, `of inbox --mine`, and `of send` read `config/organization.lua` as the authoritative registry. Whenever you update a position's `holder.session` (spawn, carry, or harness move), update **both** `config/organization.lua` and `registry/positions.yaml` while v1 tools remain installed.

### 2b. Create `Benchfile`, `app/objects/*.lua`, `security/rules.lua`, and `config/access.lua`

1. **`Benchfile`** at `$ORG_DIR/Benchfile` (use an **absolute path** — `Benchfile` does not expand `~`):
   ```lua
   package "of-standard" { path = "/home/<user>/of-v2/packages/of-standard" }
   ```
2. **Seed the 5 required `app/objects/*.lua` state-machine models** from the package generator templates (`of-standard` validates that `question`, `task`, `handover`, `position`, and `diff` objects exist before locking):
   ```bash
   mkdir -p "$ORG_DIR/app/objects"
   cp ~/of-v2/packages/of-asks/generators/question/app/objects/*.lua \
      ~/of-v2/packages/of-handover/generators/handover/app/objects/*.lua \
      ~/of-v2/packages/of-organizational-structure/generators/structure/app/objects/*.lua \
      "$ORG_DIR/app/objects/"
   ```
3. **`security/rules.lua`** at `$ORG_DIR/security/rules.lua`:
   - Start from `~/of-v2/packages/of-guard/generators/rules/security/rules.lua` (if present) or the template below, and declare your organization's `deny_read`, `deny_write`, `command_rules`, and per-position CLI `allowed_positions` allowlists.
   - Always protect your contour's secret roots, harness auth stores, and door token directories:
     ```lua
     return {
       deny_read = {
         "~/.config/<org>/**",
         "~/.codex/auth.json",
         "~/.codex/.credentials.json",
         "~/.codex/secrets/**",
         "~/.local/state/of/tokens/**",
         "~/.local/state/of/doors/mcp/**",
         "~/.local/state/of/doors/ssh/**",
       },
       deny_write = {
         "~/.config/of/orgs.yaml",
         "~/.config/of/server.yaml",
       },
       command_rules = {
         -- Add org-specific CLI allowlists (e.g. kubectl, helm) and dangerous command rules
       },
     }
     ```
4. **`config/access.lua`** at `$ORG_DIR/config/access.lua`:
   - Replace ad-hoc credential wrappers, refresh timers, and tokens stored in `~/.codex/` or `~/.claude/` with declarative `of-supervisor` Doors. See [`doors.md`](doors.md) for full schemas (`kube`/`http_proxy`, `github_app`/`jwt_exchange_rs256`, `ssh_door`/`exec_door`, `mcp_door`). Note that `mcp_door` with `bearer_token_file` requires an explicit `upstream_url`.
   - Keep `custody: true` keys off the agent contour unless explicitly approved by the owner.

### 2c. Lock & Validate `Benchfile.lock`

```bash
of-rs bench install --project "$ORG_DIR"
of-rs bench validate --project "$ORG_DIR"
of-rs bench check --project "$ORG_DIR"   # must print: ok
```

> **Fail-closed integrity:** Editing any `.lua` config (`security/rules.lua`, `config/access.lua`) without re-running `of-rs bench install` intentionally causes `of-hook-rs` and `of-supervisor` to fail closed with `lock_drift`. Always re-lock and commit `Benchfile.lock` together with config edits.

---

## 3. Start `of-supervisor` (Hook Socket + Zero-Secret Doors)

`of-supervisor` runs one lightweight Rust daemon per organization contour, serving:
- `hook.sock` (`0600`) for fast PreToolUse evaluation,
- `doors.sock` (`0600`) for token & exec doors,
- any declared `http_proxy` (`0600` Unix socket) and `mcp_door` endpoints,
- causal SQLite audit log at `~/.local/state/of/stores/<org>.db`.

### Linux (`systemd --user`, recommended on Linux contours)

Write `~/.config/systemd/user/of-supervisor.service`:

```ini
[Unit]
Description=Organic Framework v2 Rust Supervisor (<org>)
After=network.target

[Service]
Type=simple
WorkingDirectory=%h/<org-repo>
Environment=OF_AUTOMATION=1
Environment=SSH_AUTH_SOCK=
Environment=HOME=%h
ExecStart=%h/.local/bin/of-rs up --project %h/<org-repo> --org <org> --bind 127.0.0.1:7429 --socket %h/.local/state/of/doors/hook.sock
Restart=always
RestartSec=2

[Install]
WantedBy=default.target
```

Enable and verify:

```bash
systemctl --user daemon-reload
systemctl --user enable --now of-supervisor.service
curl -sf http://127.0.0.1:7429/health
```

### macOS (`launchd` user LaunchAgent)

Run interactively first to test, then install a `~/Library/LaunchAgents/dev.organic-framework.supervisor.<org>.plist` invoking:

```bash
~/.local/bin/of-rs up --project "$ORG_DIR" --org <org> --bind 127.0.0.1:7429 --socket ~/.local/state/of/doors/hook.sock
```

with `EnvironmentVariables` setting `OF_AUTOMATION=1` and `SSH_AUTH_SOCK=""`.

Confirm `curl -sf http://127.0.0.1:7429/health` returns `"ok": true` and lists every door declared in `config/access.lua`.

---

## 4. Wire Harnesses, Hooks, and Skills (Claude Code & Codex)

### 4a. PreToolUse Guard Hook

- **Claude Code:** your existing `~/.local/bin/of-hook` shim (installed by `of-switch install-shims`) automatically fast-paths `PreToolUse` for v2 orgs to `hook.sock` (with fallback to `of-hook-rs`).
- **Codex (`~/.codex/hooks.json` or `/etc/codex/requirements.toml`):** wire `PreToolUse` to:
  ```json
  {
    "type": "command",
    "command": "~/.local/bin/of-hook-rs run --project <org-dir> --event before_tool --harness codex",
    "timeout": 10
  }
  ```
  `of-hook-rs` automatically forwards `OF_POSITION` and `OF_ORG` from the process environment when absent in stdin JSON, so export `OF_POSITION=<canonical_name>` and `OF_ORG=<org>` in every agent pane (and pin them in `[shell_environment_policy.set]` for Codex position profiles).

### 4b. Codex Linux Sandbox Essentials (If Running Codex on Linux)

1. **Unix sockets for HTTP/K8s doors:** Codex's Linux `workspace-write` sandbox isolates host loopback TCP (`unshare --net`) while allowing Unix sockets (`dangerously_allow_all_unix_sockets = true`). Bind `http_proxy` / `kube` doors to `bind = "unix:~/.local/state/of/doors/k8s.sock"` and put a 2-line shim at `~/.local/bin/kubectl`:
   ```sh
   #!/bin/sh
   exec ~/.local/bin/of-rs door bridge --socket ~/.local/state/of/doors/k8s.sock --rewrite-env KUBECONFIG --default-file "$HOME/.kube/config" --from-url http://127.0.0.1:18320 -- /usr/bin/kubectl "$@"
   ```
2. **Loopback `curl` inside `port-forward` scripts:** Codex's managed `network_proxy` overrides `NO_PROXY` for sandboxed commands. Write one line to `~/.curlrc` so `curl` connects directly to sandbox-local `kubectl port-forward` ports while keeping external traffic on Codex's domain allowlist:
   ```text
   noproxy = "127.0.0.1,localhost"
   ```
3. **Binding Codex sessions in Herdr:** When launching or resuming a Codex pane, bind its thread ID with `--source herdr:codex` (Herdr 0.9.5 requires `herdr:codex` and a monotonic `--seq`):
   ```bash
   herdr pane report-agent-session <PANE_ID> \
     --source herdr:codex --agent codex --seq "$(date +%s%N)" \
     --agent-session-id <THREAD_ID> --session-start-source resume \
     -- codex resume <THREAD_ID> -C <CWD> -p <PROFILE> --no-alt-screen
   ```

### 4c. Sync Bench Package Skills to Agents (Including Admin Agents)

Run `of-sync-skills` so every agent (and your admin/builder agent) discovers the OF-way skills (`of-add-integration`, `of-use-doors`, `of-add-guard-rule`, `of-architecture-check`, `of-migrate-v1-to-v2`, `write-card`, `decide-to-ask`, `take-answer`):

```bash
# Preview:
~/of-v2/organic-framework/bin/of-sync-skills --packages-dir ~/of-v2/packages --project "$ORG_DIR"

# Apply (auto-detects existing ~/.codex, ~/.claude, ~/.gemini/config; or pass --target codex --target claude --target agy):
~/of-v2/organic-framework/bin/of-sync-skills --packages-dir ~/of-v2/packages --project "$ORG_DIR" --apply
```

### 4d. Compile Declarative Harness Profiles (`of-sync-profiles`)

Instead of hand-editing `~/.codex/of-pos-*.config.toml`, compile every position's profile directly from the locked `config/organization.lua` + `config/access.lua` + `registry/briefs/<name>.md` (supports `--out-dir`, `--state-dir`, and `--of-rs` overrides):

```bash
# Preview changes (door tokens are automatically redacted in diffs):
~/of-v2/organic-framework/bin/of-sync-profiles --project "$ORG_DIR" --dry-run --diff

# Write 0600 per-position profiles into ~/.codex/:
~/of-v2/organic-framework/bin/of-sync-profiles --project "$ORG_DIR"
```

### 4e. Unified Multi-Account Capacity & Codex Seat Rotation (`of-capacity-v2`)

Inspect Claude accounts and Codex seats together via the pure-Lua `of-capacity` package:

```bash
~/of-v2/organic-framework/bin/of-capacity-v2 --project "$ORG_DIR" status
~/of-v2/organic-framework/bin/of-capacity-v2 --project "$ORG_DIR" plan
```

When a Codex seat nears its weekly limit, add another seat with `of account add --codex <name>` and rotate positions cleanly (rollout + profile only, zero credential bleed) with `of-capacity-v2 --project "$ORG_DIR" move-codex --position <pos> --from-home ~/.codex --to-home ~/.codex-<name> --apply`.

---

## 5. Switch Over & Run the Empirical Verification Battery

Bind the organization to `v2`:

```bash
~/of-v2/organic-framework/bin/of-switch set <org> v2
~/of-v2/organic-framework/bin/of-switch status
```

Do **not** call the migration done until all 8 checks pass:

1. **Lock integrity:** `of-rs bench check --project "$ORG_DIR"` prints `ok`.
2. **Supervisor health:** `curl -sf http://127.0.0.1:7429/health` returns `"ok": true` and lists every declared door.
3. **Position binding:** `OF_ORG=<org> of who` lists **100%** of your live panes under their canonical position names (`0` unexpected `(no position)` panes).
4. **Guard negative + positive tests:**
   ```bash
   # Must exit 2 ("decision":"deny"):
   OF_POSITION=<non_admin_pos> of-hook-rs run --project "$ORG_DIR" --event before_tool --harness codex \
     <<< '{"tool_name":"Bash","tool_input":{"command":"cat ~/.codex/.credentials.json"},"cwd":"'"$ORG_DIR"'"}'

   # Must exit 0 ("decision":"allow"):
   OF_POSITION=<authorized_pos> of-hook-rs run --project "$ORG_DIR" --event before_tool --harness codex \
     <<< '{"tool_name":"Bash","tool_input":{"command":"git status"},"cwd":"'"$ORG_DIR"'"}'
   ```
5. **Real-sandbox Door checks (not just host shell!):** Inside an ephemeral sandboxed session of each owning position, run one real read-only call through every declared Door (`kubectl`, `gh`, `of-rs door exec`, MCP door) AND confirm an unauthorized position or denied tool is refused (`401` / `-32001` / `of-hook deny`).
6. **Coordination loop:** Verify `of send --from <posA> <posB> --fyi "v2 smoke"` → `of inbox --mine` → `of inbox --mine --take all` → `of status idle` succeeds with zero `--from` inside a live session (`CLAUDE_CODE_SESSION_ID` or `CODEX_THREAD_ID`).
7. **SQLite audit trail:** Confirm `sqlite3 ~/.local/state/of/stores/<org>.db "SELECT kind, count(*) FROM events GROUP BY kind;"` shows `of.door_*` events.
8. **Skill discovery:** Confirm your harness lists `of-add-integration`, `of-use-doors`, `of-add-guard-rule`, and `of-architecture-check` in its available skills.

---

## 6. Instant Rollback (Zero Data Loss)

If anything behaves unexpectedly during or after cutover:

```bash
# 1. Route the organization back to v1 immediately:
~/of-v2/organic-framework/bin/of-switch set <org> v1

# 2. (Optional) Stop of-supervisor if you are not using Doors yet:
systemctl --user stop of-supervisor.service   # Linux
```

Your v1 `registry/positions.yaml`, `of.db`, `of-server`, `of-relay`, and running agent panes remain intact.

---

## 7. Production Pitfalls Observed During Early v2 Migrations

Lessons recorded from migrating a user organization (do not repeat these):

1. **`of who` shows `(no position)` after updating `registry/positions.yaml`:** v2 reads `config/organization.lua`. Sync `holder` updates into `config/organization.lua` (or re-run `of_org_lua.py --apply`) and re-lock if needed.
2. **`herdr pane report-agent-session` silently ignored:** Herdr 0.9.5 requires positional `<PANE_ID>` (no `--pane` flag), `--source herdr:codex` (or `herdr:claude`), and a nanosecond `--seq` higher than the pane's current `state_change_seq`.
3. **`kubectl` returns `401 missing bearer token` over local HTTP:** Modern `client-go` refuses sending `Authorization: Bearer` over plain HTTP. `of-supervisor` solves this automatically via `/d/<door_token>` URL path prefixes stripped before forwarding.
4. **Host loopback TCP fails inside Codex's Linux sandbox:** `127.0.0.1:<port>` is isolated inside Codex's network namespace. Use `bind = "unix:~/.local/state/of/doors/<name>.sock"` + `of-rs door bridge` for CLI doors, and `~/.curlrc` (`noproxy = "127.0.0.1,localhost"`) for scripts that `curl` a local `kubectl port-forward`.
5. **OAuth tokens left in harness stores (`~/.codex/.credentials.json`):** Move MCP OAuth JSON into `~/.config/<org>/<service>/oauth.json` (`0600`) behind an `of-supervisor` `mcp_door`, delete the harness copy, and add `~/.codex/.credentials.json` + `~/.local/state/of/doors/mcp/**` to `security/rules.lua`.
6. **Empty Lua tables `{}` serialize as JSON `{}`:** In custom Lua Bench configs or extensions returning arrays to Rust (`Vec<T>`), emit `nil` instead of `{}` for empty lists so Rust defaults them cleanly to `[]`.
7. **Drifted `config/organization.lua` inside a Linux Codex sandbox:** `of_org_lua.py` reads `config/organization.lua` directly from `Benchfile.lock` (zero subprocesses, sandbox-safe) when its SHA-256 matches. If `config/organization.lua` is edited before `of-rs bench install` runs and live Lua evaluation cannot reach `systemd-run --user` inside a sandbox, `of` degrades gracefully to the last locked `Benchfile.lock` snapshot and prints a loud `WARNING` on stderr (while `of-guard` and `of-supervisor` continue to fail closed on security/access drift). Always run `of-rs bench install` immediately after editing `config/organization.lua`.

---

## Step 8: Replace Legacy Python Daemons & Timers with Native Rust (`of-rs services install`)

OF v2 replaces every resident Python daemon (`of-server`, `of-relay`, `of-listen`), systemd timer (`of-server-watchdog`, `of-listen-watchdog`, `of-server-backup`), hook entrypoint (`of-hook`), statusline (`of-statusline`), and fast-path CLI verb (`status`, `ask`, `asks`, `send`, `inbox`, `who`) with the single `of-rs` Rust binary + pure-Lua Bench packages (`of-views`, `of-studio`).

Generate all systemd user units, `~/.config/of/listen.yaml`, and `~/.local/bin/{of,of-hook,of-statusline}` wrappers in one command (preview first without `--apply`, then apply):

```bash
# Preview every generated file (zero hand-written units):
of-rs services install \
  --project ~/acme/org \
  --org acme \
  --terminal-bin /usr/bin/herdr \
  --views-dir ~/of-v2/packages/of-views \
  --include-coord \
  --use-lua-asks

# Apply atomically (backs up any existing unit/wrapper to *.pre-v2-bak; pass --legacy-of-bin if keeping a v1 checkout) and reload systemd:
of-rs services install \
  --project ~/acme/org \
  --org acme \
  --terminal-bin /usr/bin/herdr \
  --views-dir ~/of-v2/packages/of-views \
  --legacy-of-bin ~/organic-framework/bin/of \
  --include-coord \
  --use-lua-asks \
  --apply --reload

systemctl --user restart of-server.service of-relay.service of-listen.service of-supervisor.service
```

What this activates:
- **`of-rs coord`** (`of-server.service`, ~10–12 MB RSS): drop-in SQLite WAL + TLS/Unix-socket coordination & relay server.
- **`of-rs relay`** (`of-relay.service`, ~12–14 MB RSS): presence publisher, coord feed puller, and pane message delivery.
- **`of-rs listen`** (`of-listen.service`, ~10–12 MB RSS): spool drainer, 6 pure-Lua incremental folds (`answers`, `decisions`, `diffs_applied`, `handover_scopes`, `loop_events`, `pr_states`), pure-Lua `asks` card projector, pure-Lua `pulse` evaluator, and pure-Lua `blocked` screen detector.
- **`of-rs watchdog` & `of-rs backup`**: native Rust watchdogs and online SQLite backups (`rusqlite::backup::Backup`) with 14-day retention.
- **`of-rs up` Studio Bench Web App (`of-studio`)**: interactive owner dashboard mounted from locked Bench `webapp` packages at `http://127.0.0.1:7429/ui?token=$(cat ~/.local/state/of/tokens/<org>.token)` with JSON APIs (`/api/overview`, `/api/asks`, `/api/who`, `/api/doors`, `/api/health`, `POST /api/asks/answer`, `POST /api/send`) and SHA-256 asset verification — zero standalone web server process required.
- **Fast-path Rust CLI & Hooks**: `of status`, `of ask`, `of asks --chat`, `of send`, `of inbox --mine`, `of who`, `of-hook`, and `of-statusline` run natively in <25 ms inside read-only `$HOME` sandboxes with zero Python startup.

Verify zero resident Python daemons remain:

```bash
ps -u "$USER" -o pid,rss,cmd | grep -E "of-rs|bin/of" | grep -v grep
grep -rn "python3" ~/.config/systemd/user/of-*.service || echo "0 active Python systemd services"
```

---

## Step 9: Native v2 Bootstrap, Enrollment & Session Lifecycle (`of-rs init`, `enroll`, `spawn`, `carry`)

Once `of-rs` is installed, day-1 bootstrap and day-2 session lifecycle require zero Python scripts and zero manual dual-writes:

- **Bootstrap a new org (or convert an existing v1 `registry/positions.yaml` in one shot):**
  ```bash
  of-rs init --project ~/acme/org --org acme --packages-dir ~/of-v2/packages --apply --register
  of-rs bench check --project ~/acme/org   # ok
  ```
- **Enroll a second machine against an existing coordination server (generates `0600` Ed25519 key + `ship.yaml` + live auth check):**
  ```bash
  of-rs enroll --server https://coord.example.com --org acme --invite <invite-code>
  ```
- **Spawn or carry a position across seats/runtimes (updates `config/organization.lua`, writes `0600` harness profile, keeps legacy `registry/positions.yaml` synced if present, and re-locks `Benchfile.lock` atomically):**
  ```bash
  # Preview first:
  of-rs spawn --project ~/acme/org --position acme_org --runtime codex --cwd ~/acme/org --dry-run

  # Apply & re-lock atomically (add --exec to launch immediately):
  of-rs carry --project ~/acme/org --position acme_org --runtime codex --account seat2 --session <id> --cwd ~/acme/org --apply

  # Print the exact copy-pasteable resume command:
  of-rs resume-command --project ~/acme/org --position acme_org
  ```

