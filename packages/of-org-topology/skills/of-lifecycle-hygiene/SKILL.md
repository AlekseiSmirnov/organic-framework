---
name: of-lifecycle-hygiene
description: Operational hygiene for managing position lifetime classes (durable, bounded, ephemeral) and execution cadences (resident, scheduled, on_demand, external_builder) in Organic Framework v2. Use when spawning a new project pane, closing finished work, auditing dormant panes, or converting periodic watchers into on-demand checklists.
---

# Position Lifecycle Hygiene (`of-lifecycle-hygiene`)

Most organizational sprawl comes from treating **bounded projects** and **periodic checklists** as **durable resident panes**. Apply these four lifecycle rules:

## 1. Classify Before Spawning
Before creating any position in `config/organization.lua` / `config/topology.lua`, declare both its **lifetime** and **cadence**:
- **`durable` + `resident`**: Long-lived system/process keepers, unit owners, and active loop deciders whose working set changes daily.
- **`bounded` + `resident`**: Structured project, migration, or chain launch with an explicit **`close_criteria`**. Retires automatically when `close_criteria` is met.
- **`durable` + `scheduled` / `on_demand`**: Periodic compliance, tax, licensing, audit, or quarterly reporting roles. Live as versioned Bench skills + calendar triggers, executed via ephemeral subagents — **zero idle resident pane**.
- **`durable` / `bounded` + `external_builder`**: Workstreams driven by a human or external interactive studio via `github_pr` with an active **`ops_counterpart`**.
- **`ephemeral` (subagent)**: Parallel hypotheses, PR modules, fresh-context reviews, or read-only research inside a position's mandate. Never needs a registry position.

## 2. Mandatory Reorg / Park Handover Protocol (Zero Orphaned Cards)
Never park, retire, or close any position while it still owns open `of asks` cards, active `works`, or unread inbox items. Before closing a pane or applying a consolidation diff:
1. **Audit open cards:** list all open `of asks` owned by the retiring position.
2. **Reassign or withdraw every card:** run `of asks reassign --from-position <old> --to <active_successor> "reorg handover"` (emits append-only `of.ask_reassigned` events preserving card IDs and history) — or withdraw obsolete cards explicitly.
3. **Wire aliases:** add `<old>` to the active successor's `aliases` in `config/organization.lua` so any in-flight relay or reply resolves to the live keeper.
4. **Archive runbooks & close:** move durable operational procedures into repo docs or Bench skills, mark `status = "parked"`/`"finished"`, close the pane (with owner sign-off where required), and verify `orphan_ask == 0` and `orphan_work == 0` via `of-org-topology lib.audit audit`.

## 3. Keep Briefs Under 2 KB; Move Procedures to Skills
A position's brief is injected on every turn. Store only mandate, systems/Doors, and active goals (`< 2 KB`). Move step-by-step runbooks and regulatory checklists into on-demand Bench skills (`skills/*/SKILL.md`).

## 4. Triage the Founder Queue
Owner attention is a finite resource. Whenever `lib.audit:audit` flags `founder_queue_drag` (`> 15` open asks or cards stale `> 7` days), batch related decisions with the conductor and withdraw obsolete cards instead of filing duplicate asks.
