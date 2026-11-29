---
name: of-org-topology
description: Unified Organic Framework v2 organizational topology methodology combining the 3 Realms (value, ops, admin), 4 Execution Cadences (resident, scheduled, on_demand, external_builder), 3 Inter-Realm Contracts (gap_brief, delivery_packet, decision_card), ISO 15288 system grain, RFC 0007 ownership cells, and quantitative DSM working-set J(P) sizing. Use when designing, auditing, or restructuring an organization's agent topology.
---

# Organic Framework Organization Topology (`of-org-topology`)

An agent organization fails at **both extremes**:
- **Over-fragmentation** creates zombie resident panes, dense co-change communication tax, and coordinator middle-man loops.
- **Over-compression** blows past effective LLM context ($B_{\text{eff}}$), wipes tacit domain mastery via compaction, and mixes incompatible Doors or self-grading cells.

Apply these five structural rules together when designing or evolving `config/organization.lua` and `config/topology.lua`:

## 1. Classify Every Position by Realm and Execution Cadence
| Realm | Purpose & Rhythm | Default Cadence |
|---|---|---|
| **`value`** | Alpha, architecture, product, hypotheses (bursty) | `resident` (for continuous research/sensing) or **`external_builder`** (for human-steered interactive builds via GitHub PRs) |
| **`ops`** | 24/7 uptime, deploys, infra, DBs, security watch | `resident` (one durable system agent per independent production system) |
| **`admin`** | Entity, legal, tax, books, compliance, structure | **`scheduled` or `on_demand`** (only conductor / structure keeper stay resident; sporadic watchers become checklists + calendar triggers) |

### First-Class `external_builder` Contract
When a human engineer or interactive external studio owns heavy builds:
- Declare `cadence = "external_builder"`, `boundary = "github_pr"`, and an active **`ops_counterpart`**.
- Never assign a resident pane or production-write Doors to an `external_builder`.
- Isolate bursty `value` loops in their own `quota_pool` so they never starve 24/7 `ops` seats.

## 2. Size Positions Mathematically with the DSM $J(P)$ Objective
Never guess headcount or impose blind flat caps. Measure actual 14-day active working-set tokens ($w_i$), 60-day git co-change edges ($A_{ij}$), runtime message handoffs ($M_{ij}$), and Door/cell boundaries, then run `of-rs bench call ... of-org-topology lib.dsm optimize`:

$$J(P) = \text{Overload}(C) + \text{CommCut}(P) + \text{Boundary}(P) + \text{SeatTax}(P)$$

- **Never merge** two systems whose combined hot working set exceeds $B_{\text{eff}}$ or that hold incompatible high-blast-radius Doors / self-grading RFC 0007 cells (`build` vs. `operate`, `build` vs. `account`, `build` vs. `secure`).
- **Always merge** micro-positions slicing through a single dense co-change clique — replace them with **one decider + parallel worktree subagents** (RFC 0005).
- **Preserve warm holders:** do not wipe accumulated session context unless a session cannot continue.

## 3. Respect System Grain & RFC 0007 Ownership Cells
- **One system, one system agent** (ISO 15288): a system earns its own durable keeper when it has its own release cycle, production state, or owner.
- **One decider per cell** (`system × method`): multiple positions may contribute as doers, at most one decides.
- **1-hop escalation, direct peer work:** set a single `escalates_to` for accountability (never put the structure keeper `<org>_org` in operational escalation chains), while technical handoffs go directly to the owning cell decider.

## 4. Enforce the 3 Inter-Realm Boundary Artifacts
Validate cross-realm handoffs with `lib.handoff:check_packet`:
1. **`gap_brief`** (`ops` / measurement → `value` / `external_builder`): `impact`, `evidence`, `acceptance_bar`.
2. **`delivery_packet`** (`value` / `external_builder` → `ops`): `pr`, `proof`, `apply_order`, `verify_command`, `rollback`, plus `prereqs` if needed.
3. **`decision_card`** (any → human owner via `of-asks`): `decision`, `why_now`, `options`.

## 5. Run Continuous Validation & Queue Audits
- `lib.validate:validate` at diff/proposal time (`enforce = false` warns by default; set `enforce = true` to gate).
- `lib.audit:audit` on live snapshots to catch `cadence_mismatch`, `orphan_work`, `founder_queue_drag`, `quota_pool_contention`, `missing_delivery_packet`, and `unclosed_bounded_project`.
