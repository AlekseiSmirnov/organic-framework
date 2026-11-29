# Organic Framework v2 Bench Packages

Organic Framework v2 separates the **zero-opinion Rust host kernel** (`of-rs`, `of-hook`, `of-server`) from **pure-Lua Bench packages** sealed by SHA-256 in every organization's `Benchfile.lock`.

- **10 Core packages** ship inside `organic-framework` (`packages/`) and are installed automatically by `of-rs init`.
- **9 Official standalone packages** live in their own repositories under `github.com/organic-framework/` and are installed on demand with `of-rs bench add` (pinned by Git tag or 40-hex commit SHA, cached locally, and verified offline by `of-rs bench check`).

---

## Core Packages (bundled in `packages/`)

| Package | Role |
|---|---|
| `of-standard` | Top-level Core bundle pulling in all 9 core primitives below. |
| `of-state-machine` | Generic deterministic state-machine engine for Lua workflows. |
| `of-records` | Canonical event & schema declaration DSL (`records/`). |
| `of-hooks` | Pre/post tool-call hook pipeline declarations. |
| `of-guard` | Declarative security rules (`deny_read`, `deny_write`, `command_rules`, position boundaries). |
| `of-access` | Declarative zero-secret Doors (`config/access.lua`: exec doors, HTTP/MCP doors, token scopes). |
| `of-organizational-structure` | Positions, units, mandates, owners, aliases, and structure validation. |
| `of-adapters` | Harness-agnostic runtime/terminal adapters (pure Lua; zero harness names in Rust). |
| `of-views` | Pure-Lua event folds (`folds.lua`), card projections (`asks.lua`), blocked screen detection, and pulse rules. |
| `of-org-topology` | Three-realm organization topology (`value`, `ops`, `admin`), execution cadences, DSM working-set sizing, and inter-realm delivery contracts. |

---

## Official Standalone Packages (`github.com/organic-framework/of-*`)

Install any standalone package into your organization repository with `of-rs bench add`:

```sh
# Install by explicit Git URL + SemVer tag (resolved to 40-hex commit SHA + per-file SHA-256 in Benchfile.lock)
of-rs bench add --project ~/acme/org of-inventory \
  --git https://github.com/organic-framework/of-inventory.git \
  --tag v0.2.0

# Or set a default git host once in Benchfile:
#   source { git_host = "https://github.com" }
# and use <owner>/<package>@<tag> shorthand:
of-rs bench add --project ~/acme/org organic-framework/of-alerts@v0.1.0
```

| Package | Repository | Release / Ref | Purpose |
|---|---|---|---|
| `of-inventory` | `https://github.com/organic-framework/of-inventory` | `v0.2.0` | Live tech-asset, people, and access-edge inventory; 4 Shadow Nets (billing/mail, code/CI, DNS/TLS, identity) reconciliation; 3-pillar keeper blueprints; parallel SSO kill-switch offboarding. |
| `of-alerts` | `https://github.com/organic-framework/of-alerts` | `v0.1.0` | Pure-Lua alert intake, normalization, dedup/storm-breaker, Tier 1/2 policy routing, and alert folds. |
| `of-studio` | `https://github.com/organic-framework/of-studio` | `v1.0.0` | Browser UI (`web/index.html`, SHA-256 sealed) and view generators served by `of-rs up` at `/ui`. |
| `of-asks` | `https://github.com/organic-framework/of-asks` | `main` (v2 in PR #3) | Owner decision cards (`question`, `task`), ask events, views, and card-writing skills (`decide-to-ask`, `write-card`, `take-answer`). |
| `of-diagnose` | `https://github.com/organic-framework/of-diagnose` | `v1.0.0` | Organization health diagnostics (`lib/org_health.lua`, `lib/diagnose.lua`). |
| `of-capacity` | `https://github.com/organic-framework/of-capacity` | `v1.0.0` | Multi-account capacity scoring and session balance planning. |
| `of-onboarding` | `https://github.com/organic-framework/of-onboarding` | `v1.0.0` | Onboarding checklists and v1-to-v2 migration skills. |
| `of-handover` | `https://github.com/organic-framework/of-handover` | `v1.0.0` | Position handover objects and scope event definitions. |
| `of-schedule` | `https://github.com/organic-framework/of-schedule` | `v1.0.0` | Declarative scheduling primitives for recurring operational work. |

### Example `Benchfile` combining Core + Standalone Git packages

```lua
source { git_host = "https://github.com" }

package "of-standard"  { path = "./vendor/of-v2/packages/of-standard" }
package "of-asks"      { git = "https://github.com/organic-framework/of-asks.git",      rev = "f6077a5a4bb6fc50b9d9d93b08622e45832ac200" }
package "of-studio"    { git = "https://github.com/organic-framework/of-studio.git",    tag = "v1.0.0" }
package "of-inventory" { git = "https://github.com/organic-framework/of-inventory.git", tag = "v0.2.0" }
package "of-alerts"    { git = "https://github.com/organic-framework/of-alerts.git",    tag = "v0.1.0" }
```

Run `of-rs bench install --project <org>` to fetch, resolve every Git ref to a 40-hex commit SHA, cache under `$XDG_DATA_HOME/of/bench-cache` (override with `OF_BENCH_CACHE_DIR`), and seal every file digest in `Benchfile.lock`. Runtime `of-rs bench check` and `of-rs up` verify all digests 100% offline with zero network calls.
