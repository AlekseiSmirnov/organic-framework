# Position registry

Status: **v0**, 2026-11-05. Schema agreed between `of_architect` and `of_platform`. Concepts: [`ontology.md`](ontology.md) and [`ontology-a-core.md`](ontology-a-core.md) (position, holder, mandate). Naming: [`systems.md`](systems.md).

The framework defines the schema. Every organization that uses Organic Framework keeps its own instance in its own repository, at `registry/positions.yaml`. This repository holds no organization's registry.

## Where registries live

- One repository per organization (an app of Organic Framework), with its registry at `registry/positions.yaml` and its briefs at `registry/briefs/<name>.md`.
- Each machine lists the organizations it takes part in at `~/.config/of/orgs.yaml`:

  ```yaml
  desk: desk                      # the desk workspace, laid out by `of desk`
  orgs:
    - name: organic-framework-build
      path: ~/organic-framework-build
      workspace: organic-framework  # the herdr workspace label of this organization
      database: of_build            # its own database in the trace store (docs/storage.md)
      paths: [~/organic-framework, ~/organic-framework-build]  # sessions working here belong to it
    - name: acme
      path: ~/acme/org
      workspace: acme
      short: ac                     # optional: the prefix of unit workspaces (ac·shop); default: workspace
      database: of_acme
      paths: [~/acme]
      hold: true                    # optional: `of apply` leaves this organization's panes alone (`of org set acme hold on|off`)
      drain_from: local             # optional, after a cutover to the organization's own server: local | <url> | [list]
      server_access: ~/.config/acme/of-server/access.json  # optional: the machine's Cloudflare Access service token
      branches: {storefront: develop}  # optional: a repository's default branch, when OF cannot tell it
      agents: {model: opus, effort: xhigh}  # optional: what OF starts the organization's sessions on
      work_clone: ~/work/acme-org   # optional, Linux: a clone its sessions may write (`of org set acme work_clone …`)
      work_root: ~/work             # optional: each position starts in ~/work/<position>, its clones below (`of org set acme work_root …`)
  ```

- `work_root` (2026-11-22, `of_platform`; `of_architect`'s ruling, message `01a20513-20d2`; hand-over `4c70deab`): a folder holding one folder per position. With it, `of spawn` starts a position in `<work_root>/<position>`, and refuses when that folder is not made yet; with none, today's rule holds (the first repository of the position's system under the organization's paths). The position's folder is no git repository: its clones lie directly below it, each with `.git/commondir` holding `.` (a spawn above a clone without it is refused). On Linux the session's sandbox, and the file tools' Edit denies, keep closed at the folder's top `.git`, `HEAD`, `config`, `objects`, `refs`, `commondir`, `packed-refs`, `info`, `hooks`, `.claude`, `.mcp.json`, `CLAUDE.md`, `CLAUDE.local.md` and `AGENTS.md`, and in each clone to its git control files, `.claude` and `.mcp.json`. Before the session starts or resumes, `of spawn` and `of resume-command` write the folder's `CLAUDE.md` with a copy of the `AGENTS.md` of each ready clone below it whose name is one of the organization's repositories (its orgs.yaml checkouts and its systems' `repos`), taken at that start, never an import, its `@` signs made inert, since Claude Code loads instructions at the start only from the start folder and above. A session can still edit a clone's `AGENTS.md`, as in any checkout it works in; the next start copies that text. The organization's rules file goes into the work_root itself, which no session writes, and one left in a position's folder by an earlier start is removed. No reader outside the sandbox takes a folder under a work_root, and `of capacity move` derives the folder the same way. The owner makes a position's folder with `of org folder <org> <position> --clone <repository> [--clone …]`: the folder, a clone of each repository below it under its name, and each clone's `.git/commondir` holding `.`; a clone already there is kept and readied. Then the owner trusts the folder once on the default account. The owner's alone (`of org set <org> work_root <folder>|none`, G33), refused for the root folder, a git repository, a bare one or a folder inside one, a folder a session's sandbox writes, another organization's work_root, and the same folders as a work clone. The registry never names it.
- `work_clone` (2026-11-22, `of_platform`; card OF-265, hand-over `ab9ed07b`): a clone of the organization's repository that its own sessions may write from their sandbox on Linux, while the copy its services and the registry run from (`path`) stays denied to them; its git control files, `.claude` and `.mcp.json` are denied, its `.git/commondir` must exist holding `.` (`of org set` writes it; `of org show` says when a clone is not writable), and `of diff check|propose|apply` read and write the registry there, only inside a session's sandbox (`SANDBOX_RUNTIME=1`) (who may approve a diff is still read from `path`). The owner's alone (`of org set <org> work_clone <folder>|none`, G31, G33), refused for a folder that is, holds or lies in any organization's path or checkout, OF's own checkout, configuration, state or log folder, an account's folder, the SSH folder, the user's service units, or the home, or one that lies beside one of the organization's checkout roots (where OF looks for its repositories); `of spawn`'s work folder and the document paths never pick a named clone; the copy of every organization that names a clone stays denied, its clone refused or not. The registry never names it: it follows agents' pushes.

- `branches` (2026-11-11, `of_platform`; the founder: `of import git` read only `main`): `of import git` reads each checkout's default branch. It takes the branch named here for the repository (by its folder name or path), else the remote's default (`origin/HEAD`), else the one of `main`, `master`, `trunk` and `develop` that exists. When none resolves, or several exist with no `origin/HEAD`, it says so for that repository and reads nothing from it. `origin/HEAD` is set when a repository is cloned and does not follow a later change of the remote's default; `git remote set-head origin -a` refreshes it, or name the branch here.

- `agents` (2026-11-11, `of_onboarding` and `of_platform`; organic-framework 42d9f80, 69e34a8): the model and effort of the sessions OF starts for the organization. `of init` writes it, Opus at effort `xhigh` unless `--model` or `--effort` names another (the founder, 2026-11-11 17:33Z: "have of set opus xhigh at setup"). `of spawn` starts on it unless the command names another; `of resume-command` keeps the model and effort the session ran on, and falls back to these only when OF cannot tell them. `model` is a Claude Code model name or alias; `effort` is one of `low`, `medium`, `high`, `xhigh`, `max`. With no `agents:`, a session starts on the account's own default.

- `drain_from` (2026-11-11, `of_server`, organic-framework 8d4ec61): after an organization's `server:` points at its own server, the relay still presents its holders to the old server named here and delivers the messages queued there, so none are stranded. `of inbox --mine` reads the old server too, so an `--fyi` message still queued there, which the relay never types in, is read and taken (2026-11-12). Remove it by hand once the old queue is empty. It replaces a re-posting script, which would have needed the new server to accept messages on behalf of their senders ([`server-several-machines.md`](server-several-machines.md) §4.6).

- `server_access` (2026-11-12, `of_server`; announced to `of_architect`, msg `01a1cfa4`): when the organization's of-server sits behind Cloudflare Access, the path of a JSON file `{client_id, client_secret}` holding this machine's service token. `of_client` sends it as `CF-Access-Client-Id` and `CF-Access-Client-Secret` on every request, only over `https://` and only to the organization's `server:` and `drain_from:` URLs. A redirect is refused, never followed, so neither header nor the Bearer token reaches another host. Known limit: orgs.yaml decides which hosts get the token, and agents can write it; the guard does not protect it yet. One token per machine: the Access policy names each machine's token, so revoking one machine leaves the others working. The catalogue's keeper of that credential rotates it, before Cloudflare's expiry: a new token goes into the same file. Keep the file under the organization's credential root and name it in its catalogue with no position listing it, so the guard keeps agents out of it (docs/guard.md G14). The `of` commands agents run (`of send`, `of inbox --mine`, `of ship`) still reach the server: `of_client` reads the file inside the `of` process, and no tool of the agent reads it. A missing, unreadable or broken file, or one another user can read, stops every request to that server with an error that names the file and the reason, never a value, for example: "the Cloudflare Access token file <path> must be this user's, mode 600 (it is 0o640): chmod 600 it". Make it as a task that makes a secret says: in a plain terminal, `umask 077; read -rs ID; read -rs SECRET; printf '{"client_id":"%s","client_secret":"%s"}' "$ID" "$SECRET" > <file>`.

- The `of` CLI reads every listed registry. A canonical name and every alias must be unique across all of them.

## Where the name shows in herdr

`of apply` puts a position's canonical name in four places on its live holder:

1. the herdr **agent name** (`herdr agent rename`), the address for `herdr agent focus` and `prompt`;
2. the **pane label** `■ <name> ■` (`herdr pane rename`), shown on the pane border. `of go` strips the markers;
3. the **tab label**, set to the role, when the tab holds that one agent and is not on the desk;
4. the pane **tokens** `system`, `role`, `summary` (`herdr pane report-metadata`, source `of:registry`).

**Units.** When an organization's registry has `units:` (below), its positions are laid out by unit: one workspace per unit, labelled `<short>·<unit>` (for example `ac·shop`), with one tab per system, labelled by the system id, and the system's positions as panes in splits. At most `max_per_tab` (4) panes go in one tab, in a balanced layout (1 full; 2 side by side; 3 one left and two right, or three columns; 4 an even 2×2 grid); more agents of a system go to `<system>·2`, `<system>·3` and so on, blocked and working agents first and parked ones last. A system's keeper (`systems.<id>.keeper`, its single writer) is pinned to the first slot (top left) of the system's first tab; when that tab is full, a parked or finished agent (else the last-ranked one) gives up its place and moves to the overflow. Other placement is sticky: an agent stays in its tab when its state changes, so `of apply` re-lays out a tab only when its set of agents or its shape is wrong. It moves panes, never restarts agents; names and labels stay. Settings: `~/.config/of/layout.yaml` (`max_per_tab`, `three: left+2 | columns`). The desk router sends an evicted unit agent back the same way. Positions whose system is in no unit stay in the organization's workspace as below, each in a tab labelled by its role (`of spawn` opens a new one there). A tab that holds more than `max_per_tab` of them, with no unit, not on the desk and not a pinned view, keeps its first agent, and `of apply` moves each other one, running, to a new tab of its role; a smaller group stays as it is (2026-11-23: nine agents had landed in one tab on the agent host, the founder, prompt `01a20537-b8c3`).

**Workspaces are organizations, plus the desk.** A workspace whose agents all belong to one organization is labelled with that organization's `workspace` from `orgs.yaml`, else its registry's `label:` (Labels in herdr, below). The desk workspace holds agents of several organizations; `of desk` lays it out, and `of apply` never relabels it.

## File shape

```yaml
tenant: <owner of the tenant>
organization: <organization id>
positions:
  - name: of_platform
    system: organic-framework
    role: platform
    kind: project
    owner: founder
    summary: "step 0 + of CLI v0"
    status: active
    mandate: registry/briefs/of_platform.md
    holder:
      runtime: claude-code
      session: 4f9c2a10-5b3e-4d8a-9c71-2e6f0b8d1a35
      workplace: herdr local, workspace organic-framework, tab platform
    aliases: []
```

**A hash after a space ends an unquoted value** (2026-11-08, from a user organization: `RFC #2338.` in a plain value was read as a comment and the file still parsed). Quote a value that cites a PR or an issue number (`contribution: "Refunds work, RFC #2338."`), and put two spaces before the hash of a comment (`status: active  # parked until 11-13`). `of registry check` reports one space before the hash and a word after it as a problem (the value is cut), and one space with a space after it as a warning. It reads the parser's own end of each value, so a quoted value or a hash inside a word (`C#`) is never reported.

## Fields

| Field | Required | Meaning |
|---|---|---|
| `name` | yes | Canonical name `<system>_<role>` (a project: `<system>_<task>`), matching `[a-z][a-z0-9_-]{0,31}`. Unique across all registries on the machine. Holders change; the name stays. |
| `system` | yes | The system the position answers for or works on. Set as the herdr pane token `system`. |
| `role` | yes | Set as the herdr pane token `role`; the tab label when the tab holds one agent. |
| `kind` | yes | owner, keeper, project, analyst or coordinator ([`ontology.md`](ontology.md), position kinds). |
| `owner` | yes | The accountable owner: who may create, park or close the position (a structure decision, acc-v0 row 9). In a delegated unit it stays the organization's owner (for example `founder`); the position reports day to day to the unit's current owner, derived from `units.<unit>.owner`, so a delegation and its reversal never rewrite the positions (2026-11-08). |
| `summary` | no | One line of at most 40 characters: the current mandate in short. The herdr pane token `summary` and a column in `of who`. |
| `status` | no | `active`, `parked` or `finished`: the state of the position's mandate ([`ontology-a-core.md`](ontology-a-core.md): active, parked, done; finished = done). A plain string. `of who` lists parked and finished positions last. Waiting is not parked: a position waiting on an answer stays `active` and declares `of status waiting --on founder|<position>`; `parked` means its mandate is paused on purpose, and only whoever parked it resumes it. `of send` refuses a message to a finished position, or to a parked one with no holder, and names its organization's structure keeper ([`guard.md`](guard.md) R11). `of pulse` flags a parked position whose holder declared working, or showed working in herdr for a run of 10 minutes or more that did not end in a declared idle, waiting or done (a short reply to a peer is not work on a paused mandate), in the last hour: a note in the relay frame to the organization's structure keeper (its active position of role `org`, else `architect`), typed when the keeper is idle, at most once a day per position, never to the founder (2026-11-06: five positions of a user organization were parked while waiting on asks and never unparked, so the Works check showed their works as lost). |
| `successor` | no | On a `finished` or `parked` position, held or not: the active position of the same organization that took over its work (2026-11-15, `of_architect`; `of_server`'s message `01a1dc9f-fb6b`). `of send` names it when it refuses a message to such a position (docs/guard.md R11), so the sender reaches the work without asking the structure keeper. A parked position that is still held and has an active successor gets messages only from its unit owner and its organization's structure keeper, or from a sender that passes `--to-parked`; its successor is refused too, since it does that work (2026-11-22, a user organization through its structure keeper: a successor's own messages sat in the parked queue until they raised a backlog card); its keeper or unit owner moves what is already queued for it to another position with `of inbox move` (2026-11-19, `of_server`'s message `01a1f3b3-98c9`: in 21 days, 4,475 messages reached the six positions that were parked, held and with an active successor that day; a proxy, since a position's earlier status is not kept). A position that was only renamed needs none: its new entry lists the old name under `aliases`. `of registry check` names a successor that is no position of the organization as a problem, and one that is itself finished or parked as a warning: a chain of successors leads the sender nowhere. |
| `waiting_on` | no | `owner`, a position name (a peer), or `external:<who>` (an outside party, for example `external:kernel-upstream`). Declared runtime state, set by hand for now; the event log ([`events.md`](events.md)) replaces it later. `of who` lists owner first, next to herdr `blocked`, then peer, then external. |
| `note` | no | One line, display only. |
| `throughput` | no | The throughput class of the current mandate, after throughput accounting (Goldratt's TOC: throughput T, investment I, operating expense OE) and goal 1 (a) in [`success.md`](success.md): `raise` (raises the organization's T), `sustain` (keeps the current T: operating production), `expense` (OE or infrastructure), `measure` (measurement and analysis), `coordinate` (distribution and coordination). It describes the mandate, not the position forever, and changes with it. `of who --long` shows it. |
| `serves` | no | The organization whose material the current mandate works on, when it is not the position's own ([`ontology.md`](ontology.md), decision 7: work across organizations is an engagement). The traces of the position's sessions go to that organization's database; this takes priority over the position's own organization. Results cross back only by publication (`of.published`, [`events.md`](events.md)). One session serves one organization. |
| `enrolled` | no | `true`: the position is under steering. Its sessions get the mandate in context at SessionStart (current mandate, loop sections, brief, the organization's binding rules, subagents, the team), at most 9,500 characters to fit Claude Code's 10,000-character limit on a hook's output: a section that does not fit is cut at a paragraph or bullet boundary or left out, the whole context is written to the position's state folder (`context/<org>/<position>.md`, mode 600), and the first line names what was cut and says to read that file first (hand-over `b460c5ed`, organic-framework PR 254). `of registry check` warns on an active position with a brief and no `enrolled: true`. Later the mandate router (observe first) applies to it. Recording applies to every session regardless. |
| `owner_chat` | no | `true`: the owner converses with this position in its own pane (of_conductor, the founder's one window, 2026-11-10). A question it leaves there for him is read where it is asked, so the asks judge (`bin/of_judge.py`) skips its candidates before the model (`of.agent_question_judged` verdict `skipped`, rule `owner-chat`): no correction typed into its pane, no card in his popup. Only the organization's structure keeper sets the flag, on the owner's word. A position with it still files every decision that is the owner's with `of ask`, and the decisions it relays reach him as asks filed by their owners. |
| `mandate` | no | Path of the brief, relative to the organization's repository. |
| `mandate_exit` | no | The current mandate's exit criteria: `{done_when: "<checkable criteria>", review: YYYY-MM-DD}` (`review` optional). The pulse can close a mandate on it, and the diagnosis uses it for lingering collaboration and unclear mandates ([`diagnose.md`](diagnose.md)). Part of the mandate: a change writes `of.mandate_changed`. |
| `mandate_functions` | no | The management functions the current mandate covers ([`method.md`](method.md), management functions check): a list of `strategy`, `goals`, `operations`, `administration`, `corporate_governance`, `corporate_finance`, `management_accounting`, `marketing`, `hr`, `leadership`, `org_change`, `asset_management`, `community`, `productization`. For the management-function gap. |
| `response_window` | no | Minutes within which the position answers a hand-over offered into its pane ([`handover.md`](handover.md)); default 30. `of pulse` nudges after it and expires the hand-over after four. |
| `contribution` | no | What the position contributes, in a few lines. |
| `holder.session` | for binding | The live holder's agent session id. `of apply` binds the position to the live agent with this session. |
| `holder.runtime`, `holder.workplace` | no | The harness and where the holder runs: `claude-code`, `codex` (a Codex session, RFC 0008 §4: `of spawn` starts it in its seat's `CODEX_HOME`, `--config-dir` or the seat `of capacity` picks, on a layer of its own, `$CODEX_HOME/of-<launch>.config.toml`, with its start context whole as `developer_instructions`, its permission profile and its tools, in its folder, its brief as the first prompt; `holder.session` is Codex's own session id, which its SessionStart hook reports; `of resume-command` resumes it on the seat that holds its rollout, with a fresh layer; it runs only where the managed requirements file is installed, `of codex requirements`), or `human` with `person`. |
| `aliases` | no | Older names: pane titles, session names, memory role names. `of go` accepts them. |
| `package` | no | The package and role a position was installed from: `{name: onboarding, version: 1, role: conductor}`. `of init` writes it on every position it takes from the onboarding package (bench/onboarding/package.yaml), so Bench can tell which positions came from a package and which version. Hand-written positions have none. The check does not read it yet. |
| `provisional` | no | A position the structure keeper added before the structure was finished, so that work could start (2026-11-11, from an onboarding: work raised in the head's first hour had no position): `{asked: "<the person's words, verbatim>", at: <UTC>, by: <their conductor>, event: <the of.human_prompt event id>}`. Allowed only for kind `project`, owned by the person's own position, on a yes the person typed in their own conductor's pane; that recorded prompt is its basis and stands in for a diff approval. It holds no credentials, tools beyond the defaults, grants, delegation or unit envelope, and does nothing that is money, secrets, production or irreversible. The structure keeper folds it into the structure by a diff (kept, merged or finished) at the onboarding's structure step, or within the run; `of registry check` refuses one without `asked`, `at` and `event`, or with any of those powers, and warns on one still open after its run's work is closed (`of_platform`). |
| `memory` | no | The scope of the position's auto-memory ([RFC 0006](rfc/0006-position-memory.md) §2.1): `position` (the default), `unit` or `org`. It may also be set on a unit (`units.<id>.memory`) and at the top of the registry, for the whole organization; the nearest setting wins. The directory is `~/.local/state/of/memory/<org>/<position, unit-<unit> or org>/` (mode 700, never committed). `of spawn` launches the position with it (`--settings '{"autoMemoryDirectory": …}'`, `bin/of_memory.py`), and so does `of capacity` on a move or resume. A unit scope for a position in no unit falls back to the position. `of registry check` validates the value at each level. |

Any other field passes through untouched. Organizations may add their own (the first user organization uses `close` and `brief`; its `confirm` on systems is now in the systems map below). A field that several organizations need moves into this table.

## Changing the schema

The schema is an interface other positions read. Propose a change to `of_architect` before making it, then update this document, the `of` CLI and its tests together.

## Units (2026-11-06, `of_architect`)

A unit is a group of systems with one owner: the part of the structure that can be delegated ([`handover.md`](handover.md) §2). Top-level in the organization's registry:

```yaml
units:
  shop:
    name: Shop
    owner: acme_owner            # the unit's owner position (later: the delegatee)
    systems: [storefront, storefront-hosts, payments, forecasting]
```

- A position belongs to the unit of its `system`.
- `of registry check`: a unit id matches the system id rule; `owner` is a position of the organization; `systems` is a non-empty list of systems from the systems map; every system is in at most one unit.
- `of apply` lays out herdr by unit (above, "Where the name shows in herdr"); `of who` shows a `UNIT` column when any position has one.

## Delegations (2026-11-06)

A unit can be delegated to another owner: a position held by an agent or by a person ([`handover.md`](handover.md) §2). The change is a `delegate` structural diff (high tier, the owner's approval), which sets `units.<unit>.owner` and appends a record:

```yaml
delegations:
  - id: del-2026-11-06-platform
    unit: platform
    systems: [k8s, data, obs]          # copied from the unit at delegation time
    positions: [k8s_keeper, obs_keeper] # the positions of those systems at delegation time
    from_owner: acme_owner
    to_owner: platform_owner            # any position: an agent or a person (acme_org's draft)
    envelope:
      grants: [g-…]                     # attenuated from the delegator's; no wider
      budget: {tokens_month: …, usd_month: …}
      risk_appetite: low                # ordered: low < medium < high; a grant's is never above its issuer's
      critical_denies: inherited        # always: the delegator's critical denies stay in force
    reporting:
      rollup: [owner_constraint, throughput_share, issues_open, handovers]
      escalate_when: [ask.blocking, ask_unanswered > 2h, budget_used > 80%, issue.severity >= high, envelope_breach,
                      "prod_change{affects:[storefront, storefront-hosts]}", money, security_incident, irreversible,
                      "window_go{systems:[k8s]}"]
    review: 2026-12-01
    way_back: reverse-diff
    diff: sd-2026-11-06-…               # the diff that made it
```

- **Budget.** `tokens_month` counts fresh tokens (input + cache writes + output, each response once by `message.id`); `usd_month` is the cost at list prices, cache reads included, which is closer to what moves the account limits. Both are optional; `budget_used > N%` fires when either passes N% of its value this month. Counting as in `docs/capacity.md` ("Counting tokens"); added 2026-11-06 on `of_capacity`'s finding that cache reads were more than half of the platform unit's cost.
- The active delegation of a unit is the last record whose `to_owner` is the unit's current owner.
- `of ask` from a position in a delegated unit goes to the unit owner (`to: <owner>`), typed into its pane; it is not in the founder's queue. `of ask --to founder` from such a position goes to the unit owner too, and `of ask` says so in one line (`asked_to: founder` on the event); it goes to the founder at once only when a declared `--tags` matches the delegation's `escalate_when` (`money`, `irreversible`, `security_incident`, a `prod_change` on a listed system), since the unit owner cannot decide those (`escalate_rule` and `delegation` on the event). A guessed tag never skips the unit owner. Nothing is refused (`of_architect`, 2026-11-07). The unit owner answers by `of send <asker> --reply-to <ask id>` (the routed card gives the id's end) or `of asks answered <card>`; a message that names no ask, or names another, closes none (2026-11-22: an unrelated message delivered after an ask closed it), so an answer sent without `--reply-to` leaves the ask open until its window and it then reaches the founder as an escalation. `of pulse` escalates it to the founder on `ask.blocking`, `ask_unanswered > N h|m`, or `ask_due < N d|h`: the ask's own `--due` is less than N away, checked when it is filed and again as time passes, once, so an ask about a dated duty reaches the founder once its date is near (`of.ask_escalated` plus the founder's copy of the question). `ask_due` was added on 2026-11-13 (hand-over `2b2289a8`) for a user organization's compliance unit, whose duties falling due within 7 days go to the founder the same day; a penalty already running is `money`. The other conditions are evaluated by Studio.
- **Escalation tags.** Besides the ask and budget conditions, `escalate_when` takes tag predicates: `prod_change{affects:[systems]}`, `money`, `security_incident`, `irreversible`, `window_go{systems:[...]}`. An ask carries `tags`: set by the agent (`of ask --tags prod_change:storefront+storefront-hosts,money`) or, when it sets none, guessed from the text by the classifier (each guessed tag carries `source: guessed`, the method version and, from `of ask`, the asker's system as its `systems`; an escalation it fires is marked as a guess in `of.ask_escalated`, the founder's copy and Studio; from `tg-v1`, 2026-11-09, a mention negated within three words before it, such as "no production change", is no tag); heuristic asks get guessed tags, and an `of.mandate_check` on a destructive Bash command (`rm -rf`, `DROP TABLE`, `kubectl delete`, a force push, `terraform destroy`) gets `irreversible`. A routed ask escalates as soon as a tag predicate matches (for `{affects|systems:[...]}`, when the tag's systems meet the list, or a declared tag names none; a guessed tag without systems never meets a list). A unit owner that settles an escalated ask itself closes the founder's copy with `of asks answered <the routed ask's id> "what it did"`; with no copy open (answered or withdrawn), the same command closes the routed ask itself (only its unit owner, its asker or the owner may). A founder's answer to a copy closes the routed ask by itself (state `answered_upstream`); a closure by the unit owner or the asker reads `settled_in_unit` (docs/events.md). Studio shows the condition that fired.
- **`standard_changes`** (2026-11-11, [`rollout.md`](rollout.md) §3) lists the kinds of change in the unit that are standard. A standard change has an exercised rollback, a limited blast radius per step, no money path and no destructive state change. It needs no yes and no calendar slot, and the keeper runs it paced by its guard measure. Every kind of change not listed is normal or irreversible. The list is free text per kind, for example `"CI runner image and cache changes"`, and the unit's owner agrees it with the delegator through the delegation's diff.
- **`risk_appetite`** is an ordered enum `low | medium | high` (anything else, such as `low-medium`, is rejected); grant attenuation compares it by that order.
- **`ask_unanswered` alone** in `escalate_when` rises after the organization's of-asks setting `escalate_after`: the package's default, 2h, or the value its `config/settings/of-asks.lua` gives where its `Benchfile.lock` names the package (`bin/of_asks_package.py`). A rule with its own number, `ask_unanswered > 2h`, keeps it, so one rule has one source of its time and no registry written before changes behaviour (`of_architect` as the schema's keeper, message `01a2050e-26dd`, 2026-11-22; Bench's first slice, part 4).
- `of registry check` validates each record: the unit exists, both owners are positions, the envelope is a mapping with a valid `risk_appetite`, `escalate_when` is set and every entry is understood.

**A unit owner's place.** A position may name `unit: <id>`. The unit's owner (or any position whose system is not in the unit) is then laid out by `of apply` in the unit's workspace, in a tab `owner`. The check requires the unit to exist in `units:`.

## People (2026-11-11, `of_architect`; from `of_server`'s plan for several machines, docs/server-several-machines.md §4.5)

People are part of the organization. A position is a role, and a person can hold it as an agent can.

```yaml
owner: alex                   # the organization's owner, a person id (2026-11-16): whom `owner: founder` means
people:
  alex:                       # the id: [a-z][a-z0-9_-]{0,31}, stable; never an email
    name: "Alex"              # how the organization calls the person
    machines: [m-0a1b2c3d]      # machine ids enrolled for this person (of enroll); may be empty
    conductors: [acme_conductor]   # the conductor positions where only this person types; <org>:<position> elsewhere
    status: active            # active | left
positions:
  - name: research_keeper
    holder: {runtime: human, person: alex}   # machine: <id> only when the position is bound to one machine
  - name: research_replay
    owner: research_keeper    # an agent working for a person: its owner is that person's position
    holder: {runtime: claude-code, session: …}
```

Rules:
- **A person's conductor** (2026-11-16, `of_architect`; organic-framework PR 241 review, `of_platform`'s message `01a1e3be-7e1a`). `conductors` names the conductor positions where only this person types: a position of this organization, or `<org>:<position>` of another. A person's own prompt counts as theirs (Works, "The owner's measure"; "Subagents") only when it is an `of.human_prompt` with origin human, recorded in a session that holds one of the conductors this organization lists for them, on one of their `machines` when that list is not empty. A conductor of another organization counts only when that organization has the same `tenant`. The top-level `owner` names the person who is the organization's owner; without it, no prompt resolves as the owner's.
  - **Why on the person.** One person may own several organizations and speak through one conductor: on the first machine, the founder types every prompt in the OF team's conductor, and a user organization the founder owns has none of its own. And a yes may be a person's who is not the organization's owner, such as a unit owner a person holds. Another organization's owner's prompt must still never count for this one (PR 241 review).
  - `of registry check`: `owner` that names no listed person is a problem; so is a conductor that is no position of a listed organization, or one of another organization with a different `tenant`.
- **The registry holds no personal data beyond a name.** Emails, phone numbers and chat handles stay in the organization's server (identity) and the secret manager. The registry is committed, and it is read by every agent.
- **A person's position follows the same naming** (`<system>_<role>`), mandate, `owns` cells and envelopes as an agent's. The decider of a cell may be a person.
- **An agent that works for a person** names that person's position as its `owner`. Its asks go to that person, through the person's position, and climb to the organization's owner only by the person's envelope or the unit's escalation rule.
- **Invites and enrollment** name a person by id. The server refuses an invite for an id that the registry does not list (`of_server`).
- **A person who leaves** gets `status: left`. Each of their positions gets a new holder or is closed (`swap_holder` or `close` diffs). Nothing about them is deleted from the history.
- **People outside the organization** who are not on OF stay `external:<name>` (doers of works, `governed_by`).
- **Their traces:** a person's machine ships the typed tier. Raw traces go only with that person's consent (docs/server-several-machines.md §4.7).
- **Who does what needs evidence** (the founder, 2026-11-11 15:01Z: "where did this information come from at all? Look at the commits and you will see he is not the one doing it"; a user organization's registry had paraphrased his words "everything except Solana goes into our structure" as "a colleague keeps the Solana bots"). Every claim that a person holds a position, keeps or decides a system, or is a work's doer (`holder.person`, `keeper`, `governed_by: external:<who>`, `doers: [external:…]`) carries `evidence:` beside it: the authorship it rests on (commits or merged PRs in the system's repositories, with the window, for example `"git authors 2026-10-01..11-10: 41 of 47 commits"`), or the person's own word or the owner's word as an ask id. The owner's words are quoted verbatim, never paraphrased.
- **A flag on a registry fact is tracked until it is closed** (2026-11-11: a user organization's system architect had flagged the same false claim among 25 unconfirmed facts, and the flag stayed in a report). Whoever finds a fact in a registry false or without evidence (a reviewer, an analyst, the check) files it as a hand-over to the organization's structure keeper, `of handover propose <keeper> "Registry fact: <the fact>" --done-when "fixed with its evidence, or the owner's answer recorded"`, never only in a report. The pulse then follows it like any hand-over.
- **The people map comes before any person's position.** The structure keeper builds it from the repositories (authors by system, by `of import git` and `of import github`) and has the owner confirm it on one card before a diff gives a person a position.
- `of registry check` validates ids, `status`, that every `holder.person` names a listed person, and that a person's machine ids are enrolled (`of_platform`). It warns on a person-held claim without `evidence:` (`of_platform`).

## Works (2026-11-06, docs/works.md step 1)

A top-level `works:` map in the organization's registry: one entry per unit of intended change with a checkable end (an RFC and its stages, a project position's mandate, an incident, a window, a migration). The structure keeper is the single writer. Studio derives each work's state from events (docs/works.md §3); nobody reports progress by hand.

```yaml
works:
  acme-checkout-retries:                     # the id: [a-z0-9][a-z0-9._-]{1,63}, stable
    title: "Order numbers and payment retries for checkout"   # one line, in the owner's words
    kind: rfc                                # rfc | project | incident | window | migration
    doc: "storefront:docs/rfc/checkout-retries.md"   # repository:path
    systems: [storefront]                    # registry system ids
    owner: acme_owner                        # optional; absent = the unit owner of its systems
    doers: [storefront_checkout, external:dana]   # positions, or people outside the registry as external:<name>
    done_when: "part 1 merged and flipped on US then FRA"
    due: 2026-11-20                          # optional dates
    review: 2026-11-13
    state: parked                            # optional: only done | parked, set by the keeper; else derived
    stages:                                  # optional
      - id: part-1                           # the token PRs and branches use (t7, p2, part-1)
        title: "Order number claimed before payment"
        done_when: "PR #2683 merged through Mergify; the flag on US then FRA"
        state: open                          # done | open
    match:                                   # optional: how evidence attaches
      prs: [2218, 2683]                      # PR numbers in the doc's repository
      branches: ["claude/retry-*", "deploy:claude/*checkout-v2*"]   # head branch globs: bare in the work's repositories, <repo>:<glob> in that one
      paths: ["storefront:docs/rfc/checkout-*.md"]   # <repo>:<glob>
      doc: "storefront:docs/rfc/checkout-retries.md"
      tags: [payments]                        # ask tags
```

**A development loop** (RFC 0005 §4, 2026-11-07) is a work's optional `loop:` with `target` (`metric` required; `money` required unless the owner decided the measure, `decided`: below; `stake`, `throughput_class`, `segment`: below), `measures` (each with a `name` and its `to_money` chain, or its `to_target` chain under the owner's measure; `observed_at` on the target and on each measure, and `proxy_for` or `chain_proxy_for` on a measure: below, "Where a reading is taken"), `ladder` (rungs, cheapest first, each a unique `rung` id with `cost`, `latency` and an `accept` criterion; `production: true` on shadow and higher rungs, which the production-checkpoint rule counts; `since`, the date the rung became available, so runs before it never count as skipping it), `checkpoint_days`, `wip_arms`, `babysit_model` and `cells`. `cells` (2026-11-23, `of_architect`'s ruling, hand-over `c4ef8758`) maps each cell id to its one deciding position, as RFC 0007's cells: with cells declared, `of loop hypothesis` takes `--cell <id>` and refuses a missing or unknown one; with none, nothing changes. `wip_arms` is a number, or a map by rung (`{<rung>: n}`), and the hypotheses in testing are counted against it per cell when the loop has cells, and per rung when it is a map, a hypothesis's rung being that of its latest run, else the one its cost names, else the ladder's first (`of_loop.wip`); without it the limit is 2. `of registry check` validates the cells and that each decider is a position of the organization. `target.better` is `higher` (the default) or `lower`. A work with a loop needs `owner` and `doers`, since the loop rules route to them (`work_owner`, `doer`; of_field-analyst's input contract, docs/diagnose.md §4.1). It may live instead in a `loop.yaml` beside the work's doc, never in both. `of registry check` validates it (a rung without `accept` and an unknown key are warnings). The hypotheses, runs and decisions are events (`of loop`; docs/events.md).

**A standing work** (2026-11-10, `of_architect`; from a user organization: the founder wants some roles to improve without end) is a work with `standing: true`. It has no final end, so its end condition is its loop.
- It needs a `loop:` with a `target` and `checkpoint_days`. `done_when` may be left out.
- `review` is the next checkpoint. Each checkpoint records the target's trend as a loop decision.
- It is never derived as done. It ends only by the owner's decision: the keeper sets `state: done` or `parked` and records the ask id.
- It is not a goal. The goal stays the owner's outcome (for example `g-throughput`); the standing work is the lever one position keeps working on for it.
- A position's mandate still ends: its `mandate_exit` stays checkable, and the standing work carries on under the next mandate.
- A plateau over checkpoints is the loop-plateau rule's question to the owner: keep, change the objective, or stop.

**The target's controlled segment** (2026-11-12, `of_architect`; a user organization's lesson, `of_conductor`'s message `01a1cf7d-c056`). A loop's target is measured on the part of the chain the organization controls, named by the events that start and end it. The parts outside it are context.

```yaml
      target:
        metric: "<measured inside the segment, from its start event to its end event>"
        segment:
          start: "<the event that starts it, e.g. the input reaches the organization's own entry point>"
          end: "<the event that ends it, e.g. the output leaves the organization's own exit>"
          context:                                  # the parts outside it
            - "<a part, e.g. the network after the send>"
            - {name: rival_ordering, what: "<a third party's ordering rule>"}   # a name a run or a measure can carry
```

- **An output over the whole chain is not a target**, unless the parts outside the segment are held fixed while it is measured, as a replay of a recorded day holds them (RFC 0005's example). Money stays under `target.money`: it prices the target and is not the target.
- **The segment starts at the first event the organization can observe**, for example the input's receipt at its own port, so that every stage it controls is inside it (the founder's correction, 2026-11-12, `f6d7f9ef`).
- **A lever moves a time or a rule inside the segment.** The loop's hypotheses and measures, and the work a position is set to do for the target, act there.
- **A part outside the segment is context.** `of loop show` and Studio's loop card list the segment and each context part, by its name or text, beside the target's value, so the owner sees the whole chain. A context part is never a target, a measure or the subject of a position's work. A hypothesis about it reaches the owner as an inference, never as a finding (AGENTS.md, "Every claim that drives work carries its basis").
- **Dropping the segment's measure needs the owner's yes on that change.** The structure keeper asks before writing a change that removes the segment or replaces its measure, even when an owner's decision on something else seems to imply it (AGENTS.md: a decision covers only what its words name).
- **Why.** A user organization's standing speed work had a target decomposed into four gates, two of them outside its control: the network after its send, and a third party's ordering rule. A position was set to work on one of those two, and a hypothesis about it reached the founder as a finding. The one segment the organization controls, from the input reaching its own entry point to its output leaving, had no measure, and nothing in the schema asked for one (the founder's correction in `of_conductor`'s session, 2026-11-12 11:13Z; message `01a1cf7d-c056`). The practice is to manage the inputs you control and watch the outputs as context (Bryar and Carr, *Working Backwards*, 2021, ch. 6, "Metrics: Manage Your Inputs, Not Your Outputs").
- **How a check matches a context part.** A field that holds a name (a measure's `name`, the metric of a run or of a change of objective, when it is a name) matches a part that has the same `name`. A prose field (a hypothesis's change or predicted effect, a target's metric, a metric written as prose) matches a part when every content word of the part's text is among the field's words. This is the objective-drift rule's first matching; a small model judging the match, as `of fit` does, may replace it.
- **The checks** (to build, `of_platform` in `bin/of_loop.py` and `of loop show`, `of_field-analyst` in the loop rules, `of_studio` on the loop card, from 2026-11-12):
  - in `of registry check`, a loop target without `segment` is a warning;
  - a `segment` without `start` or `end`, or with the same start and end, is a problem; so is a context part that is neither a text nor a mapping with `what` and an optional `name` (matching `[a-z][a-z0-9_]{0,63}`, unique in the segment);
  - a measure whose name is a context part's name, or a target's metric that matches a context part, is a problem;
  - the objective-drift rule (RFC 0005 §6) also fires on a run, a hypothesis or a change of objective that matches a context part.

**Where a reading is taken** (2026-11-14, `of_architect`; the founder's prompt `01a1da18-f250`, relayed by `of_conductor`'s message `01a1da19-7c0f`). Every reading a loop records names the point where it was taken. A reading that reports an event happening somewhere else is a proxy, and a proxy decides nothing until the condition that makes it stand for that event is shown to hold.

```yaml
      target:
        metric: "<the target>"
        observed_at: "<where its reading is taken, e.g. the organization's own entry point's receive log>"
      measures:
        - name: race_margin_ms
          observed_at: "<where its reading is taken, e.g. our own nodes' receive time of the rival's transaction>"
          proxy_for:                                  # only when its event happens somewhere else
            at: "<where the event happens, e.g. the block's builder>"
            valid_when: "<when the reading equals the one there, e.g. one of our own nodes built the block>"
          to_money: "<its chain>"
        - name: port_to_wire_ms
          observed_at: "<e.g. our own clocks, from the input's receipt to the send>" # a direct reading
          to_money: "<e.g. races priced by the rival's arrival, read at our own nodes>"
          chain_proxy_for:                            # only when its chain, or a value attached to it, rests on a reading elsewhere
            at: "<e.g. the block's builder>"
            valid_when: "<e.g. one of our own nodes built the block>"
```

- **Each reading names where it is taken.** The target and each measure carry `observed_at`, the point where the value is read: a log, a clock, a node, a replay. The target is measured inside its segment (above), so its `observed_at` is a point the organization controls.
- **A reading taken anywhere else than its event is a proxy.** A measure whose reading reports an event at another point carries `proxy_for`, with `at`, where the event happens, and `valid_when`, the condition under which the reading equals the one there.
- **A run says whether the condition held.** On a run whose metric is a measure with `proxy_for`, `of loop run --proxy-held held|not_held|unknown` records whether `valid_when` held in the data the run used; `unknown` when not given. A run whose reading stands for an event elsewhere although its metric's measure does not say so, such as an analysis on a decomposition rung, names it itself with `--proxy-for` and `--valid-when`. A run limited to the data where the condition held, for example to the blocks one of the organization's own nodes built, records `held`: it counts as taken where the event happens.
- **A proxy not shown to hold decides nothing.** A run's proxy is not shown to hold when its `held` is `not_held` or `unknown`. Such a run records no `accepted`, since its rung's accept is not judged on it. `of loop decision keep` and `drop` are refused on a hypothesis that has at least one run, all of them proxies not shown to hold. `park` with a note stays open, and so does a new run taken where the event happens, or on the data where the condition held. A `voi`, a price or a ranking taken from such a run is an inference (AGENTS.md, "A conclusion about an event rests on readings taken where the event happens").
- **It shows as not observed.** `of loop show`, the session's start context and Studio's loop card (to build) show such a run as "not observed at <at>", followed by its reading at `observed_at` labelled as a proxy, never as the number alone.
- **A direct reading with a proxy chain** (2026-11-14, from a user organization's structure keeper, writing these fields into its loops; message `01a1da22-d9b3`). A measure read where its event happens may have a chain (`to_money`, `to_target`), or a value attached to its reading, that rests on a reading taken elsewhere. Examples: a stage's latency read on the organization's own clocks, whose money prices races by a rival's arrival at the organization's own nodes; a count read at the organization's own service, whose rival-won value comes from a third party's attribution. Such a measure carries `chain_proxy_for`, with the same `at` and `valid_when`, and no `proxy_for`.
  - Its runs are direct readings. They record `accepted`, and a keep or a drop may rest on them.
  - Only the chain is a proxy. `of loop show`, the start context and Studio's loop card label its money line (to build: The checks, below), or the attached value, as a proxy with its `at` and `valid_when`, never the number alone. A price or a ranking taken from it is an inference (AGENTS.md).
  - A run whose value is the chain's output rather than the reading, such as a money curve on a decomposition rung, is a run on the proxy. It names it with `--proxy-for` and `--valid-when`, and is judged as above.
- **A run names where its reading was taken** (2026-11-15, `of_architect`; `of_field-analyst` ran the loop rules on a user organization's 18 loops, message `01a1dc77-50fc`: on three of them, the founder's case included, no run's metric named a declared measure or the target, so no run carried a reading point and nothing could refuse). A run's metric is the target's metric or a declared measure's name, and the run takes that one's `observed_at` and `proxy_for`. Any other metric needs `--observed-at` and one of `--direct`, the reading is taken where its event happens, or `--proxy-for` with `--valid-when` (and `--proxy-held`). `of loop run` refuses it without them, so the doer answers the question every time. A run synced from a runner's record with such a metric is recorded unlocated.
- **An unlocated run decides nothing.** A run with no reading point, whose metric names no measure that declares one and which states none, counts as a proxy not shown to hold: nobody named where it was read. It records no `accepted`, keep and drop are refused on it as above, and `of loop show` and the card read "not located". `of loop locate <work> --run <id> --observed-at "<where>" (--direct | --proxy-for "<at>" --valid-when "<condition>" [--proxy-held …])` locates a run already recorded with its own event, `of.loop_run_located`, never another `of.loop_run`: every reader of runs counts an `of.loop_run` as a run, and a second one made a phantom run and doubled its cost (organic-framework PR 199 review). Readers apply it to the run it names. It counts from its own time: a decision made before it is judged on what was known then.
- **The target's money may rest on a proxy.** The target is read inside its segment, so it carries no `proxy_for`. A replay that holds the outside fixed reads the replay's own outcome, which is a direct reading, and its link to live results is its money line. When that line stands for an event elsewhere, such as live profit for a backtest, the target carries `chain_proxy_for`, which labels its money line as it does a measure's (from the same message: a loop whose target is read at a backtester and stands for live profit).
- **Why.** A user organization's analysis of a speed work took the time a rival's transaction reached the organization's own nodes as the time it reached the block's builder, a third party, and concluded that speed buys little. The reading equals the builder's only when one of the organization's own nodes built the block. It had already carried two decisions that day, and it was relayed to the founder unflagged. In his words: "Here the model takes the available data and builds its reasoning on it, although that is not correct in general. The cause must be found and this behaviour fixed systemically" (2026-11-14, prompt `01a1da18-f250` in `of_conductor`'s session). This is the drunkard's search: looking where the light is rather than where the event happened (Kaplan, *The Conduct of Inquiry*, 1964). It is also a failure of construct validity: the reading does not measure the event it is used for (Shadish, Cook and Campbell, *Experimental and Quasi-Experimental Designs for Generalized Causal Inference*, 2002, ch. 3).
- **The checks** (to build, from 2026-11-14):
  - `of_platform`, built (2026-11-14, `of_platform`). `of registry check` warns on a loop target or a measure without `observed_at`, and names a `proxy_for` without `at` or `valid_when` as a problem. `of loop run` takes `--proxy-held`, `--proxy-for` and `--valid-when`, fills them from the run's measure, and records no `accepted` unless the condition held. `of loop decision keep|drop` is refused as above, and its message names the reading's point, the event's point and the condition. `of loop show` and the start context show "not observed at".
  - `of_platform`, to build: `chain_proxy_for`. `of registry check` names one without `at` or `valid_when` as a problem, one on a measure with neither `to_money` nor `to_target` as a warning, and one beside `proxy_for` on the same measure as a problem. `of loop show` and the start context label the measure's chain as a proxy with its `at` and `valid_when`. Its runs stay direct readings.
  - `of_platform`, built (2026-11-15, `of_platform`): `of loop run` refuses a metric that is neither the target's nor a declared measure's without `--observed-at` and one of `--direct` or `--proxy-for` with `--valid-when`; a runner's sync records such a run unlocated; `of loop locate`; an unlocated run counts as a proxy not shown to hold in the refusal, `accepted` and show ("not located"). `of registry check` names `proxy_for` on a target as a problem and takes `chain_proxy_for` there.
  - `of_field-analyst`. RFC 0005 §6's rule "Observed elsewhere".
  - `of_field-analyst`, to build (2026-11-15): "Observed elsewhere" counts an unlocated run as a proxy not shown to hold, so a loop whose runs name no reading point no longer reports blocked.
  - `of_studio`. The loop card shows such runs as not observed, and keeps them out of the curve of the target. It labels a measure's money line under `chain_proxy_for` as a proxy, with its `at` and `valid_when`. From 2026-11-15, to build: an unlocated run shows as "not located", and the target's money line under `chain_proxy_for` is labelled as a measure's is.

**The owner's measure** (2026-11-14, `of_architect`; asked by a user organization's structure keeper, `of_conductor`'s message `01a1d95e-4a81`). The person who owns a work's goal may decide that the loop's target is itself what the work's changes are for, with its money reported beside it and never asked for as their justification. The target then records that yes:

```yaml
      target:
        metric: "<the owner's measure, e.g. the reaction time from the input to the send, p99, ms>"
        better: lower
        decided: "<the owner's ask id and its yes option, as <ask id>#<n>, or the id of their own prompt that names this measure>"
        money: "<optional: the money line shown beside it as a reading>"
```

- **Who decides.** As for a goal (Goals, "Who decides"): the yes of the person who owns the work's goal, the organization's owner or a unit owner a person holds. `decided` is that yes: an ask filed with its yes option, which they chose, or the event id of their own prompt (`of.human_prompt`, origin human) whose words name the measure (below). An agent's word, or a relay's, never counts. A goal itself never required money, so nothing changes for goals.
- **Where it is read, and how it is checked** (organic-framework PR 168 review, `of_review`). `decided` is read from the organization's registry only, which the structure keeper writes. A loop kept in a `loop.yaml` cannot carry it, since the work's owner who keeps that file may be an agent. The id must resolve in the event log to a person's yes on that measure, in one of two forms:
  - **An ask filed with its yes:** `decided: "<ask id>#<option number>"`. The ask was filed for this work, and the asker set, when filing it, the option that is the yes on its decision (`of ask --work <id> --yes <n>`, the ask's `yes_option`; docs/events.md). It resolves only when the number is that `yes_option` and the person's answer chose it. A free-text answer, an agent's closure, another option, or an ask filed without `--yes` does not resolve (organic-framework PR 168 review).
  - **Their own prompt:** an `of.human_prompt` with origin human, recorded in a session that holds one of the conductors the organization lists for that person, where only they type (People, "A person's conductor"). `owner.yaml` names no person, so a prompt elsewhere on their machine does not count. 
  - **What the check proves.** It proves who said it, where, and which option or words. It cannot prove that they are a yes on that measure: the asker marked the yes option, and a prompt may be about something else (organic-framework PR 168 review). So only the structure keeper cites a yes, in the registry, as for a goal's `decided`. It writes one only when the cited option or words are a yes on that measure, and quotes them verbatim (People).
  - **The words are shown.** `of loop show`, the start context, the decision log and the card print the cited words beside the id: the ask's question and chosen option, or the prompt's first words. A reader then sees what was decided.
  - **What does not resolve.** An id that does not resolve gives the target no exception. `of registry check` names it as a problem, or as a warning when it cannot read the log. `of loop show`, the start context, the rules and the card then treat the loop as one without `decided`, and say why. Such a target passes `of registry check` only on a machine whose log holds the yes; on another machine of the organization it fails as a target without `money`.
- **The measure justifies the work's changes.** `money` is optional. When given, it is a reading: `of loop show` and Studio's loop card show it beside the target, with the loop's cost per cycle and the goal's spend (Goals, "Spend per goal"), and nothing waits on it.
- **Measures chain to the target, not to money.** Each of `measures` needs `to_target`, how it moves the target, or `to_money`.
- **The register's order uses no money.** A hypothesis's `voi` is optional (absent counts as `med`), and it is judged against the target: how much the test would tell about it. The order stays value of information per runner-hour, because runner-hours are the evaluation's time, the loop's constraint (RFC 0005 §3, Goldratt). Tokens and money never enter it.
- **The measure changes only by the owner's yes, in the registry.** A doer records no `change_objective` on such a loop, since the agent who runs a loop never cites the owner's yes itself: `of loop decision` refuses it there. On the owner's yes the structure keeper rewrites the target and its `decided`. Removing `decided`, or replacing the measure in the registry, needs the owner's yes on that change, as for the segment's measure above.
- **No money proof goes to the owner.** No position asks the owner to price, justify or prove in money a measure they decided, and no conductor or keeper relays such an ask. Cost and money are reported. What stays the owner's is unchanged: the plateau question on their own measure (keep, change it, or stop; RFC 0005 §6), the production rungs' decision rights, and every gate on an act: `prod_change`, `irreversible`, `money` on an act that moves money, `security_incident`, a delegation's envelope and its budget.
- **Why.** A user organization's owner chose its speed work's objective: a reaction within a millisecond, and coverage of every trigger. In the owner's words: "I as founder accept the risk that we spend billions of tokens on speeding up and it brings no improvement in the win rate" (2026-11-14, prompt `01a1d957-c8b6` in `of_conductor`'s session). The schema still asked for a money target and a money chain on every measure, and the objective-drift rule for a price per millisecond. Its structure keeper reported that a position dropped a speed hypothesis on a money ceiling computed on the wrong total, and that a money-curve ask was relayed to the owner before work the owner wanted done. Goodhart's warning is against a proxy an agent chose. When the owner chooses the measure, the owner carries that risk, and the loop reports money so that they see it.
- **The checks** (2026-11-14):
  - `of_platform`, built in organic-framework PR 168. `of registry check` takes a target without `money` when its `decided` resolves (above), and a measure with `to_target` on such a target. It refuses `decided` in a `loop.yaml`. `of loop hypothesis` takes no `--voi` on such a loop, and an absent `voi` ranks as `med`. `of loop decision change_objective` is refused on it. `of loop show` and the session's start context name the decided target with the cited words and say that its money is reported, or say that the id does not resolve.
  - `of_field-analyst`, built in organic-framework PR 168. The objective-drift rule counts a run on the target, or on a measure with `to_target`, as tied to it. Its nudge asks to tie a metric to the target, or to get the owner's yes on a new one, never for a price.
  - `of_studio`, built in organic-framework PR 168. Studio's loop card shows `decided` beside the target, and money as a reading. Its drift mark counts a run on a measure with `to_target` as tied. Its register order ranks an absent `voi` as `med`, as `of loop` does. An unresolved `decided` shows as unresolved, and the loop shows as one without it.

**A stated wait** (2026-11-16, `of_architect`; asked by `of_field-analyst` for the stalled-loop rule, message `01a1e125-cc81`, docs/diagnose.md 2.29). A loop with a hypothesis in testing shows progress, a run or a decision, or it says what it waits on and until when. The wait is an event, never a registry key:

```
of loop wait <work> --on runner|window|release|holdout|ask|position|calendar --ref "<what>" --until <ISO time|+6h> [--hypothesis <id>] [--note "<why>"]
```

- **The doers' duty.** When a doer of a loop with a hypothesis in testing knows that its next run or decision will not come within the stall threshold (`stall_hours_gte` of `ap.loop-stalled`, 4 h), it states the wait then, not after a nudge. It names what it waits on and when it expects to go on. The work's owner may state one too. A wait is not progress: it changes no hypothesis's status and counts in no loop metric.
- **What it waits on** is `on`. Every kind but `calendar` also needs `ref`:
  - `runner`: a run that is queued or running. `ref` is its job, and `--until` its expected end. A runner's sync states it at a job's start, with `of loop wait --source <runner> --on runner --ref <job> --until <expected end>`, and a re-sync on the same job with no run or decision since is skipped, as for runs (RFC 0005 §4.1). OF itself sees no job start, so until the organization's runner script calls it, the doer states the wait.
  - `window`: a window the run needs, such as a discovery window. `ref` names the window.
  - `release`: a release slot. `ref` is the pull request or the slot.
  - `holdout`: held-out data that does not exist yet, such as a day still to come. A held-out gate booked with another position is a wait on that `position`.
  - `ask`: an owner's card. `ref` is its id, an open ask of the organization. The wait also ends when that ask is answered or withdrawn, so the clock counts again from the answer.
  - `position`: another position's work. `ref` is its name, `<org>:<name>` in another organization or `external:<name>` for a person outside the registry, with the hand-over or message id in `note`.
  - `calendar`: a date the work's design fixes, such as a locked week or a test of 14 days.
- **`--until` is required.** A wait with no time cannot be checked, and when the work goes on is the question the wait answers. On an `ask` it is the time the answer is needed by, which the ask's own `--due` carries too.
- **What a wait holds** is the rule's (docs/diagnose.md 2.29). It holds the stall clock until its `expect_at`, and the next run or decision ends it. A wait on `calendar` or `holdout` holds nothing: with nothing else in flight the work has no next step, and that is the finding. A wait re-declared on the same `on` and `ref`, with no run or decision in between, counts once, so it cannot be lengthened. A re-declaration with an earlier end replaces it, so it can be shortened (2026-11-16: a user organization's keeper moved a runner slot two days earlier; `of_platform`, message `01a1e356-c25c`).
- **A long wait is told when it is stated.** A wait whose `expect_at` lies past the escalation threshold (`escalate_hours_gte`, 8 h) reaches the work's owner once, when it is stated, through the pulse. Otherwise a long wait would hold the clock unseen, and the rule would hide the very stall it exists to show. The owner may accept it, ask for a cheaper rung meanwhile, or park the work. It is not a cap: the wait holds as stated. A work whose owner's position a person holds, such as the founder, or a work with no owner, gets the note where the stall's 8 h level goes: the organization's conductor's pane, once, with a line telling the conductor to tell the person. The conductor is the person's window; OF has no separate digest. The 8 h level itself never fires while a stated wait holds the clock, so without this the wait would stay unseen (2026-11-16: nine of the first user organization's works with a loop are owned by a position its founder holds).
- **The event** is `of.loop_wait`: `work`, `on`, `ref`, `expect_at`, `hypothesis` (may be empty, meaning the whole work), `by` (the calling position) and `note`. `of loop wait` refuses an unknown `on`, a missing `ref` or `--until`, an `--until` already past, an `ask` ref that is not an open ask of the organization, and a `position` ref that names no position.
- **Where it shows.** `of loop show`, the start context of the work's doers and Studio's loop card show the current wait with its `on`, `ref` and the time left. With no wait, they show the hours since the last progress and the command to state one.
- **Why.** A user organization's bidding loop ran all its runs on 11-10 and 11-11. For four and a half days after that, it had no run and only bookkeeping decisions, and its owner's report said every two hours that no rung had moved. Nobody caught it. The founder, on `of_conductor`'s proposal of a rule at two days without a run: "Well, not even 2 days; one probably needs to understand more often what the problem is. Two days is also long" (2026-11-15, prompt `01a1e116-e3de` in `of_conductor`'s session; relayed in message `01a1e117-3301`). Earlier that evening he had asked, of the same work, how to organize the agents' work so that they do not stall and use their time as well as they can (prompt `01a1e0de-b879`). The 4 h and 8 h are `of_conductor`'s proposal, unconfirmed (docs/diagnose.md 2.29). In development work a queue is invisible unless someone shows it (Reinertsen, *The Principles of Product Development Flow*, 2009, ch. 3), and a kanban board marks a blocked item with what blocks it (Anderson, *Kanban*, 2010). A stated wait is that mark on a loop.
- **The checks** (to build, from 2026-11-16):
  - `of_platform`, built (2026-11-16, `of_platform`): `of loop wait` with its refusals and the event (docs/events.md), `--source <runner>` for a runner's sync, the doers' start context with the duty in one line, the pulse's delivery at the two thresholds, and the long wait told to the work's owner when stated, or to the conductor when a person holds the owner's position.
  - `of_studio`: `waits[]` and `state` in the loop card's projection (docs/diagnose.md §4.1). Each wait's end is its `expect_at`, or an `ask`'s answer or withdrawal when that comes first. The card shows the current wait and the hours since the last progress.
  - `of_field-analyst`: the rule `ap.loop-stalled@0`, built (2026-11-16, `of_field-analyst`), and an `ask` wait that ends at the answer.

Other keys (notes such as `why`, `last_progress`) are allowed and ignored by the checks. `of registry check` validates the id, `kind`, the systems, `owner` and `doers` (a position here or `external:<name>`), `state`, the dates, the stages (unique ids, `done_when`, `state`) and the `match` types. When a work's systems span more than one unit, `owner` is required (the unit owner would be ambiguous). A doer whose position is parked or finished is a warning, not a problem: the work has lost its doer, and Studio shows it. `of import github` names the works each PR matches (`works` on `of.work_record` and `of.pr_state`): a number in `prs` within the doc's repository; a `branches` glob, `<repo>:<glob>` in that repository or a bare glob in the doc's repository or one where the work's systems live; a merge queue's batch PR (head `mergify/merge-queue/…` or `gh-readonly-queue/…`) matches no work, since it copies PRs already counted; a `paths` glob, `<repo>:<glob>` over the PR's changed paths or a plain glob over `<repo dir>/<path>` as systems' paths are written; or a change to the `doc` file itself. `of ask --work <id>` and `of status --work <id>` link an ask or a declared state to a work explicitly (the id must exist in the organization's `works:`); otherwise evidence attaches by `match`. Studio shows `external:` doers as people, not positions.

## Subagents (2026-11-16, `of_architect`; organic-framework PR 241 review, `of_review`)

A top-level `subagents:` records the organization's owner's standing yes to subagents: their positions run the independent parts of their work as subagents, in parallel (docs/method.md, "Subagents: the owner's standing yes"). Claude Code's Agent tool is used only when the user asks, so a session must be told, in its owner's own words, that the owner did.

```yaml
subagents:
  decided:                          # the owner's yes: one id or a list of the event ids of their own prompts
    - "<the event id of the owner's own prompt>"
  words: "<the owner's words, verbatim in English, with the date>"   # shown to every position
```

- **Only the owner's yes counts.** `decided` names the owner's own prompts, and resolves as a loop target's prompt form does (Works, "The owner's measure"): an `of.human_prompt` with origin human in a session that holds one of the conductors the organization lists for its `owner` (People, "A person's conductor"). The ask form does not apply: an ask resolves only when it was filed for a work (`of ask --work`), and this yes belongs to no work. When an owner who has no conductor needs it, an ask form is built then (2026-11-16, `of_platform`, message `01a1e3a7-bb4f`). The structure keeper writes it, and only when the cited words are a yes on subagents. It quotes them in `words`, never paraphrased (People).
- **What it turns on.** With a `decided` that resolves, every enrolled position's start context carries the owner's yes with `words` and the ids, followed by the method's conditions: own worktree, heavy jobs on runners, `wip_arms`, a model by task, and what stays with the position. `of spawn`'s brief carries one sentence. Without it, or with an id that does not resolve, nothing is said, and Claude Code's default holds.
- **`of registry check`** names a `decided` that does not resolve as a problem, or as a warning when it cannot read the log, and a `subagents:` without `words` as a problem.
- **Why a key, not a line for everyone.** The start context would otherwise tell every position of every organization that its owner asked, citing another person's prompt. An owner's words carry no authority outside the organization they own (organic-framework PR 241 review). The first organizations' owner said it twice on 2026-11-16 (prompts `01a1e393-ded4` and `01a1e395-8d97`; docs/method.md).

## Subagent harnesses (2026-11-18, `of_architect`; RFC 0008 §5)

A top-level `subagent_harnesses:` says which other providers' harnesses may take this organization's work as subagent runs (read-only, or a patch returned as a diff), and on what (docs/rfc/0008-other-harnesses.md). `of subagent run` (`bin/of_subagent.py`) refuses every run the entry does not allow, and names why. With no entry, the organization's positions use none, and `--harness auto` uses a Claude subagent.

```yaml
subagent_harnesses:
  codex:                              # a harness: codex or muse
    kinds: [review, read, research, patch]   # review, read and patch send a snapshot of a repository (patch writes in it and returns a diff, RFC 0008 §3.3); research sends only the prompt
    repos: [github.com/organic-framework/organic-framework]   # the repositories whose snapshots may be sent, by their origin
    model: gpt-6.2-sol                # optional: the organization's model for this harness (else the framework's default)
    effort: xhigh                     # optional: its reasoning effort, one of minimal, low, medium, high, xhigh
  prompt_check: "release/check.py"    # run on a folder holding only the prompt and the schema; exit 0 passes
  snapshot_check: "of:gitleaks"       # run the same way on the material folder (the snapshot) before it leaves
  max_snapshot_mb: 50                 # optional, for every harness: a larger snapshot is refused
  excludes:                           # paths taken out of the snapshot and the diff, on top of a built-in list
    "*": ["fixtures/private/"]        # a repository's name, or "*" for every repository
  basis: "<the keeper's commit or diff, or the owner's card where the organization requires one>"
```

- **`model` and `effort`**, optional under a harness, are the organization's own choice for it (2026-11-24, `of_architect`, after the founder's choice for OF's work, prompt `01a20e1d-1b9c`; RFC 0008 §5): `of subagent run` uses them, `--model` still overriding the model, and so does a Codex position's layer at `of spawn` and `of resume-command`, never the organization's Claude model. Without them the framework's default holds. `of registry check` takes a Codex model only when a Codex seat here knows it (its `models_cache.json`), and warns when no seat's cache can be read.
- **The structure keeper writes it**, for the organization's own repositories. What leaves for another provider is the organization's choice (docs/plugins.md §1).
- **`repos`, not systems, by origin** (2026-11-18, on a user organization's security keeper's terms, through `of_capacity` and `of_platform`, message `01a1ef2d-d6ad`). A run sends a repository's snapshot, and one repository often holds many systems. An item with a slash is the path of the repository's remote, `<host>/<owner>/<name>`, matched against the checkout's `origin` fetch URL; any folder can carry a repository's name, so this is the form to use. An item without a slash matches the repository's name, kept for entries written before: the name of the folder that holds its git folder, so a git worktree carries its repository's name, not its own folder's (organic-framework PR 555). A checkout the entry does not name, or whose origin it cannot read for an item with a slash, is refused.
- **`max_snapshot_mb`**, optional, beside `prompt_check` (for every harness, not under one), refuses a snapshot larger than that, after `excludes`. Without it there is no size limit: the organization sets one if it wants one.
- **Read from a commit, not the working tree.** The wrapper reads `subagent_harnesses:` and `training_cards:` from the committed tip of the organization's default branch (`git show <branch>:registry/positions.yaml`), not the shared working copy, so an uncommitted edit by any agent widens nothing. A change counts once its keeper committed it.
- **`excludes`** maps a repository's name (as `repos` reads it), its origin path, the checkout's own folder name, or `*`, to path patterns removed from the snapshot and from a patch run's diff, on top of the wrapper's built-in list of secret-like names (`DEFAULT_EXCLUDES` in `bin/of_subagent.py`). A pattern with no slash matches a name at any depth; one ending in a slash matches a folder at any depth; one with an inner slash is anchored at the repository's root; `**` spans folders. A malformed pattern refuses the run. Every key that names the checkout applies, so an entry keyed by a worktree's folder name keeps holding: excludes fail closed.
- **`snapshot_check`** runs on the material folder before it leaves, as `prompt_check` runs on the prompt. Either may name the built-in `of:gitleaks` (a pinned gitleaks with its default rules, `bin/of_gitleaks_check.py`) instead of a path. `of:gitleaks` scans the whole snapshot in batches, each with 300 seconds of its own, so a large snapshot completes while a stalled batch fails closed; nothing is remembered between runs, and the structure keeper can narrow the snapshot with `excludes` (2026-11-22: a large repository refused every review on a loaded machine; of_server on organic-framework PR 571).
- **`prompt_check`** is the organization's pre-publish check, a path relative to its repository. The prompt and the schema leave as they are, and a `research` run sends nothing else, so the wrapper runs this check on them, besides its own secret checks. Without one, a harness that may train on the run (RFC 0008 §3.1) gets no prompt.
- The limits of each run (the snapshot, the secret checks, read-only, no training, the record) are the wrapper's, not the entry's: RFC 0008 §3.1.
- **`training_cards: {<harness>: <card id>}`**, a top-level key beside it, names the owner's card that confirms a harness account's training setting, such as `codex: OF-27`, his task to turn training off. `of_capacity` records the reading (`of.harness_training`, docs/capacity.md, "Training readings") only from a card a registry names here, done by the owner, and a run on non-public material takes the reading only while the card is still named (organic-framework PR 334). It lives in the registry, not in `capacity.yaml`, because agents can write that file.

## Access lists (2026-11-19, `of_architect`; docs/access.md)

**Designed, not on the public main yet** (docs/access.md §6): `of access`, the keepers' reader and the `of registry check` rule come with `of_server`'s pull requests, step by step.

Each keeper an organization runs on its agent host (a vault, a signer, a browser) has its list, `registry/access/<keeper>.yaml` in the organization's repository: per entry the position, the access, its actions and limit, its tier (`plain`, `secret`, `money`, `production`), the card (its full event id) or the commit that decided it, and, from `secret` up, the passkey approval record and, for `money` and `production`, the grant. The shape and the rules are in [`access.md`](access.md) §2 to §4. Only `of access grant` and `of access revoke` write a list; the keeper reads it from the committed tip of the default branch and serves a line only once its approvals verify. `access_review: {unused_days: N}` at the top level sets the weekly review's threshold (30 when absent; §5).

## Where the binding rules come from (2026-11-18, hand-over 83b08e7b)

The binding sections of an organization's `AGENTS.md` reach its positions whole. OF (`of apply` and the pulse,
`bin/of_context.py`) writes them as `.claude/rules/of-<org>.md` into each folder the organization's active positions
run in. That folder is the one `of spawn` would start a position in, by the systems map and the organization's paths
in `orgs.yaml`. Claude Code loads the file at every session's start and again after a compaction. The folder's git
`info/exclude` keeps the file out of every commit. OF writes it again whenever `AGENTS.md` changes; edit `AGENTS.md`,
never the file.

A folder where two organizations' registries put positions gets no rules file, and so does a folder above another
organization's registry folder: Claude Code loads every rules file of a folder and of the folders above it into every
session there. A session of another organization that only started in a folder takes nothing away: the folder keeps
its organization's rules, and `of apply` and `of registry check` name that session as a stray (the nearest registry
folder above it names its organization), to be restarted in its own organization's folder (2026-11-22: one such restart removed a user
organization's root rules file, and its sessions there would have started without their binding rules; of_architect,
message `01a204f7-ef0e`). `of spawn` refuses a folder whose nearest registry folder is only another organization's. A position in a shared
folder, or with no folder, gets its rules only in the capped start context; `of registry check` fails on each enrolled
one, for its registry folder and for the folder its last session started in (a start of the last 7 days, so a
deploy that stops on a failed `of registry check` stops on it too), and warns on one not enrolled. The start
context names the rules file instead of the rules when the session's folder holds the current one; when it has to
carry the rules and cuts them, its first line says so loudly and points to `AGENTS.md`.

## Card ids (2026-11-17, `of_architect`; the founder, prompt `01a1ea59-aeb7`)

A top-level `card_prefix:` sets the prefix of the organization's card ids, such as `OF` for `OF-57`: 2 to 5 capital
letters. Without it, the prefix is the initials of the organization's name: `acme-shop` gets `AS`; a one-word name gives its first three letters (`acme`: `ACM`). Every ask gets its id from its organization's server when it is filed: the prefix, a hyphen and the next number of the server's counter for that prefix, which gives each number out once. A machine that cannot reach its server, or whose server has no seed for the organization and prefix yet (docs/server.md), files the ask without an id; the card shows its short event id until the pulse gets the number and records it (`of.ask_ref`, docs/events.md). An organization without a server numbers its asks on its one machine. Ids issued before 2026-11-21 stay as they are; two cards that were given the same id keep the suffix that tells them apart, such as `OF-223b`. People and agents cite a
card by its id in chat, cards and summaries; records a program reads keep the full event id. `of registry check`
refuses a prefix that is not 2 to 5 capital letters, and a prefix that two organizations listed on the machine share,
whether set or by default.

## Labels in herdr (2026-11-23, `of_herdr`; the founder, prompt `01a2052f-9cc2`)

A top-level `label:` is the organization's name in herdr when the machine's `orgs.yaml` entry gives no `workspace:`:
the workspace label (and the prefix of unit workspaces, when there is no `short:`). One value in the registry reads the
same on every machine; a `workspace:` the owner set in `orgs.yaml` still wins on his machine (`of org set <org>
workspace <label>|none` changes it there). A system's `label:` (`systems.<id>.label`) is what herdr shows for that
system: the pane token `system`, the tabs `of apply` lays out by system and the tab `of spawn` opens a new pane in. Ids
stay as they are everywhere else (`of who`, records, the guard). The OF team's registry sets both to `of` (the founder:
"make the naming of the organic_framework agents in herdr be of, please"). `of registry check` refuses a `label:` that is `desk`, another
organization's name, workspace label or `short:`, holds `·` (a unit's workspace is `<short>·<unit>`), or is not one word of
at most 32 letters, digits, `.`, `_` and `-`; herdr then shows the name (of_review on PR 570). `of org set <org> workspace` is an agents' command (docs/guard.md G33), so it refuses the
same labels, and also another organization's registry `label:`; a `workspace:` in `orgs.yaml` that clashes all the same
(written by hand or before the check) is named by `of registry check`, and herdr shows the organization's name
(of_server on PR 570).

## Goals (2026-11-07, `of_architect`; the goal tree 2026-11-12)

A top-level `goals:` map: the few outcomes the organization's owner wants, above the works. A goal may be broken into sub-goals, and those into sub-goals again, so the owner sees what the organization works toward, what matters first, and which agents work on each part, not a flat list of works. Goals are the owner's: an agent proposes them, and they enter the registry only with a yes whose ask id each goal records.

```yaml
goals:
  g-revenue:                                  # a root goal; the id, same rule as a work's (illustration only)
    title: "<the outcome, one line, in the owner's words>"
    rank: 1                                   # unique among its siblings (here, the root goals): 1 matters most
    measure: "<how success is seen>"          # free text; required
    metric: null                              # optional: a Studio measure name when one exists
    target: "<the level that counts as success>"   # optional on a root goal
    by: 2026-12-31                            # optional date
    owner: acme_owner                         # who answers for it; usually the organization's owner
    state: active                             # active | achieved | dropped
    decided: <ask id>                         # the owner's yes on this text; required
  g-revenue-orders:
    parent: g-revenue                         # a sub-goal
    title: "<the part of the parent it stands for>"
    drives: "revenue = orders x average order value"   # optional: how it moves the parent's measure
    rank: 1                                   # among g-revenue's sub-goals
    measure: "<its own measure>"              # required
    target: "<its own level>"                 # required on a sub-goal
    owner: acme_storefront-owner              # optional: absent, the parent's owner
    state: active
    decided: <ask id>                         # the yes of the parent's owner on this text
works:
  acme-checkout-retries:
    goal: g-revenue-orders                    # the one goal the work mainly serves: a leaf
```

Rules:
- **A tree, not a web.** A sub-goal names one `parent` in the same organization. A goal with no `parent` is a root.
- **Each node is measured.** Every goal has its own `measure`, and every sub-goal its own `target`. A sub-goal is measured on what the organization controls: a link outside its control is context of its parent, never a sub-goal (Works, "The target's controlled segment").
- **The root in the owner's words.** A root goal's text keeps the owner's own words, in English with their date or prompt id. A draft never replaces them with a metric of its own. Each sub-goal says how it drives its parent (`drives`), and a node the owner questions is reworked or dropped, never kept beside the tree as a goal of its own (the founder's corrections, 2026-11-12, `48d4d90b` and `e9375432`).
- **A measure of an outcome that varies by regime is its expected value across the regimes**, over a stated horizon, with each regime shown. A short window's total is a raw reading, not the measure. When the owner changes a goal, its measures are reworked with it, not carried over (`ba2da5ec`).
- **Few at each level.** More than 7 active root goals, or more than 7 active sub-goals under one goal, is a warning. A goal list is a choice, not an inventory.
- **Works hang on leaves.** A work names one goal, the one it serves most, and that goal is a leaf. A work on a goal that has sub-goals is a warning: attach it to the sub-goal it moves. When the organization has goals or conditions, a work that is not done or parked and names neither is a warning, a question for the owner.
- **The agents on each goal are derived, never written.** A goal's doers are the doers of the works under it, and its owner answers for it. Studio and `of works` show the tree in rank order, each node with its measure, target, works, doers, open asks and progress.
- **Who decides.** An agent never adds, ranks or rewrites a goal without a yes on that exact text, recorded in `decided`. A root goal needs the organization's owner's yes. A sub-goal needs the yes of its parent's owner, recorded the same way: the founder's ask id, or, when the parent is the goal of a unit owner position a person holds, the id of the ask that person answered. Only a person's yes counts: under a goal whose owner position an agent holds, the organization's owner decides. A whole decomposition may be proposed in one ask; each node then records that ask id. The structure keeper writes it.
- **A closed parent closes its branch.** An active sub-goal under an achieved or dropped goal is a warning.
- Asks and declared states reach a goal through their work (`--work`).
- **Why the tree.** The founder asked on 2026-11-12 for a goal broken into sub-goals, and those into sub-goals, with the agents on each, and the tree managed (prompts in `of_conductor`'s session, 11:24–11:25Z; its message `01a1cf84-418b`). A user organization had broken its money target into three factors, one of them a chain of seven links. The decomposition lived only in a prose report, with no measure per sub-goal, and 85 of its 101 works hung on its one flat goal. The practice: a hierarchy of objectives, each with its own measure (Keeney, *Value-Focused Thinking*, 1992), and the actors on each impact (Adzic, *Impact Mapping*, 2012).
- **The checks** (to build, `of_platform` in `of registry check` and `of works`, `of_studio` in Studio, from 2026-11-12): `of registry check` validates the ids; `parent` (an existing goal, no cycle); `rank` (unique integers among siblings); `state`; `decided` (present); `measure` (present), and `target` on a sub-goal; the dates; each work's `goal` (an existing goal), with the leaf and no-goal warnings above.

### Spend per goal (2026-11-12, `of_architect`)

OF shows what each goal, sub-goal and condition costs a month, as a reading. No node carries a budget, and nothing warns, files a card or stops work on its spend.

- **Counting.** As for a delegation's budget (Delegations, "Budget"): fresh tokens (input, cache writes and output, each response once by its message id), and API list-price equivalent (`list_cost_usd`, cache reads included) as a workload weight. Actual cash spend (`cost_usd = api_cost_usd + subscription_usd`) counts only pay-per-token API accounts and pro-rata allocated `monthly_usd` fees configured on flat-rate subscription accounts in `accounts.yaml`; flat-rate subscriptions without configured seat prices report fresh tokens, subscription quota share and clearly labeled API list-price equivalent rather than cash spend. A month is a calendar month in UTC. The spend view keeps each response's `input`, `output`, `cache_read`, `cache_write` and `context` (uncached input plus cache reads and writes); the sums keep the token split and the largest response context (`max_context`), from of_architect's hand-over `f4fb0959`.
- **Attribution: session, position, work, goal.**
  - A response's tokens go to the position whose holder the session was at that moment (`holder.session` and its history).
  - From the position they go to a work: the work it last declared with `of status --work <id>`, until it declares another. An `of ask --work` does not move the attribution: an ask about a work is not the work being done. Without a declaration, they go to its one open work when it is a doer of exactly one; or to the goal when all its open works serve the same goal. Otherwise they are shown as unattributed under the position, which is a prompt to declare `--work`.
  - A goal's spend is that of its works and of its sub-goals; a condition's, that of its works.
- **Where it is read.** Studio and `of works` show each node's spend this month; `of capacity spend` prints it (docs/capacity.md, "Spend per goal").
- **No goal budgets.** Goal budgets were added on 2026-11-12 at the founder's request of 12:54Z (`of_conductor`'s session, prompt `01a1cfd2-af5f`) and withdrawn by him the same day, 16:24Z: "Let's remove the budget for now. I think it can only make things worse while we have no budget problems, so we remove it" (prompt `01a1d092-e53d`; `of_conductor`'s message `01a1d096-3c3a`). A `budget` on a goal or a condition is not part of the schema. A delegation's envelope budget (Delegations) is not a goal budget, and it stays.
- **Why the reading stays** (`of_architect`'s call; his words do not name it): seeing who works on which goal, and what that costs, sets no limit on anyone. It shows where the organization's effort goes, and `--work` makes it exact.
- **The build:** attribution and the monthly sums, `of_capacity` (`bin/of_spend.py`); each node's spend in Studio and `of works`, `of_studio`.

### Conditions (2026-11-12, `of_architect`; asked by a user organization's structure keeper)

A top-level `conditions:` map: what must hold at a level while the goals are pursued, such as the platform's availability, security or compliance. A condition is not a goal. Nothing is gained by raising it past its level, and a breach comes before progress.

```yaml
conditions:
  c-compliance:                               # the id, unique across goals and conditions
    title: "<what is held, in the owner's words>"
    measure: "<how it is seen>"               # required
    level: "<the level held, e.g. no dated duty missed>"   # required
    metric: null                              # optional: a Studio measure name when one exists
    under: g-revenue                          # optional: the goal it is held for; absent, the whole organization
    owner: acme_owner                         # optional: absent, the owner of `under`, else the organization's owner
    state: active                             # active | dropped
    decided: <ask id>                         # the yes of the owner of `under`, else of the organization's owner
works:
  acme-tax-calendar:
    condition: c-compliance                   # a work names one goal or one condition, never both
```

- **A work keeps a condition or moves a goal.** It names one of them. Several works may keep one condition.
- **A condition has no sub-goals and no rank.** More than 7 active conditions is a warning.
- **Studio and `of works` are to show the conditions beside the tree** (with the goal tree, below), each with its measure, level, current reading when it has a `metric`, works and doers. A breach shows above progress.
- **Why.** On a user organization's goal, the founder decided that its platform and security conditions are held at their level and are not goals (ask `2780d584`); its structure keeper reads its compliance works as the same kind (a reading, not the founder's words). Its structure keeper asked how to write them once works must hang on goals (2026-11-12). The practice is to keep health metrics beside the objectives (Wodtke, *Radical Focus*, 2nd ed., 2021).
- **The checks** (to build with the goal tree): ids unique across goals and conditions; `measure`, `level` and `decided` present; `state`; `under` an existing goal; each work's `condition` an existing condition; a work naming both a goal and a condition is a problem.

## Tools (2026-11-11, `of_tools`; method in [`tools.md`](tools.md))

A top-level `tools:` catalogue names the tools the organization's agents may use: MCP servers, plugins and claude.ai connectors. Positions and units name tools from it. OF generates each session's tool configuration from the position's list at every start, whatever Claude account the session runs on (`of_tools.launch_parts`; tools.md §4).

```yaml
tools_mode: add               # add (the default) | enforce
tools_excluded:               # plugins no position starts with, in either mode
  - {plugin: <plugin>, basis: <the owner's ask id or a source>}
tools:
  <id>:                       # [a-z][a-z0-9_-]{0,47}
    kind: mcp-stdio           # mcp-stdio | mcp-remote | plugin | connector | codex-app | codex-plugin | codex-feature
    command: [program, args…] # mcp-stdio
    env: {NAME: value}        # mcp-stdio; names and plain settings only, never a secret value
    url: https://…            # mcp-remote and connector; a plugin's own server, to allow it by URL
    headers: {NAME: value}    # mcp-remote; names and plain settings only, never a secret value
    plugin: name@marketplace  # plugin, codex-plugin
    app: <connector id>       # codex-app: one app of the Codex seat's ChatGPT sign-in
    feature: <name>           # codex-feature: image_generation, web_search, browser_use, computer_use
    credential: {id: <credential id>, env: NAME | file: NAME}   # from the credentials catalogue below
    account_bound: true       # its sign-in lives in one Claude account (always true for a connector)
    default: true             # every position of the organization has it
    acts_as: "…"              # the identity the tool acts as
    scope: read               # read | write | act-as-person, or a list of them
    keeper: <position>        # owns the integration, its credential and its rotation

units:
  <unit>: {tools: [<id>, …]}  # the unit's defaults

positions:
  - name: <position>
    tools: [<id>, -<id>]      # adds to the defaults; -<id> removes one
```

- **`tools_mode`** (2026-11-12, `of_tools`; organic-framework PR 38; tools.md §3) says whether the catalogue is complete. Under `add`, the default, a session gets its profile's portable servers on top of the account's own tools and nothing is filtered. Under `enforce`, `allowedMcpServers` and `enabledPlugins` hold the session to exactly its profile. Set `enforce` only once every position's tools are declared: one catalogue entry, applied strictly, left two keepers moved to another account without two tools their work needs.
- **`tools_excluded`** (2026-11-14, `of_tools`; tools.md §3) names plugins that no position of the organization starts with, whatever its account enables, each with its basis. It works under both modes. `of registry check` validates it, and a catalogue entry for an excluded plugin is a problem.
- A position's tools are the catalogue's `default: true` tools, then its unit's, then its own; `-<id>` removes one given earlier.
- **A tool names its credential by id** from the Credentials catalogue (below), with how the server takes it: `env:` the value, `file:` the path of a temporary file. A credential with a `ref` reaches only the server's own process through `of secret run`; one still kept in a file is read by the server itself, and the command or an `env` value names its path (`~`, `${HOME}` and `$HOME` count as the home; a leading `~`, `${HOME}` or `$HOME` in `env` is expanded at launch). A tool never carries a vault reference or a value. The position must list the credential too.
- **`scope: write`** names the mandate line that needs it, in a comment. **`act-as-person`** (a tool that sends, posts, pays or signs as a person) needs the owner's yes, cited by its ask id in a comment.
- **`account_bound: true`**: the tool works only on the Claude accounts where it is signed in. A move goes only to such an account (`of capacity`).
- **The Codex kinds** (2026-11-20, `of_tools`, docs/tools.md §4b; RFC 0008 §4). They give a Codex position what `plugin` and `connector` give a Claude Code one, which on Codex give nothing.
  - `codex-app` is one app of the seat's ChatGPT sign-in, account-bound to the seat as a connector is to a Claude account.
  - `codex-plugin` is a plugin installed on the seat.
  - `codex-feature` is one of Codex's own tools that reaches past the session's files. Browser use and computer use carry `scope: act-as-person`.
  - Each is off unless the position's profile names it. That includes web search, which no hook sees on Codex (RFC 0008 §4.2).
- `of tools check` (inside `of registry check`) validates: ids, `kind` and the fields it needs, `scope` values, `acts_as`, `keeper` (a position of the organization), each `credential.id` (in the Credentials catalogue), a file credential's path in the command or an `env` value, no secret-shaped value in `env` or `headers`, no `vault` key, an OAuth `mcp-remote` marked `account_bound`, and every tool a position or unit names.

## Plugins (2026-11-11, `of_architect`; docs/plugins.md)

An organization's choices of the outside products that hold its data, so every machine and colleague of the organization uses the same one. A machine's own choices live in `~/.config/of/plugins.yaml`; the organization's win for its data.

```yaml
plugins:
  secret_stores:
    name: 1password          # shipped: 1password | keychain | envfile; designed: bitwarden | vault | aws-sm | gcp-sm | sops (docs/agent-secrets.md §13.4)
    chosen: "29ea1baa"       # the owner's ask id; required
    settings: {}             # the implementation's own settings, never a secret value
```

- **Absent means no product chosen.** For `secret_stores` that means files: credentials under the credential roots, named by `paths` (Credentials, below), until the owner chooses at the first need (docs/agent-secrets.md §13.2).
- **A credential's `ref` names its store** in the store's own form (Credentials, Secret references, below); `of registry check` refuses a `ref` whose store is not the organization's chosen one.
- `chosen` is required: the store is the owner's decision, never a default.

## Credentials (2026-11-11, `of_architect`; from a user organization's structure keeper through `of_server`)

Every agent runs as one OS user, so a file's mode keeps no position from another position's credentials. The guard denied credential files by name and missed some names (`*.header`, `*.password`, until 2026-11-11). A credentials catalogue lets the guard deny by default instead.

```yaml
credentials:
  grafana-viewer:
    paths: ["~/.config/acme/grafana/viewer.token"]   # files on the machine; never a value
    acts_as: "Grafana service account agents-viewer, role Viewer"
    keeper: obs_keeper            # owns its scope and its rotation
positions:
  - name: obs_keeper
    credentials: [grafana-viewer]
```

Rules:
- **Default deny under the organization's credential roots.** The root is `~/.config/<org>/` unless the registry names its roots in a top-level `credential_roots:` list. An organization whose id is `acme`, for example, may keep its files under `~/.config/acme-inc/`.
  - **An unlisted root** (a user organization's request, 2026-11-24; `of_architect`'s yes): a `credential_roots` entry may be a mapping `{path: ~/…, unlisted: true, keeper: <position>}` beside plain path strings. Under it the guard also denies listing, `stat` and name searches (`ls`, `stat`, `file`, `find`, `tree`, `du`, `fd`, the Glob and LS tools, and interpreter code's directory calls) to every position but that keeper; a recursive one from a folder above the root counts too. Reading and using stay as below, and running a program there by its path is a use: allowed to the positions that list the credential naming it, and to its keeper. `of registry check` refuses an unlisted root without a keeper, or with a keeper that is no position of the organization (docs/guard.md G43).
  - A root holds credentials only. When a folder also holds working files (worktrees, environments, logs), the registry names its credential subfolders as roots, not the whole folder, or the organization moves the working files out.
  - `~/.config/of/` is the platform's configuration, not an organization's root. The guard's name rules cover it (docs/guard.md G1).
  - A position may read or use a file there only when it lists a credential whose `paths` match the file. The credential's keeper may too.
  - Using a file includes passing its path to a command, for example `--kubeconfig`, `ssh -i` or `curl -H @file`.
  - A file under a root that no credential names is denied to every position. The guard reports it to the structure keeper as an undeclared credential.
- **Paths outside the roots**, for example an SSH key under `~/.ssh`, are protected only where a credential names them. Each is denied to the positions that do not list it.
- **A credential is listed only by positions of its own organization.** Another organization's roots are denied the same way.
- **Names, paths and references only.** The catalogue never holds a value. A credential kept in the organization's store is named by its secret reference (below); one kept in a file, by its `paths`.
- **Secret references** (2026-11-11, `of_server`; [`agent-secrets.md`](agent-secrets.md), agreed by `of_architect`, msg `01a1cab8`; stores from hand-over `3512db81`, code 1f41b60 and f3f22ad):
  - `ref` (docs/agent-secrets.md §13): where the credential's value lives, as `<store>://<path>` in the form of the store the organization chose (`plugins: {secret_stores: {name, chosen, settings}}`, Plugins above), never a value. The forms OF ships:
    - `op://<org>-<system>/<item>/[<section>/]<field>`: 1Password's own secret reference (store `1password`), which `op read` and `op run` take as it is; its vault must be one of the organization's, in plain ASCII (`acme-obs`, `acme-k8s-read`): a reference allows letters, digits, `-`, `_`, `.` and spaces, and any other character needs an ID;
    - `keychain://<service>/<account>`: a generic password in the macOS keychain (store `keychain`), only for a solo owner on one Mac, since it keeps no position apart;
    - `envfile://<NAME>`: a name in a lab's env file, the choice's `settings.path` (store `envfile`), never for real credentials.
  - `rotate_days`: how often its keeper rotates the value; 90 when absent.
  - A credential needs `ref`, `paths` or `keychain`; `ref` and `paths` both while its value moves from a file into the store.
  - The organization's broker serves a `ref` to the holder of a position that lists or keeps the credential (`of secret run`; docs/server.md, `POST /v1/secrets/use`), read with that position's own identity in the store.
- **`custody: true`: a key the agents' home never holds** (2026-11-18, `of_architect`; from `of_server`'s review of the agent host plan, message `01a1efa4-fddf`). A credential whose use moves money or signs for the organization (a wallet's or an executor's private key, a payment or banking API key) is marked `custody: true` by its organization's structure keeper, with its security keeper. Such a credential is never to be copied into the agents' OS user's home, and on a host with users per organization it lives only under that host's custody user (the agent host plan's order). The mark is the record of which keys these are. `of capacity carry` copies no credential root (credentials move only through their own committed process, docs/capacity.md), and it also leaves out any custody file it meets, naming it (hand-over `a1bde073`; its pull request 339). **A copy of a credential root to another machine** (the agent host plan's credential step, a committed script the owner runs in a plain terminal) copies only the files a credential without `custody` names (2026-11-18, from a user organization's structure keeper, message `01a1efad-d729`). A file under a root that no credential names is denied to every position anyway (default deny, above), so copying it serves no position and only moves risk; it stays behind and is listed. **No tool does this yet.** Until the copy script does it, an organization's root is copied only with its structure keeper's yes, and the keeper may hold it back until the script exists; when it gives the yes, it hands the person running the copy the list of files to copy (those its non-custody credentials name), and nothing else is copied.
- **Keychain items no agent reads** (2026-11-12, `of_server`; agreed by `of_architect`, msg `01a1cf8e`; docs/guard.md G20): `keychain: [<service>, …]` names generic or internet passwords in the owner's macOS keychain that only the owner's own programs read, such as a launchd job (a user organization's backup keys; the founder's yes said keys do not reach agents, ask `f86a710c`). Each entry is a keychain service name, or a prefix of at least four characters with a trailing `*`. No session may name one in a `security` call or in interpreter code, whatever position it holds, so no position lists such a credential; its `keeper` still owns its rotation.
- **What it is and is not.**
  - The guard stops accidents and use by the wrong position. It does not stop a process that wants the file, because every session runs as the same user.
  - `of spawn` writes the same lists into the session's own Claude Code deny rules (`permissions.deny`, `Read` and `Edit` of each path; `bin/of_spawn.py` `deny_rules`), in a settings file under the state folder passed with `--settings` (`spawn/<session>.settings.json`, mode 600). A file, because a fresh pane's shell takes at most 1,024 bytes a line and 26 paths made a 4.9 KB command line. Each layer switches with the guard's own (G14), so the two deny together:
    - once `of_credentials.MODE_NAMED` is `deny`, every credential the position neither lists nor keeps;
    - once `of_credentials.MODE_ROOT` is `deny`, the whole of each root the position uses nothing under: another organization's roots, and its own when it lists nothing there.
    - While a switch warns, its layer writes nothing (the first user organization's root is also its working folder).
    - Claude Code checks a deny before the permission mode, so the rules hold under `--dangerously-skip-permissions` too.
    - They also cover the file commands Claude Code recognizes in Bash (`cat`, `head`, `sed`, redirections). They do not cover a script that opens the file itself.
    - A deny beats an allow in Claude Code, so a root the position uses a file under cannot be denied with that file carved out. That part stays with the guard (G14).
    - Moves and resumes (`of capacity`) do not write these rules yet.
  - The real boundary is a separate OS user per organization or per position. That is the always-on agent server's design (`of_agent-server`).
- **Source practice:** least privilege and fail-safe defaults (Saltzer and Schroeder, "The Protection of Information in Computer Systems", Proc. IEEE, 1975; NIST SP 800-53 Rev. 5, AC-3 and AC-6).
- **`of registry check` validates the catalogue:**
  - credential ids;
  - each credential's `ref` or `paths`. It refuses a `ref` of a store OF does not know, a `ref` when the organization chose no store (the credential is then a file, `paths`), a `ref` of another store than the chosen one, a `ref` the store's own parser refuses, a container that is not the organization's (`<org>-<system>`) for a store that keeps positions apart, and two credentials naming one item; `rotate_days` is a whole number;
  - that each keeper and each position that lists a credential is a position of the organization;
  - that no two credentials claim one path;
  - that `credential_roots` is a list of paths under the home directory;
  - that each `keychain` entry is a service name or a prefix with a trailing `*`, and each `protected_code` entry a path the guard can hold (below).

  `of_server` builds the check and the guard rule (docs/guard.md), with a replay of recent sessions before the deny goes live.

### Protected code (2026-11-12, `of_server`; agreed by `of_architect`, msg `01a1cf8e`; docs/guard.md G21)

Code that runs with an organization's secrets, such as a launchd job and the scripts it starts, is listed in a top-level `protected_code:`. No agent session writes, removes, moves or changes the mode of anything under an entry.

```yaml
protected_code:
  - "~/Library/Application Support/acme-backup/bin"   # the scripts the job runs
  - "~/Library/LaunchAgents/com.acme.backup.*"         # the job's own definition
```

- **Path form.** Each entry is an absolute path or one that starts with `~/`, `$HOME/` or `${HOME}/`, at least two folders deep (never `/` or the home folder itself), because such jobs live outside the repositories. The home is the home of the user the guard runs as. An entry may be a folder (everything under it), a file, or a glob (`*`, `?`, `[…]`), matched against real paths, so a link in a path does not get around it.
- **How a change reaches it.** Only from a commit of the organization's repository that its reviewer approved: the owner applies it in a plain terminal, or runs an installer that copies the files out of that commit (`git show <commit>:<path>`), never out of a working copy. The guard does not see what a program writes, so an agent that runs an installer writes through it. Either the owner runs the installer, or an organization rule (Grants below, docs/guard.md O) names the one position that may.
- **A worktree agents fast-forward** (2026-11-17, `of_server`; announced to `of_architect`; a user organization's structure keeper, msgs `01a1ea84-a0f4` and `01a1ea97-b59d`, on the founder's question why agents ask him to fast-forward such a tree). An entry may be a mapping: its `path`, and `ff:` naming the GitHub `repo` (owner/name) that vouches, the `branch` the target must be on, its human set: `human` (paths in the tree, not globs) and `human_lists` (files in the tree that name more paths, one or more per line; a list that is a link is refused), and, optionally, `checks`, the required checks' names when the branch protection cannot be read with the agents' access. With no `gh` on its PATH, the command reads GitHub with no credentials, which answers for a public repository only and never shows the branch protection, so such a mapping names `checks`. Agents then move it with `of protected ff <path> --to <commit>` (`bin/of_protected.py`): only to a commit already in the repository (the session fetches it; the command fetches nothing) that fast-forwards it (read from the commit objects the command hashes itself, never through grafts, replace refs or the commit graph), that GitHub shows, for the registry's `repo` and never one read from git's configuration, as a merged PR's merge commit into `<branch>` that the branch still holds, with every required check green, counted from check runs alone and only on success (a commit status may be posted by anyone who can write the repository; with the check's app when the branch protection names one), in a tree with no change of its own whose git folder and config belong to the user running it and whose configuration names no hook (`hook.<name>.command`, which git 2.54 and later run whatever `core.hooksPath` says; read before the checks and again right before the checkout, and a configuration it cannot read refuses), with no two paths in the target that differ only in case, and only when no human path changed. Paths are compared without case or Unicode form, every path a list names is read as written (a top-level name, a folder with or without its /, a path with a space), and any human entry covers itself and everything under it. git runs with no global or system configuration, no replace objects, submodules never ignored in a diff and never recursed into, and the status and the checkout with every filter driver the repository's configuration names (read from its key names alone) and the attributes file off, under a lock and only if HEAD has not moved; the status never reads a submodule's work tree, so nothing its own configuration names runs. The command reads the commit and every tree of HEAD and of the target itself, from the root down, and hashes each, and every blob either checkout would write (each changed path's, each human path's, every `.gitattributes` and `.gitmodules`), since git checks only the root tree as it reads it, not the trees below it or the blobs; the changes, the lists and the links come from those verified trees. It then checks out from a private object folder holding only those verified objects, with no alternates, so from the check on git reads nothing from the repository's shared store, where a program on the same OS user could swap an object (`of_architect`'s fourth pass on organic-framework PR 306: a tree swapped while GitHub was asked, and a move back that wrote a swapped HEAD blob). The checkouts run with sparse checkout off, and a human path the index leaves out of the work tree or marks unchanged (skip-worktree, assume-unchanged) is refused. After the checkout the whole index must be the verified target, and every file it wrote and every human file must hash on disk to the target's ids, a missing human file never excused; otherwise it moves back from the same private folder and checks the index and those files against HEAD's verified trees, saying plainly when the tree is not as it was (`of_secrets-review` and `of_architect` on organic-framework PR 306). A file the checkout did not write and no human path covers is not hashed on disk: the status before it found the tree clean. What the command proves is the tree it wrote, when it wrote it: on one OS user a program an agent starts can still write the tree's files, its index or its refs afterwards (G21's known limit); the boundary is the tree owned by another OS user. The lists are read at the tree's HEAD and at the target and united, so a fast-forward cannot shrink its own set. The owner always keeps (`of_architect`, msg `01a1eaa7-2645`): every `.gitattributes` and `.gitmodules`, a submodule pointer, the lists themselves, a human path's change of any kind (content, mode, deletion, a rename read as a deletion and an addition), and a link added or changed anywhere that points at a human path or a folder holding one. It fails closed: a list that cannot be read at either commit, GitHub not answering, or no required check known (neither the branch protection nor `checks`) leaves the fast-forward the owner's. **The human set is the organization's to keep, by its security keeper**: the closure of what the programs that reach the secret run, source or read; a file one of them uses that the set does not name is a hole the command cannot see. Anything else stays the owner's, as for a string entry. `of registry check` checks the mapping. The registry that names `ff:` and its human set is written by agents, as `protected_code:` itself is: G21's limit stands beside this field. For the same reason the command refuses to run through sudo or su, or as root, until that mode reads its registry and its gh from where the caller cannot write; on Linux a login uid other than its user's counts too, since a caller can clear sudo's variables (`sudo -u <user> env -i …`; of_agent-server, 2026-11-22); the event's position is the session's own, never one named on the line. Every machine of the organization needs OF at this version or later: an older guard reads only string entries and leaves a mapping entry unprotected. And "a merged PR with its required checks green" is not "reviewed by a person": a workflow on a pushed branch can post a passing check under the Actions app; only the branch's required reviews say that, and the human set is why the owner keeps the changes that matter.

```yaml
protected_code:
  - path: "~/acme/.worktrees/vault-main"
    ff:
      repo: acme/vault
      branch: main
      human: [scripts/vault.sh, scripts/vault-layout.tsv]
      human_lists: [scripts/run-allow.tsv]
      checks: [unit]
```

- **The owner's list instead of the registry's** (2026-11-22, `of_server`; agreed by `of_architect`; moved by `of_review`'s review of PR 546). On a machine where an organization's registry follows its agents' pushes (the agent host, by the founder's choice on card OF-266), a push could change what vouches for the code the guard runs. So the owner may list `protected_code:` in an organization's entry of `~/.config/of/orgs.yaml`, the owner's file (docs/guard.md G33). Once he lists it for any organization on a machine, those lists alone vouch there: `of protected ff` reads no registry's `ff` entry on that machine. The key's presence decides, and anything but a list counts as none. An entry with no `name:` is named after its path's folder. G21's denials keep the listed paths too. Where no organization's entry lists it, the registries' entries vouch as before. On the agent host, the owner's sitting writes the live checkout's entry there (its repository, branch, checks and human set).

## Grants (proposal, 2026-11-05)

Status: **v0, accepted** by `of_architect` (2026-11-05), after RFC 0001 §5.0. Code: `bin/of_grants.py`, tests `tests/test_grants.py`. Issue and revoke with `of grant issue|revoke --org …` (tenant only: it signs with the tenant key and refuses a grant whose delegation chain does not verify); `of registry check` verifies every grant and its chain; of-server answers `POST /v1/grants/verify`. Grants are what a position may do, at which autonomy tier. The guard (bounds), the relay (relayed authority), cross-organization messages and automatic changes all read them from here. Authority is never read from message text.

### Where they live

- `registry/grants.yaml` in the repository of the **subject's** organization. A grant across organizations (for example, a position allowed to message another organization) lives with the subject and names `to_org`. The receiving organization's guard reads the issuing organization's grants through the same `orgs.yaml` list.
- **A reply needs no grant** (2026-11-09, `of_architect`, on `of_server`'s proposal). A reply goes through without one when all of these hold:
  - its `reply_to` names a message from the other organization to the replier, at most 7 days old and not expired or failed. One still queued for the replier counts: its holder reads it with `of inbox --mine` before the relay marks it delivered (2026-11-18, `of_server`; docs/server.md, `POST /v1/messages`);
  - when the two organizations' servers differ, the replier's server never saw that message: the reply then names one whose header its sender's machine kept on the sender's server, at most 7 days after the header came. A header has no delivery state, so "not expired or failed" is not checked on that path (2026-11-23, `of_server`; `of_architect`, msg 01a206a9-0644; docs/server.md, `POST /v1/messages/sent`). A moved message's new receiver cannot reply on that path;
  - it goes only to that message's sender.

  Such a reply carries no authority: the relay marks it as a reply and resolves no grant in it. It cannot start a new thread with any other position.
- Grants are append-only in practice. A grant is revoked by adding `revoked`, never by deleting the entry, so the history stays in the file and in the event log.

### Shape

```yaml
grants:
  - id: g-2026-11-05-001             # unique within the organization; referenced by events and messages
    subject: of_platform             # the position the grant is for
    issuer: tenant                   # tenant, or a position that holds a grant to issue grants of this scope
    tier: act_and_report             # observe | propose | act_with_approval | act_and_report
    scope:                           # every listed dimension must match; an omitted one is unrestricted
      tools: [Bash, Edit, Write]
      repos: [~/organic-framework, ~/organic-framework-build]
      paths: ["~/organic-framework/**"]
      hosts: []                      # ssh / kubectl targets; empty = none
      systems: [organic-framework]   # resolved through the system map
      commands: ["git *", "python3 *", "herdr *"]   # shell patterns, heuristic (RFC 0001 §5.7)
      to_org: null                   # set for grants that cross an organization boundary
      to_positions: null             # optional, with to_org: the positions it may write to, '<org>:<position>' patterns
                                     # (fnmatch), e.g. [organic-framework-build:of_platform]; absent = any position in to_org.
                                     # The relay checks it (of_server, 6635d94); `of send` picks such a grant only for a
                                     # matching target (2026-11-06, the founder's 22ed05e1)
      data: [finance]                # owner-only data classes: observe reads, act_* writes (events.md, Finance facts); omitted = none
    expires: 2026-12-05T00:00:00Z    # optional; absent = standing until revoked
    counter: null                    # optional: the number of uses allowed (ontology E.16)
    effect: allow                    # allow | deny
    critical: false                  # true: the guard fails closed for this grant; on a deny, it is decisive
    provenance:
      kind: standing                 # standing | per_step | relayed
      chain: []                      # for relayed: the event ids of each hop, back to the issuer
      source: "founder in chat, 2026-11-05"
    note: "build and test the of CLI"
    revoked: null                    # or {at, by, reason}
    signature: "ssh-ed25519:U1NIU0lH…"   # SSHSIG over the canonical JSON of every field except `signature`
```

**Contacts** (2026-11-11, `of_server`; docs/guard.md G16). `scope: {contacts: ["<one e-mail address or one host>"]}` on an allow grant the tenant issues to one position lets that position contact that one regulator or authority, which the guard otherwise denies. Exactly one contact per grant, never `subject: "*"`, never on a deny; another address at the same authority needs its own grant. Issued after the founder's yes on an `of ask`, which the grant's `note` names.

**Credentials, for break-glass** (2026-11-11, agreed by `of_architect`, msg `01a1cab8`; [`agent-secrets.md`](agent-secrets.md) §5.6). `scope: {credentials: [<one credential id>]}` on an allow grant the tenant issues to one position, with `expires` at most 24 hours after it is issued, lets that position use that one credential through the broker although it does not list it. Exactly one credential and one position per grant, never `subject: "*"`, never on a deny. **Not built yet**: until it is, the broker refuses such a use.

**Keepers** (2026-11-19, `of_server`; agreed by `of_architect`, msg `01a1f066-128f`; docs/access.md §4). `scope: {keepers: ["<keeper>:<access>"], limit: {per_call: {amount, unit}, per_period: {amount, unit, period}}}` on an allow grant the tenant issues to one position, with `expires` (the expiry the owner chose on the card), lets that keeper serve that one line of its list, a money or production line, to that position. Exactly one line per grant, never `subject: "*"`, never on a deny; `limit` only beside `keepers`. The line's limit must be within the grant's in every part (amount, unit, period alike), so the grant bounds the line; a narrower limit attenuates and a wider one does not. The keeper checks it (`bin/of_keeper.py`).

**Authorities** (2026-11-11, `of_architect`; docs/guard.md G16). An organization lists the regulators and authorities it answers to (where it is licensed, its tax office) in a top-level `authorities:` list of its registry, reviewed by its structure keeper like the rest of its structure:

```yaml
authorities:
  - name: Free-zone licensing authority
    contacts: [licensing.example, officer@mail.example]   # hosts (a host covers its subdomains) or e-mail addresses
    evidence: "trade licence 123"                     # the licence or record that makes it this organization's
```

G16 treats every listed contact as an authority for every session on the machine, beside government domains and the framework's own list (`bin/rules/authorities.txt`, `of_server`'s data). `of registry check` validates the shape: a name, a non-empty list of hosts or e-mail addresses, and evidence.

### Rules

- **Signature.** An Ed25519 signature in OpenSSH's SSHSIG format (`ssh-keygen -Y sign`, namespace `of-grant`) over the canonical JSON (sorted keys, no whitespace) of the entry without `signature`. The private key is the tenant's grant key. Since `of grant rekey` (the founder, ask `0fd223f2`, 2026-11-11) it lives only in the owner's 1Password, and `of grant issue|revoke` signs through 1Password's SSH agent, which asks for Touch ID (`ssh-keygen -Y sign -f <pinned public key>`, the private half held by the agent); `of grant` refuses to sign from an agent's session or a service. Until then it was a file (`~/.config/of/grant_ed25519`), which `rekey` removes after re-signing every grant. The legacy HMAC signature is no longer trusted. Verifiers trust only **pinned** public keys: the tenant's own `.pub` on the client, `trusted_grant_keys` in each server's `server.yaml`. A public key listed in an organization's repository is never a trust anchor, because anyone who can write to the repository could add one. A server can therefore verify a grant but never forge one. **Legacy:** `hmac-sha256:` signatures (HMAC under `HMAC(master, "of/grant/v1")`) stay valid until re-signed, but only where the master key is present, i.e. on the tenant's machine; servers outside it hold no master. The secret tags of RFC 0002 use a separate key, `HMAC(master, "of/secret/v1")`, which grants no authority; a server outside the tenant's machine gets only that derived key (`of server export-secret-key`).
- **Validity.** A grant counts only if its signature verifies, it has not expired, it is not revoked, and its counter is not exhausted. `of registry check` reports invalid grants; an unsigned or tampered entry is never authority. A grant past its `expires` ended normally: the check warns that it may leave the file and does not fail, and an issued grant missing from the file is not reported once its `expires` has passed (a user organization, 2026-11-14).
- **Effect.** A grant allows by default; `effect: deny` makes it a denial at its scope. A non-critical deny takes part in the ordinary order: the more specific grant wins, and at equal specificity a deny is more restrictive than any allow. Only `critical: true` on a deny overrides everything it applies to.
- **Matching** (not "the most permissive wins", which is creeping privilege). For an action, among the subject's valid grants that apply:
  1. a critical deny always wins;
  2. otherwise the **most specific** scope wins: the longest literal match by repository, path, command and the other dimensions, as in routing and firewall rules;
  3. between equally specific grants, the **more restrictive** wins (deny, then observe, propose, act with approval, act and report).
  No applicable grant means "missing grant" (`of.mandate_check` with `decision: escalate`; the mandate router routes, it does not block, RFC 0001 §5.7). A broad grant therefore never overrides a narrow restrictive one.
- **Delegation is attenuation only** (as in capability systems: macaroons, UCAN). A position may issue grants only under a grant whose scope includes `grants: {depth: N}`, the right to issue. A derived grant:
  - stays within the issuer's scope in every dimension the issuer limits;
  - has a tier no higher than the issuer's;
  - expires no later than the issuer's grant;
  - carries provenance as a chain back to the tenant.
  The issue right itself is delegated only while `depth` allows it, 1 unless stated otherwise. In ontology terms, a unit's owner, possibly an agent, divides the envelope it received from above, within the unit's risk appetite. `of registry check` verifies each chain.
- **Relayed authority.** A message that claims authority carries a grant id. The platform resolves it and annotates the message as verified or as an unverified claim before the receiving agent sees it.
- **Events.** `of.grant_issued` and `of.grant_revoked` carry the grant id, subject, issuer, tier, scope digest and expiry. Uses of counted grants are `of.mandate_check` events with the grant id.

### Organization rules (2026-11-09, `of_architect`)

An organization's own policy on what its positions may run ([`guard.md`](guard.md) §O) is a set of **deny grants** in its `registry/grants.yaml`. It is never a separate unsigned file: a rule that the positions it limits can edit is not a rule. A user organization asked first (its structure keeper through `of_server`, 2026-11-08).

```yaml
  - id: g-2026-11-09-001
    subject: "*"                       # every position of the organization, and its sessions without a position
    except: [runners_keeper, runners_coordinator]   # signed with the grant, so an exception cannot be added by hand
    issuer: tenant
    tier: observe
    effect: deny
    critical: false                    # false: the guard warns; true: it denies
    scope:
      kubectl: {verbs: [exec, cp, attach, debug, port-forward], namespaces: [runners-jobs]}   # the O1 matcher's keys
    note: "Runner work goes only through the runner gate (founder, ask ac3b43dc, 2026-11-06)"   # shown to the agent
```

- **Subject set.** `subject: "*"` with `except:` applies to every position of the organization except those listed, and to its sessions without a position (they get no exception).
- **Scope `kubectl`.** It is only for a deny: its matching errs toward a match (a kind held in a variable, a call with no `-n`), so on an allow it would widen what is allowed, and `of_grants` refuses it there. It takes the O1 matcher's keys: `verbs`, `pods`, `namespaces`, `kinds`, `admin`. Every key given must match.
  - **`kinds`** (2026-11-14; a user organization's signing-key Secrets, msg `01a1d7ac-c34b`; `of_architect`'s conditions, msg `01a1d7b2-a99a`). It lists resource kinds, folded on both sides: `secret`, `Secret`, `secrets.v1` and `secrets.v1.` are all `secrets`. Only a version and a group of the API's own are stripped, so a custom resource keeps its group: `externalsecrets.external-secrets.io` is not `secrets`. `of registry check` warns of a kind it cannot fold, because a typo would make a rule that matches nothing.
    - A call's kinds: `get --raw <path>` takes its kind and namespace from the path, read as the API server reads it (decoded, normalized, a legacy `watch/` dropped), and a path held in a variable is `unparsed`; `get all` is the kinds it lists, and Secrets are not among them; `run`, the verbs into a pod, and a pod verb on another kind's name (`logs deploy/x`, `port-forward svc/x`) are `pods`; `create token` is `serviceaccounts`. A kind held in a variable or read from a file (`-f`, `-k`) counts as a match.
    - **What `kinds: [secrets]` does not cover.** Reading a mounted Secret through `exec`, and `kubectl proxy` followed by `curl`. Each needs its own deny: the pod verbs on the pods that mount the Secret, and the verb `proxy`.
  - **`namespaces`** matches a namespace named with `-n` or in a `--raw` path. It also matches `-A`, and a call that names none, which relies on the kubeconfig's namespace: the guard neither knows nor reads that. The exception is a call whose kinds are all cluster-scoped (nodes, namespaces, …). A false warning costs the agent one `-n`, and the matched text says so.
  - `allow_exec` (2026-11-11) lists the execs that stay out of the rule: `[{argv: [/usr/sbin/sshd, -i], pods: [runner-0]}]`, the exact command after `--`, into a pod matching `pods` when given.
- **Scope `ssh`** (2026-11-14; O3 in docs/guard.md; a user organization's interim control for a shared agent SSH key, msg `01a1d7b4-ac9f`; `of_architect`'s conditions, msg `01a1d7bd-cd8c`). `{hosts: [names or globs]}`, on a deny only, for the same reason as `kubectl`: its matching errs toward a match, so on an allow it would widen what is allowed. A grant scopes one of `kubectl`, `ssh` or `cli`; a subject `"*"` deny takes any of them.
  - **What it matches.** `ssh`, `scp`, `sftp`, `rsync`, `mosh`, `sshfs` and `autossh`, their options read the getopt way (`-4vJ jump`, `-vp 22`, `-avze '…'`): the destination, every `-J` or `ProxyJump` hop, `-o HostName=`, each word of `-o ProxyCommand=`, `-W`'s host, every remote argument (`host:path`, `[v6]:path`, `host::module`, `ssh://`, `sftp://` and `rsync://` URLs), and the ssh command of `rsync -e`, `mosh --ssh` and `sshfs -o ssh_command`. Hosts compare case-insensitively. A destination held in a variable or a `$( )` counts as a match wherever its literal parts can fit a listed host, aliases in the config included: `agent-$h-node` is `agent-*-node`, which `us` never fits, and a bare `$h` fits any (a user organization's replay, msg `01a1d7c9-9bc8`).
  - **Aliases are folded without running ssh.** The guard reads the `Host` and `HostName` lines of the ssh config in effect (`-F` when given, else the user's own and the system's, `Include` followed) and matches the typed name or the `HostName` its first block gives. It never calls `ssh -G`, which runs the config's `Match exec` commands, so `Match` blocks are not evaluated. A block's `ProxyJump` and `ProxyCommand` count as jumps, as `-J` does. A config the guard cannot read (a FIFO given to `-F`, an `Include` that is no plain file), or one with a `Match` block that sets `HostName`, `ProxyJump` or `ProxyCommand`, makes the call a match: the guard cannot tell where it goes. List each host's alias with its real hostnames and IPs.
  - **`allow_jump`** (2026-11-14; a user organization's platform owner allows one position one exact jump through a denied gateway, msg `01a1d7d4-ed7a`; `of_architect`'s shape and conditions, msg `01a1d7da-a30e`). `[{via: [hosts], to: [host:port], positions: [p]}]` in the same signed scope; on a subject `"*"` deny every entry names its positions, so one grant states the whole policy and no paired grant can lapse into a full exception. A call stays out of the rule for such a position only when every contact with a listed host is a jump from a `via` to exactly one `to`: `to` is the hop right after `via` (`-J gw,b target` is gw to b); both are compared by the name ssh connects to (a ProxyCommand's hops under its own `-F` config), so list a gateway in `via` by its `HostName`: a `-J` hop's `HostName` from the folded config, never the alias typed, and a `-W` target as written, since the gateway resolves it (`%h` the destination's `HostName`); its port the hop's own `:port`, else the folded config's `Port`, the destination's `-p`, else 22 (`of_secrets-review` on organic-framework PR 157). A ProxyCommand counts only in its `ssh … -W <to> <via>` form (`%h:%p` the destination). On any doubt the call stays in the rule: a host or port in a variable, another ProxyCommand, `-o HostName`, any forward on the call (`-L`, `-R`, `-D`, `-W`, `-O`, before or after the host, or `LocalForward`, `RemoteForward`, `DynamicForward` from `-o` or the config), which rides the allowed jump past it, a `LocalCommand` with `PermitLocalCommand`, a hop that its config sends through a jump of its own, mosh or sshfs.
  - **What it is.** It only reminds cooperative Claude Code sessions. No other harness is guarded; git (`git clone ssh://…`, `GIT_SSH_COMMAND`), ansible and every other program that runs ssh itself are not seen; and the key still works from anywhere on the machine. What holds is a restriction on the host side: per-position keys, or `from=` and principals on the hosts.
- **Scope `cli`** (2026-11-14; O4 in docs/guard.md; a user organization's request after its agents ran AWS calls under the founder's personal SSO session, msg `01a1db4f-f9f0`; `of_architect`'s conditions, msg `01a1db57-17f9`). On a deny only. A grant scopes one of `kubectl`, `ssh` or `cli`. It is not the `commands` dimension above, a list of shell patterns on an allow.
  - **`names`**: bare command words. **`env`**: variable names whose assignment on the command line counts. **`code`**: module names whose import in interpreter code counts. At least one of the three.
  - **`allow`**: `[{positions: [p], tool?: a listed name, argv?: [words], options?: {--option: [values or globs]}}]`, each entry naming its positions and either `argv`, the call's first words, or `options`, every one of which the call must carry with a listed value, anywhere on the line. It is signed with the grant, so an exception is a new grant. `env` and `code` matches have no allow.
  - **`match`** (2026-11-16; a user organization's request, msg `01a1e243-1387`; `of_architect`'s shape, msg `01a1e245-c3a5`): `[{tool?: a listed name, words?: [alternatives], options?: {"-o|--option": [values]}}]`, a deny on some calls of a tool instead of the tool. Entries are alternatives; every key of an entry must fit.
    - `words` is an ordered subsequence of the call's words that are not options, each a set of alternatives with `|` and globs. It is a subsequence, not leading positions, because the guard does not know which of an arbitrary tool's options take a value: an option's value anywhere on the line never shifts it, and a word naming several targets (`uninstall a b`) still fits. It errs toward a match, as a deny must, so a read-only call with the same words (a diff plugin's `diff upgrade …`) matches too; list that in `allow`.
    - `options` reads each listed spelling anywhere on the line (`-n v`, `-nv`, `-n=v`, a short cluster ending in it, `--namespace v`, `--namespace=v`, an abbreviation of a long one). `''` stands for not given, which a tool that falls back to an environment variable or a config file needs: an inline variable is not given on the line.
    - A value in a variable, a `$( )` or a shell glob fits where its literal parts can, as for `ssh`: a doubt matches. Only the first word an entry names (the subcommand) must be literal: one that only a variable fits is recorded, never denied, as a command word held in a variable is, since otherwise `helm get $R` reads `$R` as `upgrade`. For that word alone a literal set on the same line counts (`S=upgrade; helm $S …`), where a wrong reading only drops a record; a release or an option value in a variable stays a doubt, whatever the line assigns.
    - The organization lists the tool's aliases for a subcommand (for helm: `uninstall|un|delete|del`).
    - A grant with `match` names commands only: no `env` or `code`, so one grant reads as one rule. `allow` entries stay its exceptions. `of registry check` refuses the mix, a `tool` that is not in `names`, and an entry with neither `words` nor `options`.
    - What it does not see, beyond what O4 does not see: a tool's front-end that runs it (helmfile), a GitOps controller, a script or a make target that runs it, and a direct change to the resource the rule protects (`kubectl edit` of it, which a `kubectl` grant can name). The boundary for a resource that must not change is in the cluster: an admission policy or RBAC on it, which is the organization's to set.

    ```yaml
    scope:
      cli:
        names: [helm]
        match:
          - tool: helm
            words: ["upgrade|rollback|uninstall|un|delete|del", "orders|billing-*"]
            options: {"-n|--namespace": [prod, ""]}
    ```
  - **The organization picks its list.** For a cloud account, it names the CLIs that run on the same default profile through the provider's SDK, which a cooperative agent blocked on one reaches for next: for AWS `aws`, `terraform`, `tofu`, `terragrunt`, `pulumi`, `cdk`, `sam`, `eksctl` and the SSO helpers. Its `note`, shown to the agent, says where that work goes now, so the agent does not route around the rule.
  - **What it is.** A tripwire for cooperative Claude Code sessions under one OS user (O4 lists what it does not see). The boundary is a separate OS user per position, or a CI role with nothing on the machine.
  - Example, a user organization's draft (warn first; `critical: true` by a later grant once the replay shows the flows have moved):

    ```yaml
    scope:
      cli:
        names: [aws, terraform, tofu, terragrunt, cdk, sam]
        env: [AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_SESSION_TOKEN, AWS_PROFILE, AWS_DEFAULT_PROFILE]
        code: [boto3, botocore, aws_cdk, "@aws-sdk"]
        allow:
          - {positions: [storage_keeper], tool: aws,
             options: {--profile: ["r2-*"], --endpoint-url: ["https://*.r2.cloudflarestorage.com"]}}
    ```
- **Mode.** A non-critical deny warns: the agent sees `note` and the call runs, recorded as `of.mandate_check`. A critical deny denies. A rule starts in warn. It moves to deny with a new grant and the revocation of the old one, once the replay shows that the live flows have moved.
- **Only the tenant issues and revokes them, in a plain terminal.** Today `of grant` says "tenant only" but does not check who runs it. The guard therefore denies, from every agent session, as a critical framework rule:
  - `of grant issue` and `of grant revoke`;
  - any tool write to a `registry/grants.yaml`.

  Rules are structure (acc-v0 row 9). The structure keeper proposes the exact `of grant issue` command. After the owner's yes, it files the command as a task for the owner's hands.
- **A deny ends only by a signed revocation.**
  - The guard keeps the deny grants it has verified. It keeps applying one that disappeared from the file without a `revoked` entry, and reports it.
  - `of registry check` reports a grant issued (`of.grant_issued`) and not revoked that is missing from the file.
  
  Deleting the entry therefore does not lift the rule.

### Passkey revocations (2026-11-12, `of_server`; docs/remote.md §6)

A passkey enrolled to approve diffs from a phone is revoked in either of the two ways docs/remote.md §6 step 6 allows. The owner signs a record under `passkey_revocations:` in the organization's `registry/grants.yaml`, `{kind: passkey_revocation, org, credential, issued_at, signature}`, with the tenant's grant key like a grant (`of passkey revoke`). Or another passkey enrolled for the same person signs a revocation, which of-server puts in the organization's coordination feed; each machine verifies it against that person's enrollment and keeps it the same way (it comes with of-server's half of §6). `of diff apply` refuses an approval made with a revoked credential (`of_grants.passkey_revoked`). A verified revocation is kept on the machine (`~/.local/state/of/passkey-revoked.json`, mode 600), so deleting or editing the entry never brings the key back. A lost phone is revoked at the machine by the owner, or from the person's other phone.

## Systems map (proposal, 2026-11-05, `of_architect`)

Each organization's registry may carry a top-level `systems:` map. It is the functional layer of the model (RFC 0001 §5.2) and the source of the system DSM.

```yaml
systems:
  storefront:
    name: Storefront, the online shop
    kind: target            # target | enabling | creating
    parent: shop            # the supersystem, if the system is a proper part of one
    keeper: storefront_operator
    repos: [storefront]     # repositories and the paths in them, when one repo holds several systems
    paths: ["storefront/services/web/**", "storefront/services/checkout/**"]
    governed_by: self       # self | external:<who> (an independently governed system)
    lifecycle: live         # live (default) | unsupported | retired
    runs: {where: "k8s shop/storefront; hosts us-1, fra-1", evidence: "deploy/k8s/storefront/values.yaml"}   # or {where: nowhere}
    money: "P&L line: storefront sales revenue"   # a P&L line, a cost line for an enabling system, or the goal it serves
    confirmed: {keeper: "<ask id>"}   # fact -> the owner's ask id (keeper, governed_by, lifecycle, boundary)
    needs: [research, model, build, verify, operate, measure, secure]   # kinds of work the system needs (RFC 0007 §2.3)
    # personal_data: {whose: "customers, staff", where: "PostgreSQL in the cluster; Hetzner, Germany", evidence: "record of processing, row 3"}
    #   only on a system that holds personal data; absent means none known
    depends_on:
      - system: catalogue
        interface: product catalogue (Catalogue PG)
        kind: uses           # uses | interacts | enabled_by
      - system: k8s
        kind: enabled_by
        observed_by: runtime # optional: cochange | runtime | both, the basis on which the edge is known
        evidence:            # optional: where the runtime basis is seen (a string or a list of strings)
          - "deploy/k8s/storefront/values.yaml: cluster runtime"
```

Rules:
- `keeper` names one position: the single writer.
- **Evidence and cells** (2026-11-10, [RFC 0007](rfc/0007-system-architect-and-cells.md)): the system architect owns the map.
  - `runs` says where the system runs, with evidence from the platform keepers.
  - `money` says how the system meets the money.
  - `confirmed` gives the owner's ask id for each governance fact. A comment such as "(founder, date)" confirms nothing. `of registry check` warns on a live system whose `keeper`, non-`self` `governed_by` or non-default `lifecycle` has no ask id.
  - `needs` lists the kinds of work the system needs, from the default vocabulary or the organization's `methods:` map: `research`, `model`, `build`, `verify`, `operate`, `measure`, `account`, `secure`, `data`.
  - A position's `owns` lists its cells as `{system, method, decides}`. At most one position decides a cell.
  - `personal_data` (2026-11-11, proposed by a user organization's system architect through its structure keeper) marks a system that holds personal data, so the organization's privacy watcher finds such systems in the map.
    - `whose` names categories of people, for example "contractors, shareholders", never a person or their data. The registry still holds no personal data beyond a name (People).
    - `where` says where the data sits, with the provider and its country or region. Transfers across borders are among the first things data-protection law asks about.
    - `evidence` is a string or a list of strings: the row of the organization's record of processing that covers the system (GDPR Art. 30, or the local law's equivalent).
    - The map only marks the system. The categories of data, purposes, retention and recipients stay in the record of processing, kept by the position that keeps it, and are not copied here.
    - Absent means none known. A suspicion not yet checked says "(not checked)" in `whose`.
    - The system architect writes it, as it writes `runs`. When it marks a new system, it tells the privacy watcher in one message. `of registry check` validates the shape.
- `depends_on` edges are declared by the structure keeper. Logical coupling (systems changed together in one work record) is measured, not declared, and is shown beside the declared edges.
- `observed_by` says how an edge is known. Co-change in merged PRs cannot see operational interfaces between systems in different repositories (RPC endpoints, buckets, image registries, DSNs), so an edge with `observed_by: runtime` and no co-change is "runtime only" in Studio, not "declared, not observed". `evidence` names where the runtime basis is seen, such as configuration references.
- `paths` resolve the case where one repository holds several systems. Every path belongs to at most one system.
- `governed_by: external:<who>` (2026-11-07, from a user organization): the system is kept outside the organization by the named person or party. It counts as kept: the keeperless rule never asks the organization for a keeper of it, and Studio shows it as "kept by <who> (external)". `keeper` stays empty or names the position that talks to the outside keeper.
- `lifecycle` (2026-11-07, from a user organization): `live` (the default) runs and is kept; `unsupported` exists but nobody maintains it and it does not run (code may still be built in a shared workspace); `retired` is gone or archived. The structure keeper sets it on the owner's word, with the date and ask id in a comment. Rules that ask for a keeper or an owner apply only to `live` systems; changes that touch a non-live system are shown, not flagged. `of registry check` validates the value.
- `confirm` (2026-11-06, from a user organization): what about the system still awaits the owner's confirmation. A list of `keeper` (who keeps it), `boundary` (its grain and what belongs to it: split, merge, paths) and `live` (whether it runs at all); `true` stays valid and means unspecified. `doubt` is the free-text question beside it. Studio marks issues on such a system with what is unconfirmed (for example "keeper unconfirmed"); the owner's confirm pass removes the value once answered.
- `of registry check` validates the map (built): system ids; `kind`; that each `parent` exists, with no cycles; that each `keeper` is a position of the organization; `governed_by`; that every edge's target exists, with a valid kind, a valid `observed_by`, `evidence` as a string or a list of strings, and no self-edge; that no path is claimed by two systems; and that no repository is claimed whole by two systems without `paths`. Paths are globs (`**` crosses directories; `*` and `?` stay within one). When the repository is local (under the organization's `paths` in `orgs.yaml`), the check expands each glob against the files on the repository's GitHub default branch (`gh api …/git/trees`, read-only; `--ref local` or no network: the local `git ls-files`, since a local clone may be days old): it flags any file claimed by two systems and any pattern that matches no tracked file. Otherwise it flags two patterns that can match the same path.
