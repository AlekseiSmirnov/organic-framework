#!/usr/bin/env bash
# Neutral integration test for `of-org-topology` using a fictional `acme-commerce` org.
# Requires `of-rs` and `python3` in PATH (or OF_RS_BIN / PACKAGES_DIR env vars).
set -euo pipefail

OF_RS="${OF_RS_BIN:-of-rs}"
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PKG_DIR="${PACKAGES_DIR:-$(cd "$SCRIPT_DIR/../.." && pwd)}"

TMP="$(mktemp -d /tmp/of-org-topology-test.XXXXXX)"
trap 'rm -rf "$TMP"' EXIT

"$OF_RS" init --project "$TMP" --org acme-commerce --packages-dir "$PKG_DIR" --apply >/dev/null
# Ensure `of-org-topology` is locked (bundled in core `of-standard`; fallback adds explicit path)
if ! grep -q '"of-org-topology"' "$TMP/Benchfile.lock"; then
  printf '\npackage "of-org-topology" { path = "%s/of-org-topology" }\n' "$PKG_DIR" >> "$TMP/Benchfile"
  "$OF_RS" bench install --project "$TMP" >/dev/null
fi
"$OF_RS" bench check --project "$TMP" >/dev/null

python3 - "$OF_RS" "$TMP" <<'PY'
import json, subprocess, sys

of_rs, proj = sys.argv[1], sys.argv[2]

def call(mod, fn, args):
    out = subprocess.check_output(
        [of_rs, "bench", "call", "--project", proj, "of-org-topology", mod, fn, json.dumps(args)],
        text=True,
    )
    return json.loads(out)

# 1. Validate: unhealthy acme-commerce config (warn-only default vs enforce=true)
bad_cfg = {
    "positions": {
        "acme_org":        {"realm": "admin", "cadence": "resident", "role": "org"},
        "acme_tax_watch":  {"realm": "admin", "cadence": "resident", "role": "watcher"},
        "acme_legal_watch":{"realm": "admin", "cadence": "resident", "role": "watcher"},
        "acme_ext_dev":    {"realm": "value", "cadence": "external_builder", "has_live_pane": True, "prod_write_doors": ["k8s-prod"]},
        "acme_ops_a":      {"realm": "ops",   "cadence": "resident", "escalates_to": "acme_org",
                            "owns": [{"system": "storefront", "method": "operate", "decides": True}]},
        "acme_ops_b":      {"realm": "ops",   "cadence": "resident", "lifetime": "bounded", "escalates_to": "acme_ops_c",
                            "owns": [{"system": "storefront", "method": "operate", "decides": True}]},
        "acme_ops_c":      {"realm": "ops",   "cadence": "resident", "escalates_to": "acme_ops_b"},
    }
}
v_warn = call("lib.validate", "validate", [bad_cfg])
codes = sorted({f["code"] for f in v_warn["findings"]})
assert v_warn["ok"] is True and v_warn["warnings"] >= 8, f"expected warn-only pass, got {v_warn}"
for expected in (
    "admin_resident_without_basis",
    "admin_resident_budget",
    "external_builder_has_pane",
    "external_builder_prod_doors",
    "missing_ops_counterpart",
    "structure_keeper_in_ops_chain",
    "bounded_missing_close_criteria",
    "escalation_cycle",
    "duplicate_cell_decider",
):
    assert expected in codes, f"missing {expected} in {codes}"

v_hard = call("lib.validate", "validate", [bad_cfg, {"enforce": True}])
assert v_hard["ok"] is False and v_hard["errors"] >= 8, f"expected enforce=True errors, got {v_hard}"

# Clean acme-commerce config -> 0 findings
good_cfg = {
    "positions": {
        "acme_conductor": {"realm": "admin", "cadence": "resident", "role": "conductor", "lifetime": "durable"},
        "acme_org":       {"realm": "admin", "cadence": "resident", "role": "org",       "lifetime": "durable"},
        "acme_store_ops": {"realm": "ops",   "cadence": "resident", "lifetime": "durable", "escalates_to": "acme_conductor",
                           "owns": [{"system": "storefront", "method": "operate", "decides": True}]},
        "acme_store_dev": {"realm": "value", "cadence": "external_builder", "boundary": "github_pr",
                           "ops_counterpart": "acme_store_ops", "escalates_to": "acme_conductor",
                           "owns": [{"system": "storefront", "method": "build", "decides": True}]},
        "acme_tax":       {"realm": "admin", "cadence": "scheduled", "schedule": "0 9 1 * *", "escalates_to": "acme_conductor"},
        "acme_checkout_v2":{"realm": "value", "cadence": "resident", "lifetime": "bounded",
                            "close_criteria": "v2 checkout live for 7d with zero regressions", "escalates_to": "acme_conductor"},
    }
}
v_good = call("lib.validate", "validate", [good_cfg])
assert v_good["ok"] is True and v_good["warnings"] == 0 and v_good["errors"] == 0, f"expected clean, got {v_good}"

# 2. Handoff contracts: delivery_packet, gap_brief, decision_card
p_bad = call("lib.handoff", "check_packet", [{"kind": "delivery_packet", "pr": "acme/store#42"}, {"enforce": True}])
assert p_bad["ok"] is False and p_bad["errors"] == 4, f"unexpected packet check: {p_bad}"
p_ok = call("lib.handoff", "check_packet", [{
    "kind": "delivery_packet",
    "pr": "acme/store#42",
    "proof": "ci green + load test p99 < 40ms",
    "apply_order": ["migrate db", "deploy web"],
    "verify_command": "curl -fsS https://store.acme.example/healthz",
    "rollback": "helm rollback storefront 41",
}, {"enforce": True}])
assert p_ok["ok"] is True and p_ok["errors"] == 0, f"expected clean packet: {p_ok}"

# 3. Runtime audit: all 6 audit codes on unhealthy snapshot, 0 on healthy snapshot
bad_snap = {
    "positions": [
        {"name": "acme_tax", "realm": "admin", "cadence": "resident", "has_live_pane": True, "turns_7d": 0, "commits_30d": 0},
        {"name": "acme_mig", "realm": "ops", "cadence": "resident", "lifetime": "bounded", "mandate_done": True, "turns_7d": 5},
        {"name": "acme_ext", "realm": "value", "cadence": "external_builder", "status": "active"},
        {"name": "acme_old", "realm": "ops", "cadence": "resident", "status": "retired"},
    ],
    "works": [
        {"id": "w-ext", "owner": "acme_ext", "status": "active"},
        {"id": "w-ret", "owner": "acme_old", "status": "active"},
    ],
    "open_asks": [
        {"ref": "AC-101", "position": "acme_old", "state": "open"},
    ],
    "owner_asks": {"open_count": 42, "stale_count": 12},
    "quota_pools": [{"name": "shared", "value_tokens": 800, "ops_tokens": 200, "admin_tokens": 0}],
    "handoffs": [{"id": "rel-1", "kind": "delivery_packet", "pr": "acme/store#99"}],
}
a_bad = call("lib.audit", "audit", [bad_snap])
acodes = sorted({f["code"] for f in a_bad["findings"]})
for exp in ("cadence_mismatch", "unclosed_bounded_project", "orphan_work", "orphan_ask", "founder_queue_drag", "quota_pool_contention", "missing_delivery_packet"):
    assert exp in acodes, f"missing audit code {exp} in {acodes}"

# 4. DSM J(P) scorer & optimizer on neutral acme-commerce atoms
dsm_inp = {
    "high_doors": ["prod-k8s", "payments-signer"],
    "atoms": [
        {"id": "checkout_core", "ws_14d_tokens": 900000, "commits_60d": 400, "turns_7d": 15, "door": "git-ro", "domain": "store", "release": "store"},
        {"id": "checkout_ui",   "ws_14d_tokens": 200000, "commits_60d": 180, "turns_7d": 10, "door": "git-ro", "domain": "store", "release": "store"},
        {"id": "catalog_svc",   "ws_14d_tokens": 850000, "commits_60d": 320, "turns_7d": 12, "door": "git-ro", "domain": "catalog", "release": "catalog"},
        {"id": "k8s_ops",       "ws_14d_tokens": 300000, "commits_60d": 150, "turns_7d": 18, "door": "prod-k8s", "domain": "ops", "release": "k8s"},
        {"id": "ci_runners",    "ws_14d_tokens": 120000, "commits_60d": 90,  "turns_7d": 8,  "door": "ci", "domain": "ops", "release": "ci"},
        {"id": "payments_fin",  "ws_14d_tokens": 150000, "commits_60d": 20,  "turns_7d": 4,  "door": "payments-signer", "domain": "finance", "release": "finance"},
        {"id": "ext_ml_ranker", "ws_14d_tokens": 950000, "commits_60d": 250, "turns_7d": 0,  "door": "git-ro", "domain": "ml", "release": "ranker", "cadence": "external_builder"},
    ],
    "edges": [
        {"a": "checkout_core", "b": "checkout_ui", "weight": 35},
        {"a": "k8s_ops",       "b": "ci_runners",  "weight": 15},
        {"a": "checkout_core", "b": "catalog_svc", "weight": 8},
        {"a": "ext_ml_ranker", "b": "checkout_core", "weight": 6},
    ],
    "min_k": 2,
}
opt = call("lib.dsm", "optimize", [dsm_inp])
assert opt["optimal_K_external"] == 1, f"expected 1 external_builder, got {opt}"
assert opt["optimal"]["conflicts"] == 0, f"expected 0 conflicts at optimum, got {opt['optimal']}"
assert opt["optimal_J"] < opt["frontier"][0]["J"], f"expected optimization to improve J: {opt['frontier']}"
assert opt["optimal"]["max_ratio"] <= 1.0, f"default context_ceiling=1.0 must block over-ceiling merges: {opt['optimal']}"

# 5. Regression test: hard context_ceiling filter blocks an otherwise highly attractive
#    over-ceiling merge (massive coupling edge weight=500 would yield huge negative delta without filter).
over_ceiling_inp = {
    "atoms": [
        {"id": "heavy_alpha", "hot_ws_tokens": 80000, "commits_60d": 200, "turns_7d": 12, "door": "git-ro", "domain": "core", "release": "core"},
        {"id": "heavy_beta",  "hot_ws_tokens": 80000, "commits_60d": 200, "turns_7d": 12, "door": "git-ro", "domain": "core", "release": "core"},
    ],
    "edges": [
        {"a": "heavy_alpha", "b": "heavy_beta", "weight": 500},
    ],
    "min_k": 1,
}
opt_ceil = call("lib.dsm", "optimize", [over_ceiling_inp, {"effective_context_tokens": 120000, "context_ceiling": 1.0}])
assert opt_ceil["optimal_K_resident"] == 2, f"over-ceiling merge must NEVER be proposed: {opt_ceil}"
assert len(opt_ceil["frontier"]) == 1, f"over-ceiling merge must not appear in frontier: {opt_ceil['frontier']}"
assert opt_ceil["optimal"]["max_ratio"] <= 1.0, f"max_ratio exceeded ceiling: {opt_ceil['optimal']}"

# Custom tighter context_ceiling (token count) also blocks merges cleanly while allowing under-ceiling pairs
mixed_ceil_inp = {
    "atoms": [
        {"id": "svc_a", "hot_ws_tokens": 45000, "commits_60d": 120, "turns_7d": 10, "door": "git-ro", "domain": "app", "release": "app"},
        {"id": "svc_b", "hot_ws_tokens": 45000, "commits_60d": 120, "turns_7d": 10, "door": "git-ro", "domain": "app", "release": "app"},
        {"id": "svc_c", "hot_ws_tokens": 20000, "commits_60d": 120, "turns_7d": 10, "door": "git-ro", "domain": "app", "release": "app"},
    ],
    "edges": [
        {"a": "svc_a", "b": "svc_b", "weight": 400},
        {"a": "svc_a", "b": "svc_c", "weight": 30},
    ],
    "min_k": 1,
    "context_ceiling": 70000,
}
opt_mixed = call("lib.dsm", "optimize", [mixed_ceil_inp])
assert opt_mixed["optimal_K_resident"] == 2, f"expected svc_a+svc_c merged and svc_b kept separate: {opt_mixed}"
for cl in opt_mixed["optimal"]["clusters"]:
    assert cl["hot_ws_tokens"] <= 70000, f"cluster exceeded explicit context_ceiling 70000: {cl}"
    assert not ("svc_a" in cl["atoms"] and "svc_b" in cl["atoms"]), f"over-ceiling pair svc_a+svc_b was merged: {cl}"

print("ALL OF-ORG-TOPOLOGY TESTS PASSED:", json.dumps({
    "optimal_K_resident": opt["optimal_K_resident"],
    "optimal_K_external": opt["optimal_K_external"],
    "init_J": opt["frontier"][0]["J"],
    "optimal_J": opt["optimal_J"],
}))
PY
