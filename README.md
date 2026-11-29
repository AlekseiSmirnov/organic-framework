<!-- site:skip -->
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://github.com/organic-framework/organic-framework/raw/main/.github/readme/header-dark.jpg">
  <img alt="Organic Framework, set in grass bent by the wind. Grow an organization of people and agents. The state-of-the-art way to build, run and reshape a company, with the human experience at its heart." src=".github/readme/header-light.jpg" width="100%">
</picture>

**[Install v2](#install-of-v2)** &nbsp;·&nbsp; [Quickstart](#quickstart) &nbsp;·&nbsp; [Packages](docs/packages.md) &nbsp;·&nbsp; [Doors](docs/doors.md) &nbsp;·&nbsp; [Migrate v1 → v2](docs/migrate-v1-to-v2.md) &nbsp;·&nbsp; [Guide](docs/guide.md) &nbsp;·&nbsp; [Changelog](CHANGELOG.md) &nbsp;·&nbsp; [Apache-2.0](LICENSE)
<!-- /site:skip -->

Organic Framework (OF) organizes people and AI agents as one organization. Every job is a position, with a canonical name, a system, an owner, and a mandate, and a person holds a position just as an agent does.

**Organic Framework v2** is a clean **Rust + Pure Lua** platform:
- **Zero-opinion Rust host kernel** (`of-rs`, `of-hook`, `of-server`): single-binary CLI, fail-closed tool guard, zero-secret Doors supervisor, coordination server, relay, listener, and offline SHA-256 Bench package verifier. Zero Python runtime dependency.
- **10 Core Pure-Lua Bench packages** (`packages/`): organization structure, 3-realm org topology (`of-org-topology`), declarative guard rules (`of-guard`), zero-secret Doors (`of-access`), harness adapters (`of-adapters`), records, hooks, state machines, and views.
- **Composable Standalone Bench packages** (`github.com/organic-framework/of-*`): install optional capabilities (`of-studio`, `of-inventory`, `of-alerts`, `of-asks`, `of-diagnose`, `of-capacity`, `of-onboarding`, `of-handover`, `of-schedule`) via pinned Git tags with `of-rs bench add`.

> **Looking for OF v1 (legacy Python runtime)?** It is preserved on the frozen [`v1` branch](https://github.com/organic-framework/organic-framework/tree/v1) and tag `v0.2.0`. Use `scripts/migrate-v1-data.py` and [`docs/migrate-v1-to-v2.md`](docs/migrate-v1-to-v2.md) for a one-time data migration from v1 to v2.

## What OF v2 gives you

| | |
|---|---|
| **Positions, held by people and agents** | Declarative `config/organization.lua` defines units, realms (`value`, `ops`, `admin`), owners, mandates, and aliases. Sessions can move or restart while the position stays. |
| **Zero-secret Doors (`of-access`)** | Credentials stay outside agent contours in `of-supervisor`. Agents call scoped exec, HTTP, or MCP doors (`of-rs door ...`) without ever seeing raw API keys or tokens ([`docs/doors.md`](docs/doors.md)). |
| **Fail-closed Guard (`of-guard`)** | `of-hook` evaluates declarative Lua rules before every tool call in milliseconds over a local Unix socket, blocking secret reads, forbidden commands, and cross-position writes. |
| **SHA-256 Sealed Packages (`Benchfile.lock`)** | Every Core and Git-installed Bench package is sealed by file-level SHA-256 digests and verified offline before the supervisor starts ([`docs/packages.md`](docs/packages.md)). |

## Install OF v2

Prebuilt release tarballs (`linux-x86_64`, `linux-aarch64`, `darwin-aarch64`) with verified `SHA256SUMS`:

```sh
# Install a specific release (for example v2.0.0-rc.1) or omit OF_VERSION for latest stable:
OF_VERSION=v2.0.0-rc.1 curl -fsSL https://raw.githubusercontent.com/organic-framework/organic-framework/v2.0.0-rc.1/scripts/install-v2.sh | sh
```

This installs `of-rs`, `of-hook-rs`, `of-server-rs`, and the 10 Core Bench packages into `~/of-v2` and links the binaries into `~/.local/bin`.

### Building from source

```sh
git clone https://github.com/organic-framework/organic-framework.git ~/organic-framework
cd ~/organic-framework/of-host-rs
cargo build --locked --release --workspace
```

## Quickstart

```sh
# 1. Initialize a new organization repository with the 10 Core packages
of-rs init --project ~/acme/org --org acme --packages-dir ~/of-v2/packages --apply
of-rs bench check --project ~/acme/org

# 2. (Optional) Add standalone Bench packages by pinned Git tag / commit
of-rs bench add --project ~/acme/org of-asks \
  --git https://github.com/organic-framework/of-asks.git --rev f6077a5a4bb6fc50b9d9d93b08622e45832ac200
of-rs bench add --project ~/acme/org of-studio \
  --git https://github.com/organic-framework/of-studio.git --tag v1.0.0
of-rs bench add --project ~/acme/org of-inventory \
  --git https://github.com/organic-framework/of-inventory.git --tag v0.2.0

# 3. Install user services & ~/.local/bin/{of,of-hook,of-statusline} wrappers (Linux systemd)
of-rs services install \
  --project ~/acme/org \
  --org acme \
  --views-dir ~/of-v2/packages/of-views \
  --include-coord \
  --apply --reload

# Or start the supervisor directly (macOS / foreground):
of-rs up --project ~/acme/org --org acme --bind 127.0.0.1:7429
```

## Core CLI Commands

| Command | Purpose |
|---|---|
| `of-rs init` | Scaffold a new organization repository (`Benchfile`, `config/organization.lua`, `config/access.lua`, `security/rules.lua`, `Benchfile.lock`). |
| `of-rs bench add \| install \| check \| call` | Add local or pinned Git Bench packages, verify SHA-256 lock digests offline, and invoke pure-Lua package functions. |
| `of-rs up` | Run the supervisor: hook socket (`of-guard`), zero-secret Doors (`of-access`), and sealed web UI (`/ui`). |
| `of-rs services install` | Generate `listen.yaml`, systemd user units/timers, and native `~/.local/bin/{of,of-hook,of-statusline}` wrappers. |
| `of-rs spawn` / `of-rs resume-command` | Start or resume a position's session via pure-Lua harness adapters (`of-adapters`). |
| `of-rs door ...` | Call zero-secret exec, HTTP, or MCP doors exposed by the supervisor. |
| `of status` / `of ask` / `of asks` / `of send` / `of inbox` / `of who` | Native Rust agent coordination commands over the local coordination server. |

## Migrating from OF v1

1. Keep your v1 checkout pinned on the frozen `v1` branch (`v0.2.0`) while preparing the cutover.
2. Run the standalone, zero-dependency one-time data helper in dry-run first, then `--apply`:

```sh
python3 scripts/migrate-v1-data.py \
  --org acme \
  --v1-positions ~/acme/org/registry/positions.yaml \
  --out-org-lua ~/acme/org/config/organization.lua \
  --v1-db ~/.local/state/of/of.db \
  --out-jsonl ~/acme-v1-events.jsonl \
  --v2-db ~/.local/state/of/of-v2.db \
  --apply
```

3. Follow [`docs/migrate-v1-to-v2.md`](docs/migrate-v1-to-v2.md) to lock `Benchfile.lock`, configure `config/access.lua` Doors, and switch services to `of-rs`.

## Development & Verification

```sh
# Rust Purity Audit (must return 0 matches)
grep -rnEi --exclude-dir=target "of-access|of-guard|of-asks|of-adapters|of-standard|kubectl|grafana|github|claude|codex|herdr" of-host-rs/crates/

# Rust workspace tests
cd of-host-rs && cargo test --locked --workspace

# Core Lua package suite
OF_RS_BIN="$PWD/of-host-rs/target/release/of-rs" PACKAGES_DIR="$PWD/packages" \
  bash packages/of-org-topology/tests/run.sh
```
