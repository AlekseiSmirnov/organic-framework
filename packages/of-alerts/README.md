# `of-alerts`

Optional pure-Lua Bench companion package for Organic Framework v2 that normalizes external monitoring, CI, security, and chat alerts, suppresses noise (coalescing, flap dampening, storm breaking), routes strictly to active positions, enforces bounded autonomy tiers with hard safety breakers, and folds append-only alert events into views and SLA breach checks.

All alert domain logic lives in pure Lua inside `packages/of-alerts/` with zero changes to the Rust kernel (`of-host-rs`).

## Package Layout

- `Benchfile.spec` / `main.lua` — optional package manifest (`0.1.0`), settings, command bindings, and `of-alerts` skill export.
- `records/events.lua` — canonical append-only events:
  - `of.signal_received` (always `authority = "untrusted_signal"`)
  - `of.alert_opened`
  - `of.alert_deduped`
  - `of.alert_routed`
  - `of.alert_action` (`triage`, `auto_remediate`, `verified`, `escalated_to_ask`, `false_positive`, `suppressed`)
  - `of.alert_resolved`
- `lib/normalize.lua` — pure-Lua normalizers for `alertmanager`, `grafana`, `airflow`, `wazuh`, `ci`, `slack`, and `generic`, deterministic `fingerprint(signal)` (strips volatile pod/ReplicaSet/Job suffixes, timestamps, UUIDs, and hex IDs), and `sanitize_text(text, max_bytes)` (strips ANSI/control chars, neutralizes file-mention syntax, and truncates oversize payloads).
- `lib/dedup.lua` — `evaluate(state, signal, opts)` implementing coalesce (`coalesce_window_s`), flap dampener (`flap_threshold`, `flap_window_s`), storm breaker (`storm_threshold`, `storm_window_s`, `storm_owner`), and auto-resolve.
- `lib/route.lua` — `route(signal, cfg)` priority matcher with active-position verification and `validate_config(cfg)` pre-apply validator (rejects retired/unknown targets, unbounded Tier 2 rules, and custody/money Tier 2 rules).
- `lib/policy.lua` — `evaluate(signal, route_result, opts)` enforcing Tier 0 (`observe_only`), Tier 1 (`auto_triage`), and Tier 2 (`auto_remediate`) with automatic downgrade to Tier 1 + `escalate_to_ask = true`, plus `build_envelope(alert, route_result, policy_result)` framing untrusted payloads safely for `of send`.
- `lib/fold.lua` — pure-Lua event fold `project(events, opts)` and `check_sla(projected, now_epoch)`.
- `skills/of-alerts/SKILL.md` — keeper operational doctrine.
- `tests/run.sh` — neutral `acme-commerce` integration test executed via `of-rs bench call`.

## Example Organization Config (`config/alerts.lua`)

```lua
return {
  default_owner         = "acme_obs",
  storm_owner           = "acme_obs",
  default_tier          = 1,
  max_auto_attempts     = 2,
  default_sla_unacked_s = 1800,
  active_positions      = { "acme_k8s", "acme_data", "acme_obs", "acme_sec", "acme_bot" },
  rules = {
    {
      id                = "k8s-crashloop",
      priority          = 10,
      source            = "alertmanager",
      labels            = { namespace = "storefront", alertname = "CrashLoopBackOff" },
      owner             = "acme_k8s",
      tier              = 2,
      runbook           = "runbooks/k8s-rollout-restart.md",
      allowed_actions   = { "rollout_restart_deployment" },
      verify_probe      = "kubectl -n storefront get deploy checkout-api -o jsonpath='{.status.readyReplicas}'",
      max_auto_attempts = 2,
      sla_unacked_s     = 900,
    },
    {
      id       = "airflow-etl",
      priority = 20,
      source   = "airflow",
      owner    = "acme_data",
      tier     = 1,
    },
    {
      id       = "wazuh-security",
      priority = 30,
      source   = "wazuh",
      owner    = "acme_sec",
      tier     = 1,
    },
    {
      id       = "slack-catchall",
      priority = 90,
      source   = "slack",
      channel  = "ops-alerts",
      owner    = "acme_obs",
      tier     = 1,
    },
  },
}
```

## Running Tests

Run via `of-rs` (on the designated test host):

```bash
OF_RS_BIN=of-rs PACKAGES_DIR=/path/to/packages \
  bash packages/of-alerts/tests/run.sh
```
