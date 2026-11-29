---
name: of-lean-org
description: Operating doctrine and structural guardrails for keeping an Organic Framework v2 organization lean, high-throughput, and low-bureaucracy (full-vertical ownership, <2 KB briefs, 1-hop reporting, diagnose-first before HOLD, and parallel subagents instead of micro-positions). Use when auditing org efficiency, consolidating positions, trimming bloated briefs, or onboarding an agent.
---

# Lean Organization Operating Doctrine (`of-lean-org`)

An agent organization fails when coordination consumes more turns and context than technical work. Apply these five mechanical rules across `config/organization.lua`, `registry/briefs/`, `config/access.lua`, and daily agent turns:

## 1. Full-Vertical Ownership (10–15 Positions, Not 60 Micro-Roles)
- Give each active vertical **one owning engineer** with the code, read-only observability, and Door access needed to diagnose and prepare fixes end-to-end.
- **Never split one system into >4 permanent positions.** Use **parallel subagents** for independent components, PRs, or research hypotheses instead of spawning permanent peer positions.
- **Do not keep sporadic roles in permanent resident panes.** Roles needed weekly or monthly (compliance watchers, one-off audits, rare reviews) belong as on-demand checklists/skills or ephemeral subagents, not idle sessions consuming seats and stale context.

## 2. Brief Budget: Under 2 KB (`max_brief_bytes = 3072`)
- A position's `registry/briefs/<name>.md` is loaded into **every turn**. Keep it strictly under **2 KB** (hard warning above **3 KB**):
  - Mandate (2–4 lines: what you own, what you never do)
  - Systems, repos, and Doors
  - Current active goals / measures (1–3 bullets)
- **Move all procedural runbooks, postmortem lessons, and checklists into on-demand Bench skills (`skills/*/SKILL.md`) or repo docs** so models load them only when needed instead of paying a 10–20 KB bureaucratic tax on every turn.

## 3. One-Hop Reporting & Zero Status Broadcasts
- **Report to ONE owner only.** A doer reports results or blockers to its single owning coordinator — never CC-broadcast the same update to 3–4 managers (`structure_keeper`, `conductor`, `unit_owner`, peer coordinators) in one turn.
- **Use `of send --fyi`** whenever the receiver does not need to take an action right now (inbox-only, zero forced LLM turn).
- **Keep the structure keeper (`<org>_org`) out of operational loops.** It handles registry diffs, Doors, and org design — not day-to-day incident relays.

## 4. Diagnose-First Before `HOLD`
- Safety gates (`STOP`, `HOLD`, no unauthorized prod writes) are sacred — **never bypass them**.
- However, when a **read-only** check fails (e.g., an empty Prometheus metric, a missing script, a 404 endpoint), **do not immediately broadcast `FAIL/HOLD` and go `waiting`**. Use your read-only tools first (list available metrics/labels, inspect logs, read the repo/runbook) and bring back either the verified root cause + PR/fix or a crisp, self-contained `of ask` card.

## 5. Measure Continuously with `of-diagnose`
Run `of-rs bench call --project <org> of-diagnose lib.org_health audit '[...]'` periodically and act whenever it flags:
- `brief_bloat` (>3 KB),
- `position_sprawl` (>20 active positions),
- `system_fragmentation` (>4 active positions on one system),
- `dormant_panes` (>=50% of live panes with <=1 turn in 7 days), or
- `broadcast_fanout` / `coordinator_overhead` (>1.5 outbound messages/turn or >50% of messages from coordinator roles).
