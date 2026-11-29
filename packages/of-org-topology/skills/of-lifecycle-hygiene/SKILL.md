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

## 2. Close Bounded Projects Promptly
When a bounded project's `close_criteria` is satisfied:
1. Archive any durable operational runbook into the owning system's docs or Bench skill.
2. Mark the position `status = "finished"` (or `parked`) and close its pane (with owner sign-off where required).
3. Never leave a finished bugfix or migration lane sitting idle as a permanent resident pane.

## 3. Keep Briefs Under 2 KB; Move Procedures to Skills
A position's brief is injected on every turn. Store only mandate, systems/Doors, and active goals (`< 2 KB`). Move step-by-step runbooks and regulatory checklists into on-demand Bench skills (`skills/*/SKILL.md`).

## 4. Triage the Founder Queue
Owner attention is a finite resource. Whenever `lib.audit:audit` flags `founder_queue_drag` (`> 15` open asks or cards stale `> 7` days), batch related decisions with the conductor and withdraw obsolete cards instead of filing duplicate asks.
