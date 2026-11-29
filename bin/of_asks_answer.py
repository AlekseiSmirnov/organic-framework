"""Answering an ask from the owner's popup (`of asks --watch`, herdr prefix+a).

The owner reads a question card (the question, its options, who asks, how long it waits, the
asker's last message before it, links) and answers in place: an option (1..9) or free text. The
answer:
- closes the ask and its duplicates from the same group: `of.agent_question_answered`
  {ask_id, ask_ids, answer, via: asks-ui, by: owner} (an answer given in the person's conductor's chat is
  recorded the same way with via: conductor and delivered the same way: bin/of_asks_chat.py);
- goes into the pane of every asker in the group in the frame "Answer from the founder to your question <id>: …",
  declared as the owner's own words (origin human, channel asks-ui), not as a tool's injection.

Delivery is checked, not trusted (2026-11-08: 5 of 61 answers in a day never reached the asker; a detached
waiter gave up after an hour or a full input box, a herdr error was shown red for a second, and a group answer went
to its first asker only). The answer event is the record; the delivery's record is the collector's `of.human_prompt`
carrying the frame in the asker's position. `redeliver_pass` types what has no such record, for 24 h, when the agent is
idle: at the end of the receiver's turn (the listener runs `of asks deliver <position>`) and at every pulse. A question
`of ask` routed to a unit owner is checked the same way.

The founder's answers come first and together (2026-11-09: four answers given at 10:35-10:37Z reached
platform_owner at 10:56 and 11:01: the pulse came every 5 minutes, an automatic nudge took the idle pane at 10:50, and
the answers were typed one at a time, so the second prompt found the agent busy). One pass types one prompt per
position, the founder's answers to it joined oldest first, before any nudge of the same pulse.
"""

import json
import os
import re
import subprocess
import sys
import time

CONTEXT_LINES = 15
REDELIVER_MAX_AGE_H = 24   # an answer or routed question older than this is not typed any more
REDELIVER_MIN_AGE_S = 120  # the first attempt (the popup, `of ask`) and its record come first
REDELIVER_SOON_S = 10      # at the end of a turn: the popup's own attempt (3 s) and its record are over
JOIN_MAX_BYTES = 6000      # one prompt's joined texts (the collector keeps the first 8 KB of a prompt)
REDELIVER_EVERY_MIN = 30   # after a typed attempt that left no record (a session without the collector)
REDELIVER_TRIES = 3
LATE_AFTER_S = 600         # a later delivery says when it was answered



def _card_paren(ask_id):
    """" (AS-412)" after the hex id the delivery marks keep (they must not change once typed), or "" without a ref."""
    c = card_id(ask_id)
    return f" ({c})" if c and c != str(ask_id or "")[-8:] else ""


def card_id(ask_id):
    """The id a card is cited by: its ref (AS-412; the founder, prompt 01a1ea59-aeb7), else the event id's last 8 hex
    digits, which every command takes too."""
    try:
        import of_asks
        import of_events
        return of_asks.card_name(of_events._conn(), ask_id)
    except Exception:  # noqa: BLE001
        return str(ask_id or "")[-8:]

def ask_details(conn, ask_id):
    """(payload of the ask event, session id, position, ts). A declared ask's payload is its newest version (of ask
    --amend: of_asks.at_version), with `version` and `amended`. Position and session reflect any valid
    of.ask_reassigned handover (of_asks.effective_assignment); when reassigned, session is cleared so callers
    never deliver to a retired original asker's session."""
    row = conn.execute("SELECT payload, session_id, position, ts, host_id, org FROM event WHERE event_id = ?",
                       (ask_id,)).fetchone()
    if not row:
        return {}, None, None, None
    try:
        payload = json.loads(row[0]) if row[0] else {}
    except ValueError:
        payload = {}
    session, orig_position, ts, host_id, org = row[1], row[2], row[3], row[4], row[5]
    import of_asks
    if isinstance(payload, dict) and payload.get("detected_by") == "declared":
        payload = of_asks.at_version(conn, ask_id, payload, ts, orig_position, host_id)
    position, session = of_asks.effective_assignment(conn, ask_id, orig_position, session, org=org, ts=ts)
    return payload, session, position, ts


def options(payload):
    qs = payload.get("questions") or []
    q = qs[0] if qs and isinstance(qs[0], dict) else {}
    out = []
    for o in q.get("options") or []:
        out.append(o.get("label") if isinstance(o, dict) else str(o))
    return [o for o in out if o]


def full_question(payload, fallback):
    qs = payload.get("questions") or []
    q = qs[0] if qs and isinstance(qs[0], dict) else {}
    return q.get("question") or fallback or ""


def last_message(conn, session, position, ts):
    """The asker's last message before the question (the end of its last turn), at most CONTEXT_LINES lines."""
    if not ts:
        return ""
    if session:
        row = conn.execute("SELECT payload FROM event WHERE name = 'of.turn_end' AND session_id = ? AND ts <= ? "
                           "ORDER BY ts DESC LIMIT 1", (session, ts)).fetchone()
    elif position:
        row = conn.execute("SELECT payload FROM event WHERE name = 'of.turn_end' AND position = ? AND ts <= ? "
                           "ORDER BY ts DESC LIMIT 1", (position, ts)).fetchone()
    else:
        row = None
    if not row:
        return ""
    try:
        text = (json.loads(row[0]) or {}).get("last_message") or ""
    except ValueError:
        return ""
    return text.rstrip()


LINK = re.compile(r"(https?://\S+|\b[\w.-]+/[\w.-]+#\d+\b|(?<![\w/])#\d{2,6}\b|"
                  r"(?:~|\.{0,2})?/?[\w.-]+(?:/[\w.-]+)+\.(?:md|py|rs|ts|tsx|js|yaml|yml|toml|sh|sql|json))")


def links(*texts):
    seen, out = set(), []
    for t in texts:
        for m in LINK.findall(t or ""):
            m = m.rstrip(".,;:)»\"'`")
            if m not in seen:
                seen.add(m)
                out.append(m)
    return out[:8]


def transcript_context(conn, session, ts, back=400):
    """The full texts from the transcript (not the clipped event copies): the last assistant text
    before `ts`, and the last AskUserQuestion input. (last_text, ask_input or None)."""
    import of_store
    if not session or not ts:
        return "", None
    rows = conn.execute("SELECT blob_sha256 FROM transcript_record WHERE session_id = ? AND type = 'assistant' "
                        "AND timestamp <= ? ORDER BY timestamp DESC, id DESC LIMIT ?",
                        (session, _plus(ts, 3), back)).fetchall()
    text, ask = "", None
    for (sha,) in rows:
        try:
            rec = json.loads(of_store.get_blob(conn, sha) or b"{}")
        except ValueError:
            continue
        for c in reversed((rec.get("message") or {}).get("content") or []):
            if not isinstance(c, dict):
                continue
            if ask is None and c.get("type") == "tool_use" and c.get("name") == "AskUserQuestion":
                ask = c.get("input") or {}
            if not text and c.get("type") == "text" and (c.get("text") or "").strip():
                text = c["text"].strip()
        if text and ask is not None:
            break
    return text, ask


def _plus(ts, seconds):
    import calendar
    import time
    try:
        t = calendar.timegm(time.strptime(ts[:19], "%Y-%m-%dT%H:%M:%S")) + seconds
        return time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(t)) + ts[19:]
    except (TypeError, ValueError):
        return ts


def last_paragraph(text):
    """The question in a message: its last paragraph that asks something, whole (never cut mid-word)."""
    paras = [p.strip() for p in re.split(r"\n\s*\n", text or "") if p.strip()]
    for p in reversed(paras):
        if "?" in p:
            return p
    return paras[-1] if paras else ""


def live_session(position, positions):
    """The session holding a position now: herdr's live agent, else the registry's holder.session."""
    try:
        r = subprocess.run(["herdr", "agent", "list"], capture_output=True, text=True, timeout=5)
        for a in json.loads(r.stdout)["result"]["agents"]:
            if a.get("name") == position and (a.get("agent_session") or {}).get("value"):
                return a["agent_session"]["value"]
    except Exception:
        pass
    p = next((x for x in positions if x.get("name") == position), {})
    return (p.get("holder") or {}).get("session")


def card(conn, item, positions, light=False):
    """Everything the popup shows for one item (a group of asks). light: what the record needs and no more, for the
    screen leaving (of_asks_tui.leave): no transcript context (16 to 198 ms of the card on the live store, 2026-11-19)
    and no herdr call for a live session (the ask's own session, or none)."""
    first = item.get("first") or {}
    aid = (item.get("ids") or [None])[0]
    payload, session, position, ts = ask_details(conn, aid) if aid else ({}, None, None, None)
    position = position or first.get("position") or (item["who"][0] if item.get("who") else None)
    p = next((x for x in positions if x["name"] == position), {})
    if not session and position and not light:  # a declared ask names the position: its live holder's session
        session = live_session(position, positions)
    q = full_question(payload, item.get("text"))
    opts = options(payload)
    kind = item.get("kind") or ""
    full, ask_input = transcript_context(conn, session, ts) if aid and not light else ("", None)
    if ask_input and (kind == "permission" or payload.get("detected_by") == "tool"):
        qs = ask_input.get("questions") or []
        if qs and isinstance(qs[0], dict):
            q = qs[0].get("question") or q
            opts = [o.get("label") if isinstance(o, dict) else str(o) for o in qs[0].get("options") or []] or opts
    elif kind.startswith("question (heuristic)"):  # asked in the pane, confirmed by the judge (bin/of_judge.py)
        q = (first.get("text") if first.get("judged") else None) or (last_paragraph(full) if full else q)
        opts = list(first.get("options") or []) or opts
        if not opts and full:  # the lettered options ((a)/(b)) of the closing text: pick one with 1..9
            import of_classify
            opts = of_classify.options_of(full)
    if kind.startswith("blocked:"):  # a blocking screen: its own options (keys), its own snippet
        opts = [f"{o['key']} {o['label']}" for o in payload.get("options") or []]
        full = payload.get("snippet") or ""
        if payload.get("folder"):
            q = q + f"\nFolder: {payload['folder']}"
    ctx = full or (last_message(conn, session, position, ts) if aid and not light else "")
    if ctx.strip() == q.strip():
        ctx = ""
    doing = payload.get("context") or {}
    if not ctx and doing.get("last_message"):
        ctx = doing["last_message"]
    return {"question": q, "options": opts, "position": position, "system": p.get("system") or doing.get("system"),
            "doing": {"mandate": (doing.get("mandate") or {}).get("summary") or p.get("summary"),
                      "brief": (doing.get("mandate") or {}).get("brief") or p.get("mandate"),
                      "turns": doing.get("recent_turns") or []},
            "org": p.get("_org"), "since": item.get("since"), "who": item.get("who") or [], "context": ctx,
            "links": doing.get("links") or links(q, ctx), "session": session, "ids": item.get("ids") or [], "kind": item.get("kind"),
            # the version shown (of ask --amend): an answer carries it, and is refused once a later one exists
            # (of_asks.stale)
            "version": payload.get("version") or 1, "amended": payload.get("amended"),
            "answerable": bool(aid) and item.get("kind") not in ("permission", "registry") and
            (not kind.startswith("blocked:") or bool(opts)),
            "blocked": {"pane": payload.get("pane"), "fingerprint": payload.get("fingerprint"),
                        "options": payload.get("options") or []} if kind.startswith("blocked:") else None}


def frame(ask_id, answer, version=None, question=None):
    """The answer as typed into the asker's pane. On an amended ask, it names the version answered and quotes that
    version's question, never a bare answer (docs/events.md, of.ask_amended; of_review on PR 181)."""
    if version and question:
        q = " ".join(str(question).split())
        # the card id after the version, which of_asks.ANSWER_FRAME reads right after the hex id
        return (f"Answer from the founder to your question {ask_id[-8:]} (version {version}: \u00ab"
                f"{q if len(q) <= 300 else q[:299] + '…'}\u00bb){_card_paren(ask_id)}: {answer}")
    return f"Answer from the founder to your question {ask_id[-8:]}{_card_paren(ask_id)}: {answer}"


def answered_question(conn, ask_id, version):
    """The question of the version an answer names, when the ask was amended (None when it never was: the frame
    stays as it was)."""
    import of_asks
    row = conn.execute("SELECT payload, ts, position, host_id FROM event WHERE event_id = ?", (ask_id,)).fetchone()
    if not row or not of_asks.amendments(conn, ask_id, row[1], row[2], row[3]):
        return None
    try:
        raw = json.loads(row[0] or "{}")
    except ValueError:
        return None
    return full_question(of_asks.at_version(conn, ask_id, raw, row[1], row[2], row[3], version=version or 1), "")


TYPED_VIAS = ("asks-ui", "conductor")  # answers typed into the asker's pane: the popup's, and the conductor's chat's


def typed_answer(p, ask_id, question=None):
    """What the asker's pane gets for an answer event's payload: the frame, and for an answer given in the person's
    conductor's chat (of_asks_chat) the person's own words under it, so the asker sees what the answer rests on.
    question: the answered version's question, on an amended ask (answered_question)."""
    text = frame(ask_id, p.get("answer") or "", p.get("version") or 1, question)
    if p.get("via") == "conductor" and p.get("quote"):
        text += f"\n(Given in the conductor's chat at {str(p.get('prompt_ts') or '')[11:16]}Z, in these words: " \
                f"\u00ab{' '.join(str(p['quote']).split())[:600]}\u00bb)"
    return text


def answer_mark(ask_id):
    """What the asker's of.human_prompt carries once the answer reached its pane."""
    return f"Answer from the founder to your question {ask_id[-8:]}"


def routed_frame(asker, unit, ask_id, text, opts, blocking, escalated=None, amended=None, permission=False):
    """A question `of ask` routed to a delegated unit's owner, as typed into the owner's pane. `escalated`: the
    escalate_when rule that already sent it to the founder; the owner then rewrites it instead of filing it again.
    `amended`: (version, [fields]) for a new version of a question it has (of ask --amend)."""
    # the frame starts as every routed question does: the projection (of_asks.TOOL_FRAME), the relay and the paste
    # source know a tool's text by it, never as the person's words
    note = f"; amended to version {amended[0]} ({', '.join(amended[1])} changed)" if amended else ""
    card = card_id(ask_id)   # after the marks, which stay on the hex id
    header = (f"Question from {asker} (unit {unit}, {routed_mark(ask_id)}{note}"
              f"{'; escalated to the founder' if escalated else ''}{', blocking' if blocking else ''}"
              f"{f'; card {card}' if card != ask_id[-8:] else ''})")
    if permission:
        import of_hook
        summary = json.dumps(of_hook.mask(text), ensure_ascii=False)  # keep command text and control characters quoted
        return (f"{header}: {asker}'s Claude Code asks to run {summary}\n"
                f"[of asks deny {card} cancels the prompt with Esc and the command does not run. "
                f'To request the founder\'s approval, use of ask --escalates {card} "…".]')
    return (f"{header}: {text}"
            + (f"\nOptions: {' | '.join(opts)}" if opts else "")
            + (escalated_note(asker, ask_id, escalated) if escalated else
               f"\n[answer: of send {asker} --reply-to {ask_id[-8:]} \"…\"; then of asks answered {card}; "
               "outside your envelope: of ask the founder]"))


def escalated_note(asker, ask_id, rule):
    # 2026-11-08: a unit owner did not know OF had escalated 878829d1 and filed it again, in another card
    # 2026-11-09: a unit owner settled a routed request itself in 20 s and said so in its pane; the
    # founder's copy stayed open, and he does not read panes
    return (f"\n[OF escalated it to the founder ({rule}): it is on his queue in {asker}'s words. Do not file it again. "
            f"Your rewrite for him, in {owner_language()} and standing on its own, replaces that copy: "
            f"of ask \"…\" --escalates {card_id(ask_id)}. His answer reaches you and {asker}. "
            f"If you settle it yourself, answer {asker} (of send {asker} --reply-to {ask_id[-8:]} \"…\") and close the "
            f"founder's copy: of asks answered {card_id(ask_id)} \"what you did\".]")


def owner_language():
    """The owner's language by name, for text that tells an agent how to write to him (bin/of_locale.py)."""
    import of_judge
    import of_locale
    lang = of_locale.language()
    return of_judge.LANGUAGES.get(lang, lang)

def inbox_only(p):
    """A routed ask that went to the receiver's inbox (of send --fyi) and is never typed into its pane: a usage-limit
    screen for of_capacity (of_capacity, 2026-11-09). Asks filed before the `delivery` field count by their type."""
    import of_blocked
    return p.get("delivery") == "fyi" or (p.get("detected_by") == "blocked" and p.get("blocked_type") in of_blocked.FYI)


def routed_mark(ask_id):
    return f"delegated to you; ask {ask_id[-8:]}"


def unrouted_mark(ask_id):
    return f"ask {ask_id[-8:]} reaches no position"


def unrouted_note(ask_id, to, target=None):
    """Typed to the asker of a routed ask whose receiver is no active position of its organization: another
    organization's prefix, a typo, a finished position. `target`: the finished position, when it is one."""
    why = "a finished position" if target else "no position of your organization"
    succ = f" (its successor is {target['successor']})" if target and target.get("successor") else ""
    return (f"(OF: your {unrouted_mark(ask_id)}: it is routed to '{to}', {why}{succ}, so it was typed in to no one, "
            "and only its unit's escalation rule would bring it to the founder. Withdraw it (of asks withdraw "
            f"{card_id(ask_id)}) and ask again with --to set to the bare name of an active position of your organization, "
            "or to founder.)")


def handed_mark(ask_id):
    return f"handed to you; ask {ask_id[-8:]}"


def handed_frame(asker, ask_id, text, opts, conductor=None):
    """A card the owner handed to a position in his window (key d, of_asks_inbox): it settles it for him. conductor:
    the owner's conductor in the receiver's organization (receiver_conductor), whom it tells when the card is not its
    to settle; without one, it asks the owner itself (of_herdr's review of PR 26: no fixed position name)."""
    back = (f"tell {conductor}" if conductor else
            "ask the founder yourself (of ask) and close this card with its id")
    return (f"The founder hands you a card to settle ({handed_mark(ask_id)}), asked by {asker}: {text}"
            + (f"\nOptions: {' | '.join(opts)}" if opts else "")
            + f"\n[answer {asker}: of send {asker} --reply-to {ask_id[-8:]} \"…\"; then close his card: of asks "
              f"answered {card_id(ask_id)} \"what you decided\". If it is not yours to settle, {back}.]")


def receiver_conductor(positions, receiver):
    """The owner's conductor as the receiver's organization knows it (of_asks_chat.conductors): one in the receiver's
    own organization first, else any that serves the owner; None when the registry has none."""
    import of_asks_chat
    cs = of_asks_chat.conductors(positions, "founder", receiver)
    org = next((p.get("_org") for p in positions if p.get("name") == receiver), None)
    mine = [c for c in cs if org and c.get("_org") == org]
    return ((mine or cs or [{}])[0]).get("name")


def escalated_mark(ask_id):
    """In the first line (the collector keeps 8 KB of a prompt), as routed_mark is."""
    return f"ask {ask_id[-8:]}; escalated to the founder"


def ship_soon():
    """Send the owner's record just written (an answer, a label, a card handed over or put off) to its card's
    organization's server now, in the background. On the owner's own machine under contours no agent runs
    (docs/contours.md §3), so no hook starts the ingest worker that ships (of_hook._ingest_detached), and his
    answer would wait in this store. The child (_ship_now) first waits for a shipper already running, which may
    have read its batches before this record was written."""
    import of_hook
    if of_hook._no_detach():
        return
    try:
        subprocess.Popen([sys.executable, os.path.abspath(__file__), "--ship"], stdin=subprocess.DEVNULL,
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True,
                         env=dict(os.environ, OF_AUTOMATION="1", SSH_AUTH_SOCK=""))
    except Exception:  # noqa: BLE001 - the record stands; the next shipper sends it
        pass


def _ship_now():
    """The child of ship_soon: the spool into the store (a record the busy store spooled), then `of ship` once no
    other shipper holds its lock. Whichever shipper takes the lock after this record was written sends it."""
    import fcntl
    import of_events
    import of_ship
    import of_store
    try:
        conn = of_store.connect()
        of_store.drain_spool(conn, wait_s=2.0)
        conn.close()
    except Exception:  # noqa: BLE001 - the listener drains the spool too
        pass
    try:  # the proposals not yet settled, this answer's and any left before (event store step 1; of_platform)
        send_in_background()
    except Exception:  # noqa: BLE001 - the next child or the pulse sends them
        pass
    with open(os.open(os.path.join(of_events.STATE_DIR, "ship.lock"), os.O_WRONLY | os.O_CREAT, 0o600), "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)  # released when the file closes, before of_ship takes it
    return of_ship.ship(log=lambda m: None)


# ------------------------------------------------------------------ answers as decisions (event store step 1)
# organic-framework-build reports/framework/event-store/04-design.md §2 and step1-accept-contract.md; hand-over
# b18eea97. A person's answer is a proposal per ask (bin/of_decisions.py, of_platform's), accepted once by its
# organization's server; only an accepted answer (or one its organization still takes the old way) is typed into a
# pane, and whoever gave a refused one is told who answered first.

DELIVERABLE = ("accepted", "off")
ONE_TRY_S = 5  # a send from a screen's thread, the chat or a command: one try; the background child retries
# (of_server on PR 613: without a timeout the client retries for up to 30 s while the server is down)


def send(conn=None, only=None, log=None):
    """Send pending proposals (ONLY: these) with one ONE_TRY_S try each, and give up on a server for the rest of this
    pass at its first try that brings no answer: a server that takes connections and answers none costs one try a
    pass, never one per pending answer (of_review on PR 615: 56 owner answers filled the pulse's 280 s). What it skips
    stays pending for the next pass. Returns of_decisions.send_pending's result."""
    import of_decisions
    away = set()

    def post(url, body):
        if url in away:
            raise ConnectionError(f"{url} gave no answer earlier in this pass")
        try:
            status, out = of_decisions._default_post(url, body, ONE_TRY_S)
        except Exception:
            away.add(url)
            raise
        if status == 0 or status >= 500:  # no answer that settles anything: unreachable, moving, failing
            away.add(url)
        return status, out
    return of_decisions.send_pending(conn, post=post, only=only, log=log or (lambda m: None))


def send_in_background():
    """The background child's send (ship_soon): one child sends at a time, and one that finds another sending leaves
    it to that one, whose pass takes every pending proposal (of_review on PR 615: K answers during an outage started K
    children, each trying all of them)."""
    import fcntl
    import of_events
    with open(os.open(os.path.join(of_events.STATE_DIR, "decisions-send.lock"), os.O_WRONLY | os.O_CREAT, 0o600),
              "w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return None
        return send()


def _org_of(conn, ask_id):
    r = conn.execute("SELECT org FROM event WHERE event_id = ?", (ask_id,)).fetchone()
    return r[0] if r and r[0] else None


def propose(conn, ask_ids, fields, act=None, version=None, proposer=None):
    """One proposal per ask of the group, in its order: [(ask id, proposal id)], or None when an ask names no
    organization (an ask from before organizations were stamped: the caller records today's answer instead). FIELDS:
    the answer's fields as today (answer, via, by, verdict, note, and the chat's proof), never version or ask_ids. The
    first ask is answered at VERSION, the one the card showed; the others at their own newest version. ACT: the screen's
    act id, so the screen and its sending thread make the same ids; a fresh one when None."""
    import uuid
    import of_decisions
    ids = [a for a in ask_ids or [] if a]
    orgs = [_org_of(conn, a) for a in ids]
    if not ids or not all(orgs):
        return None
    act = act or str(uuid.uuid4())
    fields = {k: v for k, v in (fields or {}).items() if v is not None}
    out = []
    for k, (aid, org) in enumerate(zip(ids, orgs)):
        v = (version or 1) if k == 0 else (ask_details(conn, aid)[0].get("version") or 1)
        pid = of_decisions.proposal_id(act, aid)
        if not has_event(conn, pid):  # the act's thread proposed it already: one act, one proposal per ask
            of_decisions.propose(org, "answer", of_decisions.answer_stream(aid, v), fields, pid, proposer=proposer)
        out.append((aid, pid))
    return out


def decide(conn, pairs, log=None):
    """Send the proposals PAIRS gives ([(ask id, proposal id)]) now and say what each came to: {ask id: (state,
    record)}. state: accepted, refused, off, waiting (not answered now: the background child sends it again), or
    counted (waiting, and written as today's answer, since its organization's decisions are not on here yet). record:
    the accepted decision (its own, or the one that won over it)."""
    import of_decisions
    got = send(conn, only=[p for _, p in pairs], log=log)
    out = {}
    for aid, pid in pairs:
        g = got.get(pid) or {"state": "waiting", "record": None}
        state, rec = g.get("state"), g.get("record")
        if state == "refused" and not rec:
            rec = _refusal_record(conn, pid)  # the winner it names, or {"reason"} when none won (a malformed one)
        if state == "waiting" and has_event(conn, of_decisions.legacy_id(pid)):
            state = "counted"
        out[aid] = (state, rec)
    return out


def _refusal_record(conn, pid):
    """The accepted decision an of.decision_refused names, as it was kept when the proposal was refused."""
    import of_decisions
    r = conn.execute("SELECT payload FROM event WHERE event_id = ?", (of_decisions.refused_id(pid),)).fetchone()
    try:
        p = json.loads(r[0] or "{}") if r else {}
    except ValueError:
        return None
    return p.get("accepted") or ({"reason": p["reason"]} if p.get("reason") else None)


def refusal(ask_id, rec):
    """What the person whose answer lost is told on their own screen: who answered the card first, when, and with
    what (04-design.md §2: "the second answer is not lost and not silent")."""
    rec = rec or {}
    if rec.get("reason") and not rec.get("by"):  # refused with no winner: the server would not take it at all
        return (f"not accepted: the server refused the answer to {card_id(ask_id)} ({rec['reason']}); your answer "
                "was not sent to the asker")
    who = rec.get("by") or "someone"
    who = "the founder" if who in ("owner", "founder") else who
    where = {"asks-ui": "in the questions screen", "conductor": "in the conductor's chat", "status": "by its asker",
             "cli": "from a terminal"}.get(rec.get("via"), "")
    at = str(rec.get("accepted_at") or "")[11:16]
    said = " ".join(str(rec.get("answer") or "").split())
    return (f"already answered: {card_id(ask_id)} was answered by {who}{(' ' + where) if where else ''}"
            f"{(' at ' + at + 'Z') if at else ''}" + (f": «{said[:120]}»" if said else "")
            + "; your answer was not sent to the asker")


def outcome_line(results):
    """One status line for a group's decisions: the refusals said in full, the rest counted."""
    refused = [refusal(a, rec) for a, (s, rec) in results.items() if s == "refused"]
    waiting = [a for a, (s, _) in results.items() if s == "waiting"]
    parts = refused[:1] + ([f"{len(refused) - 1} more refused"] if len(refused) > 1 else [])
    if waiting:
        parts.append(f"sending {len(waiting)}: the server has not accepted it yet; OF types it in once it does")
    return "; ".join(parts)


def close_from_command(ask_ids, fields, proposer=None, position=None):
    """`of asks answered` and `of status --answered`: the closure as a proposal per ask, sent now (event store step 1),
    or today's answer where its asks name no organization. Returns (accepted ask ids, the refusal or waiting line or
    "")."""
    import of_events
    import of_store
    conn = of_store.connect()
    try:
        pairs = propose(conn, ask_ids, fields, proposer=proposer)
        if not pairs:
            of_events.emit("agent_question_answered", dict({k: v for k, v in fields.items() if k != "via" or v},
                                                           ask_id=ask_ids[0], ask_ids=list(ask_ids)), position=position)
            return list(ask_ids), ""
        results = decide(conn, pairs)
        if any(s_ == "waiting" for s_, _ in results.values()):
            ship_soon()  # not answered now: the background child sends it again
        return [a for a, (s_, _) in results.items() if s_ in DELIVERABLE + ("counted",)], outcome_line(results)
    finally:
        conn.close()


def record(ask_ids, answer, position=None, session=None, version=None, event_id=None):
    """event_id: the screen's act id (its item's `act`): the sending thread and the screen leaving write one event."""
    import of_events
    import of_hook
    return of_events.emit("agent_question_answered", {
        "ask_id": ask_ids[0], "ask_ids": list(ask_ids), "answer": of_hook.mask(answer), "via": "asks-ui",
        "by": "owner", **({"version": version} if version else {})}, event_id=event_id, position=position,
        session=session)


def not_the_owner():
    """Why this process may not act as the owner, or None: `_asks_actor`'s positive test in bin/of (no agent session,
    a terminal on stdin). Every writer of the screens' acts as his applies it itself (answer, record_answer,
    answer_blocked, owner_mark, not_a_question, of_asks_tui.leave, the questions screen's snooze and hand-over);
    OF_AUTOMATION is no sign, the questions panel runs under it."""
    if os.environ.get("CLAUDECODE") or os.environ.get("CLAUDE_CODE_SESSION_ID") or os.environ.get("OF_POSITION"):
        return "only the owner answers here: this runs in an agent's session"
    try:
        tty = sys.stdin.isatty()
    except (AttributeError, ValueError, OSError):
        tty = False
    return None if tty else "only the owner answers here, from his own screen in a terminal"


def has_event(conn, event_id):
    try:
        return bool(event_id) and conn.execute("SELECT 1 FROM event WHERE event_id = ?", (event_id,)).fetchone() \
            is not None
    except Exception:  # noqa: BLE001 - a busy or broken store: not known to be there
        return False


AMENDED = "amended"  # the start of the status a refused answer gets: the card shows the new version


def amended_refusal(c, shown):
    """The status line for an answer refused because the asker amended the ask after the card was shown."""
    return (f"{AMENDED}: {c.get('position') or 'the asker'} changed this card after you saw it (version "
            f"{shown or 1}, now {c.get('version') or 1}): look at the new version and answer again")


SAME_ANSWER_S = 600  # the same answer to the same asks within this is one answer


def recorded_already(conn, ids, text, now=None):
    """True when the popup recorded this answer to these asks within SAME_ANSWER_S (2026-11-10, of_platform's ask
    8ee7f1bc: the popup closed while its thread was sending; the outbox sender saw the ask still open in the
    listener's view, which lags, and recorded the answer again 0.85 s later, so it was typed twice)."""
    import of_hook
    since = _iso((now or time.time()) - SAME_ANSWER_S)
    want, masked = set(ids), of_hook.mask(text)
    for (payload,) in conn.execute("SELECT payload FROM event WHERE name = 'of.agent_question_answered' AND ts >= ? "
                                   "AND json_extract(payload, '$.via') = 'asks-ui'", (since,)):
        try:
            p = json.loads(payload or "{}")
        except ValueError:
            continue
        if p.get("answer") == masked and set(p.get("ask_ids") or [p.get("ask_id")]) == want:
            return True
    # the same answer proposed to every one of these asks (event store step 1: one proposal per ask)
    got = set()
    for (payload,) in conn.execute("SELECT payload FROM event WHERE name = 'of.decision_proposed' AND ts >= ? "
                                   "AND json_extract(payload, '$.payload.via') = 'asks-ui'", (since,)):
        try:
            p = (json.loads(payload or "{}").get("payload") or {})
        except ValueError:
            continue
        if p.get("answer") == masked and p.get("ask_id") in want:
            got.add(p["ask_id"])
    return bool(want) and got == want


def deliver(pane, text, session, wait_s=3, sender="owner", human_channel="asks-ui"):
    """Type it now if the agent is idle or done. Returns a status line. Whatever is not typed now, the pulse types
    later (`redeliver_pass`): it checks the collector's record, so nothing waits on a process that may give up.
    human_channel None: the text is a tool's (a routed question from `of ask`), declared as an injection,
    never as the owner's words (2026-11-06: a routed question typed as 'human' closed an ask, f7ea7dc8)."""
    import of_relay_client
    ok, why = of_relay_client.herdr_deliver(pane, text, session, sender, wait_s=wait_s, human_channel=human_channel)
    if ok is True:
        return "delivered into the pane"
    if ok == "deferred":
        return "the agent is busy: OF types it in when its turn ends"
    return f"not typed now ({why}); OF tries again every 5 minutes for {REDELIVER_MAX_AGE_H} h"


def drafts_dir():
    import of_events
    d = os.path.join(of_events.STATE_DIR, "asks-drafts")
    os.makedirs(d, mode=0o700, exist_ok=True)
    return d


SAFE_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]{0,79}")  # an ask id as a draft's file name: no dot, no slash


def _draft_file(aid):
    """The draft file of ask id AID, or None when AID is no plain id: a draft's own fields come from a file, and one
    whose ids climb out of the folder ("../..") must never name a path (of_review on PR 402)."""
    return os.path.join(drafts_dir(), f"{aid}.json") if isinstance(aid, str) and SAFE_ID.fullmatch(aid) else None


def save_draft(item, text):
    """Every answer is on disk before it is sent: a failure loses nothing. None when its ask id is no plain id."""
    import time
    aid = (item.get("ids") or ["?"])[0]
    path = _draft_file(aid)
    if not path:
        return None
    with open(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600), "w") as fh:
        json.dump({"ask_id": aid, "ask_ids": item.get("ids") or [], "who": item.get("who") or [], "text": text,
                   "saved_at": time.time(), "item": {k: item.get(k) for k in ("who", "text", "since", "ids", "kind",
                                                                              "version", "written")}},
                  fh, ensure_ascii=False)
    return path


def mark_failed(item, why):
    """The draft of an answer whose send failed says so (failed_at), so the screen shows its card again at once and
    offers the draft to D instead of taking it for an answer on its way (of_review on PR 119)."""
    import time
    path = _draft_file((item.get("ids") or ["?"])[0])
    if not path:
        return
    try:
        with open(os.open(path, os.O_RDONLY | os.O_NOFOLLOW)) as fh:
            d = json.load(fh)
        d.update(failed_at=time.time(), why=str(why)[:200])
        tmp = path + f".{os.getpid()}"
        with open(os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w") as fh:
            json.dump(d, fh, ensure_ascii=False)
        os.replace(tmp, path)
    except (OSError, ValueError):
        pass


def drop_draft(item):
    path = _draft_file((item.get("ids") or ["?"])[0])
    try:
        if path:
            os.remove(path)
    except FileNotFoundError:
        pass


def drop_draft_file(name):
    """Remove the draft unsent_drafts listed under NAME (its "file"): a plain file name in the drafts folder only."""
    if isinstance(name, str) and name.endswith(".json") and SAFE_ID.fullmatch(name[:-5]):
        try:
            os.remove(os.path.join(drafts_dir(), name))
        except FileNotFoundError:
            pass


def archive_drafts(open_ids):
    """Move the drafts whose asks are all closed into asks-drafts/archive (they would answer a closed ask; the founder
    answered elsewhere, e.g. in the chat). Returns the ask ids archived. open_ids: the ids of the open asks in a FRESH
    list, never a cached one (a cached list could archive a live draft)."""
    import time
    out = []
    arch = os.path.join(drafts_dir(), "archive")
    for d in unsent_drafts():
        if any(i in open_ids for i in d.get("ask_ids") or [d.get("ask_id")]):
            continue
        os.makedirs(arch, mode=0o700, exist_ok=True)
        name = d["file"]  # the folder's own file name (unsent_drafts), never the fields inside it
        try:
            os.replace(os.path.join(drafts_dir(), name), os.path.join(arch, f"{name[:-5]}-{int(time.time())}.json"))
            out.append(d.get("ask_id"))
        except OSError:
            continue
    return out


def unsent_drafts():
    """The drafts in the folder, each with its own file name ("file"); a file not named by a plain id is not one."""
    out = []
    for f in sorted(os.listdir(drafts_dir())):
        if f.endswith(".json") and SAFE_ID.fullmatch(f[:-5]):
            try:
                with open(os.open(os.path.join(drafts_dir(), f), os.O_RDONLY | os.O_NOFOLLOW)) as fh:
                    d = json.load(fh)
            except (OSError, ValueError, RecursionError):
                continue
            if isinstance(d, dict):
                d["file"] = f
                out.append(d)
    return out


def recipients(conn, ids, first_position=None, first_session=None):
    """[(position, session, [ask ids])]: every asker in the group once, the card's asker first. An escalated ask (OF's
    copy, or the unit owner's rewrite) also reaches the routed ask's asker and its unit owner, each under the id it
    knows: the routed ask's, or its own rewrite's."""
    out = {}

    def add(position, session, aid):
        if position:
            e = out.setdefault(position, [session, []])
            if aid not in e[1]:
                e[1].append(aid)
    for aid in ids:
        payload, session, position, _ = ask_details(conn, aid)
        if aid == ids[0]:
            if not position:
                position = first_position
            # Only inherit first_session when it belongs to the resolved effective position, never a retired asker's.
            if not session and first_position and first_position == position:
                session = first_session
        src = payload.get("escalated_from")
        if not src:
            add(position, session, aid)
            continue
        p0, s0, asker, _ = ask_details(conn, src)
        add(asker, s0, src)
        if position != asker:
            add(position, session, aid)
        add(p0.get("to"), None, src)
    return [(p, s, a) for p, (s, a) in out.items()]


def answer(conn, item, text, positions, pane_of):
    """Record and deliver one answer to every asker in the group. pane_of(position) -> pane id or None.
    Returns (ok, status line): ok once the answer is recorded; what is not typed now, the pulse types later.
    `conn` must belong to the calling thread (SQLite objects stay in the thread that made them).
    A failure leaves the draft marked failed (mark_failed): the screen shows the card again and D can send it."""
    return _kept(conn, item, text, positions, pane_of)[:2]


def record_answer(conn, item, text, positions=()):
    """The owner's answer recorded here and typed nowhere: the screen leaving (of_asks_tui.leave) records it in its own
    process and leaves the sending and the typing to `of asks deliver --now`. Returns (ok, status line, what was
    recorded: its proposals' ids, one per ask of the group, or today's answer's event id where its asks name no
    organization; None when nothing new was recorded: refused, recorded already, or a dialog's keys)."""
    return _kept(conn, item, text, positions, None)


def _kept(conn, item, text, positions, pane_of):
    why = not_the_owner()  # the writer checks itself, so a caller that forgot to never records as him (of_review's
    if why:                # trust notes on PR 398, through of_server, msg 01a1f55d-b4d2)
        return False, why, None
    save_draft(item, text)
    try:
        ok, status, eid = _answer(conn, item, text, positions, pane_of)
    except Exception as e:  # noqa: BLE001 - marked, then raised as before
        mark_failed(item, f"{type(e).__name__}: {e}")
        raise
    if not ok:
        mark_failed(item, status)
    return ok, status, eid


def _answer(conn, item, text, positions, pane_of):
    """(ok, status, eid). pane_of None: recorded and not typed (record_answer)."""
    c = card(conn, item, positions, light=pane_of is None)
    if not c["answerable"]:
        return False, "cannot answer this item here", None
    if c.get("blocked"):
        return answer_blocked(c, text) + (None,)
    import of_asks
    shown = item.get("version")  # the version the card showed when the answer was given (None: the first)
    if of_asks.stale(shown, c.get("version")):
        return False, amended_refusal(c, shown), None
    act = item.get("act")  # the screen's act id: its thread and its leaving write one event (INSERT OR IGNORE)
    if pane_of is None and act and (has_event(conn, act) or has_event(conn, _first_proposal(act, c["ids"]))):
        drop_draft(item)  # its thread recorded it, and may be typing it now: never typed twice from here (of_review
        # on PR 398); the pulse or the turn's end types it if it did not
        return True, "answer recorded already; OF types it in when the agent's turn ends", None
    lock = _record_lock(None if pane_of is not None else LEAVE_LOCK_S)  # the check and the record together
    eid, pairs = None, None
    try:
        again = recorded_already(conn, c["ids"], text)  # another act's same answer (ask 8ee7f1bc): typed by its own
        if not again:
            import of_hook
            pairs = propose(conn, c["ids"], {"answer": of_hook.mask(text), "via": "asks-ui", "by": "owner"},
                            act=act, version=shown or 1, proposer={"person": "owner"})
            eid = pairs[0][1] if pairs else record(c["ids"], text, c["position"], c["session"], version=shown or 1,
                                                   event_id=act)
    finally:
        if lock:
            lock.close()
    if again:
        drop_draft(item)
        return True, "answer recorded already; OF types it in when the agent's turn ends", None
    if not eid:  # neither the store nor the spool took it: the draft stays, marked failed, for D
        return False, "not recorded: the store and the spool both refused it", None
    ship_soon()  # its child sends what is still pending, here and for every other proposal
    if pane_of is None:  # the screen leaving: the deliverer it starts sends these and types what is accepted
        drop_draft(item)
        return True, "answer recorded; OF types it in once it is accepted", [p_ for _, p_ in pairs] if pairs else eid
    # the screen's sending thread: sent now, typed only where it was accepted (or taken the old way)
    results = decide(conn, pairs) if pairs else {a: ("off", None) for a in c["ids"]}
    go = {a for a, (s_, _) in results.items() if s_ in DELIVERABLE + ("counted",)}
    if not go and all(s_ == "refused" for s_, _ in results.values()):
        return False, outcome_line(results), eid  # nobody else typed it: the screen says who answered first
    drop_draft(item)
    rec = [(pos, ses, [i for i in ids if i in go]) for pos, ses, ids in
           recipients(conn, c["ids"], c["position"], c["session"])]
    rec = [x for x in rec if x[2]]
    out = []
    for position, session, ids in rec:
        pane = pane_of(position)
        session = session or live_session(position, positions)
        own = c.get("amended") and ids[0] == c["ids"][0]  # the card's own ask, amended: its version and words
        status = deliver(pane, frame(ids[0], text, shown or 1, c["question"]) if own else frame(ids[0], text),
                         session) if pane else \
            f"no live pane: OF types it when {position} has one (for {REDELIVER_MAX_AGE_H} h)"
        out.append(f"{position}: {status}" if len(rec) > 1 else status)
    said = outcome_line(results)
    typed = "; ".join(out) or ("no asker to deliver it to" if go else "")
    head = "answer accepted" if pairs and go else "answer recorded"
    return True, "; ".join(x for x in (head, typed, said) if x), eid


def _first_proposal(act, ids):
    import of_decisions
    return of_decisions.proposal_id(act, ids[0]) if act and ids else None


def owner_mark(conn, item, what):
    """The owner's mark on a card from his own screen, recorded in the screen's process as `of asks answered|withdraw`
    records it from his terminal: "answered" closes every ask of the item, "withdraw" withdraws its first. Refused, as
    `_asks_actor` in bin/of refuses, in an agent's session or with no terminal on stdin. It leaves for its
    organization's server at once (ship_soon), like an answer: the owner's own machine starts no ingest of its own
    (docs/server-several-machines.md §4.9). Returns (ok, status line)."""
    import of_events
    why = not_the_owner()
    if why:
        return False, why
    ids = [i for i in item.get("ids") or [] if i]
    if not ids:
        return False, "no ask on this card"
    act = item.get("act")  # the screen's act id: its thread and its leaving write one event
    if what == "answered":  # a proposal per ask, as an answer is (event store step 1); the background child sends it
        pairs = propose(conn, ids, {"by": "owner", "via": "asks-ui", "note": "answered elsewhere"}, act=act,
                        version=item.get("version"), proposer={"person": "owner"})
        eid = pairs[0][1] if pairs else of_events.emit(
            "agent_question_answered", {"ask_id": ids[0], "ask_ids": ids, "by": "owner", "note": None}, event_id=act)
        status = f"answered: {len(ids)} ask(s) from {', '.join(item.get('who') or []) or '?'}"
    elif what == "withdraw":
        _, session, position, _ = ask_details(conn, ids[0])
        eid = of_events.emit("ask_withdrawn", {"ask_id": ids[0], "reason": None, "by": "owner"}, event_id=act,
                             position=position, session=session)
        status = f"withdrawn: {ids[0]} ({position or session or '?'})"
    else:
        return False, f"no such mark: {what}"
    if not eid:
        return False, "not recorded: the store and the spool both refused it"
    ship_soon()
    return True, status


def _tries_path():
    import of_events
    return os.path.join(of_events.STATE_DIR, "deliveries.json")


def _tries_load(now):
    try:
        with open(_tries_path()) as fh:
            d = json.load(fh) or {}
    except (OSError, ValueError):
        return {}
    keep = now - 2 * REDELIVER_MAX_AGE_H * 3600
    return {k: [t for t in v if t >= keep] for k, v in d.items() if any(t >= keep for t in v)}


def _tries_save(d):
    path = _tries_path()
    tmp = path + ".tmp"
    with open(os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w") as fh:
        json.dump(d, fh)
    os.replace(tmp, path)


def delivered(conn, position, marks, since):
    """True when a prompt carrying one of `marks` reached `position`'s session at or after `since`."""
    for m in marks:
        if conn.execute("SELECT 1 FROM event WHERE name = 'of.human_prompt' AND position = ? AND ts >= ? "
                        "AND payload LIKE ? LIMIT 1", (position, since, f"%{m}%")).fetchone():
            return True
    return False


def _iso(t):
    return time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(t))


TURN_END_GRACE_S = 90  # a turn end this recent is the one this delivery follows


def busy_since(conn, position, ts, now):
    """True when the position ended no turn between ts and the last TURN_END_GRACE_S: it was busy all along, and the
    answer waited for this turn end by design (of_platform, 2026-11-09), not because an attempt failed (of_platform,
    2026-11-10)."""
    return not conn.execute("SELECT 1 FROM event WHERE name = 'of.turn_end' AND position = ? AND ts > ? AND ts < ? "
                            "LIMIT 1", (position, ts, _iso(now - TURN_END_GRACE_S))).fetchone()


def _late(ts, now, what, busy=False):
    import of_asks
    age = of_asks.seconds_since(ts, now) or 0
    if age < LATE_AFTER_S:
        return ""
    if busy:
        return f"\n(OF: {what} at {ts[11:16]}Z; you were busy, so it waited for the end of your turn.)"
    return f"\n(OF: {what} at {ts[11:16]}Z; delivered late, the first attempt did not reach your pane.)"


def _answers_to_type(conn, since):
    """[(event id, ts, payload)] of the answers since SINCE that may be typed into a pane, oldest first: today's
    of.agent_question_answered, and the accepted decisions (event store step 1), each read as an answer to its one ask
    at its stream's version. Never one written from a proposal that was refused, nor one written only because the
    server could not be reached once its organization's decisions are on (it may yet be refused: of_decisions)."""
    import of_decisions
    out = []
    for eid, ts, pl, name, host, org in conn.execute(
            "SELECT event_id, ts, payload, name, host_id, org FROM event WHERE name IN ('of.agent_question_answered', "
            "'of.decision_accepted') AND ts >= ? ORDER BY ts, rowid", (since,)).fetchall():
        try:
            p = json.loads(pl or "{}")
        except ValueError:
            continue
        if name == "of.decision_accepted":  # only its writer's: the server's, or this machine's for a serverless org
            if not of_decisions.trusted(p.get("org") or org, host):
                continue
            aid, v = of_decisions.parse_stream(p.get("stream"))
            if not aid or p.get("kind", "answer") != "answer":
                continue
            p = dict(p, ask_id=aid, ask_ids=[aid], version=v)
        elif p.get("proposal"):  # today's answer written from a proposal
            if has_event(conn, of_decisions.refused_id(p["proposal"])):
                continue
            cut = of_decisions.cutover_of_ask(conn, p.get("ask_id"))
            if cut and ts >= cut and not p.get("decisions_off"):
                continue
        out.append((eid, ts, p))
    return out


def pending(conn, asks, positions, now=None, min_age=REDELIVER_MIN_AGE_S, only=None):
    """What should be in a pane and has no record there, younger than REDELIVER_MAX_AGE_H and older than `min_age`
    seconds: the founder's answers from the popup (every asker in the group) and the open questions routed to a unit
    owner; `only`: one position's. [{key, position, text, marks, since, sender, channel}]."""
    import of_asks
    now = now or time.time()
    since = _iso(now - REDELIVER_MAX_AGE_H * 3600)
    out, seen = [], set()
    for eid, ts, payload in _answers_to_type(conn, since):
        p = payload
        if p.get("via") not in TYPED_VIAS or not p.get("answer") or p.get("keys") or p.get("verdict"):
            continue  # a dialog's keys, a not-a-question verdict: nothing to type
        if (of_asks.seconds_since(ts, now) or 0) < min_age:
            continue
        for position, _, ids in recipients(conn, p.get("ask_ids") or [p.get("ask_id")]):
            marks = [answer_mark(a) for a in ids]
            same = (position, tuple(marks), p["answer"])
            if same in seen:
                continue  # the same answer recorded twice (before recorded_already) is typed once
            if (not only or position == only) and not delivered(conn, position, marks, ts):
                seen.add(same)  # only one that is typed: a delivered earlier copy never hides a later answer
                out.append({"key": f"answer:{eid}:{position}", "position": position, "marks": marks, "since": ts,
                            "text": typed_answer(p, ids[0], answered_question(conn, ids[0], p.get("version")))
                            + _late(ts, now, "the founder answered", busy=busy_since(conn, position, ts, now)),
                            "sender": "owner", "channel": "asks-ui"})
    open_ids = {a["event_id"] for a in asks if a.get("state") == "open"}
    permissions = {a["event_id"]: a["text"] for a in asks if a.get("kind") == "permission"}
    for eid, ts, payload in conn.execute(  # cards the owner handed to a position in his window (of_asks_inbox, d)
            "SELECT event_id, ts, payload FROM event WHERE name = 'of.ask_handed' AND ts >= ? ORDER BY ts",
            (since,)).fetchall():
        try:
            p = json.loads(payload or "{}")
        except ValueError:
            continue
        ids, to = p.get("ask_ids") or [p.get("ask_id")], p.get("to")
        if not to or not ids[0] or (only and to != only) or not any(i in open_ids for i in ids) \
                or (of_asks.seconds_since(ts, now) or 0) < min_age or delivered(conn, to, [handed_mark(ids[0])], ts):
            continue
        q, _, asker, _ = ask_details(conn, ids[0])
        out.append({"key": f"handed:{eid}:{to}", "position": to, "marks": [handed_mark(ids[0])], "since": ts,
                    "text": handed_frame(asker or "?", ids[0], full_question(q, ""), options(q),
                                         receiver_conductor(positions, to))
                    + _late(ts, now, "the founder handed it"), "sender": "owner", "channel": None})
    units = {x["name"]: x.get("_unit") for x in positions}
    by_org = {}
    for x in positions:
        by_org.setdefault(x.get("_org"), {})[x["name"]] = x
    for eid, ts, orig_asker, payload, host, org in conn.execute(
            "SELECT event_id, ts, position, payload, host_id, org FROM event "
            "WHERE name IN ('of.agent_question', 'of.permission_request') AND ts >= ? "
            "AND json_extract(payload, '$.to') IS NOT NULL AND json_extract(payload, '$.to') != 'founder' "
            "ORDER BY ts", (since,)).fetchall():
        if eid not in open_ids or (of_asks.seconds_since(ts, now) or 0) < min_age:
            continue
        try:
            p = json.loads(payload or "{}")
        except ValueError:
            continue
        asker, _ = of_asks.effective_assignment(conn, eid, orig_asker, org=org, ts=ts)
        to = of_asks.bare_to(p.get("to"), org)  # `--to <org>:<position>` was stored verbatim before 2026-11-15
        if not asker or to == asker or inbox_only(p) or to in of_asks.OWNER_ADDRESSES:
            continue  # `owner`, like `founder`, is the person's queue, never a position (of_studio, msg 01a1e13d-1487)
        # OF's own routing (of_blocked.TO: a limit or login screen of any organization's position goes to of_capacity)
        # names its receiver by its bare name in OF's team, and a blocked asker could not act on a note: it keeps the
        # delivery by name (of_review on PR 226)
        ours = {} if p.get("detected_by") == "blocked" else (by_org.get(org) or {})
        target = ours.get(to) or next((x for x in ours.values() if to in (x.get("aliases") or [])), None)
        if ours and (target is None or target.get("status") == "finished"):
            # it reaches no position: the asker is told once, never skipped unseen (of_server, message 01a1e0a3-b569:
            # three asks routed to another organization's prefix waited 18 hours with no word to anyone)
            if (not only or asker == only) and not delivered(conn, asker, [unrouted_mark(eid)], ts):
                out.append({"key": f"unrouted:{eid}:{asker}", "position": asker, "marks": [unrouted_mark(eid)],
                            "since": ts, "text": unrouted_note(eid, to, target), "sender": "of", "channel": None})
            continue
        if target:
            to = target["name"]  # an old name in `aliases` reaches the position that holds it now
        elif ":" in to:
            continue  # no registry read: another organization's position is never typed in from here
        if (only and to != only) or delivered(conn, to, [routed_mark(eid)], ts):
            continue
        if eid in permissions:
            text = routed_frame(asker, units.get(asker), eid, permissions[eid], [], bool(p.get("blocking")),
                                permission=True)
        else:
            p = of_asks.at_version(conn, eid, p, ts, orig_asker, host)  # typed late: its newest version (of ask --amend)
            text = routed_frame(asker, units.get(asker), eid, full_question(p, ""), options(p), bool(p.get("blocking")))
        out.append({"key": f"routed:{eid}:{to}", "position": to, "marks": [routed_mark(eid)], "since": ts,
                    "text": text + _late(ts, now, f"{asker} asked"), "sender": asker, "channel": None})
    # a routed ask OF escalated: its unit owner is told once, so it rewrites the founder's copy instead of refiling
    by_src = {}
    for a in asks:
        if a.get("escalated_from"):
            by_src.setdefault(a["escalated_from"], []).append(a)
    for eid, ts, payload, org in conn.execute(
            "SELECT event_id, ts, payload, org FROM event WHERE name = 'of.ask_escalated' AND ts >= ? ORDER BY ts",
            (since,)).fetchall():
        try:
            p = json.loads(payload or "{}")
        except ValueError:
            continue
        # from_owner is the routed ask's `to`, stored with its organization's prefix before 2026-11-15
        src, owner, rule = p.get("ask_id"), p.get("from_owner") and of_asks.bare_to(p["from_owner"], org), p.get("rule")
        related = by_src.get(src) or []
        if not src or not owner or rule == "by_owner" or (only and owner != only) \
                or (of_asks.seconds_since(ts, now) or 0) < min_age \
                or any(a.get("source") != "escalated" for a in related) \
                or (related and not any(a.get("state") == "open" for a in related)) \
                or delivered(conn, owner, [escalated_mark(src)], ts):
            continue  # rewritten already, answered or withdrawn, or the owner has seen the note
        q, _, asker, qts = ask_details(conn, src)
        if not asker:
            continue
        unit = units.get(asker)
        if src in permissions:
            text = routed_frame(asker, unit, src, permissions[src], [], bool(q.get("blocking")), escalated=rule,
                                permission=True)
        elif delivered(conn, owner, [routed_mark(src)], qts or ts):
            text = (f"Question from {asker} (unit {unit}, delegated to you; ask {src[-8:]}; escalated to the founder): "
                    "the one typed in before." + escalated_note(asker, src, rule))
        else:
            text = routed_frame(asker, unit, src, full_question(q, ""), options(q), bool(q.get("blocking")), escalated=rule)
        out.append({"key": f"escalated:{eid}:{owner}", "position": owner, "marks": [escalated_mark(src)], "since": ts,
                    "text": text, "sender": asker, "channel": None})
    return out


LEAVE_LOCK_S = 0.5  # the screen leaving waits at most this for another answer's check and record, then goes on


def _record_lock(wait_s=None):
    """One answer's check and record at a time (recorded_already): never held across a delivery, so the screen leaving
    never waits on a pass that is typing into a pane (_lock). wait_s: give up after it and return None (the screen
    leaving; its act id keeps a duplicate of its own answer out of the store)."""
    import fcntl
    import of_events
    fh = open(os.open(os.path.join(of_events.STATE_DIR, "answers.lock"), os.O_WRONLY | os.O_CREAT, 0o600))
    if wait_s is None:
        fcntl.flock(fh, fcntl.LOCK_EX)
        return fh
    end = time.time() + wait_s
    while True:
        try:
            fcntl.flock(fh, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return fh
        except BlockingIOError:
            if time.time() >= end:
                fh.close()
                return None
            time.sleep(0.02)


def _lock():
    """One delivery pass at a time (the pulse's and a turn end's): the second one reads the first one's tries."""
    import fcntl
    import of_events
    fh = open(os.open(os.path.join(of_events.STATE_DIR, "deliveries.lock"), os.O_WRONLY | os.O_CREAT, 0o600))
    fcntl.flock(fh, fcntl.LOCK_EX)
    return fh


def prompts(todo):
    """[[item, ...]]: one prompt per position, the first that pending lists for it. The founder's answers go first and
    together, oldest first; other items join only their own kind (sender and channel), within JOIN_MAX_BYTES."""
    out = {}
    for d in sorted(todo, key=lambda d: d["sender"] != "owner"):  # stable: pending's order within a kind
        cur = out.get(d["position"])
        if cur is None:
            out[d["position"]] = [d]
        elif (cur[0]["sender"], cur[0]["channel"]) == (d["sender"], d["channel"]) and \
                len(joined(cur + [d]).encode()) <= JOIN_MAX_BYTES:
            cur.append(d)
    return list(out.values())


def joined(items):
    return "\n\n".join(d["text"] for d in items)


def redeliver_pass(conn, asks, positions, agents, bind, now=None, deliver_fn=None, log=print, only=None,
                   min_age=REDELIVER_MIN_AGE_S, wait_s=3, need_idle=True, events=None):
    """Type what `pending` lists into the position's live pane when its agent is idle or done: one prompt per position
    (`prompts`), each item at most REDELIVER_TRIES typed attempts REDELIVER_EVERY_MIN apart (a typed text the
    collector never recorded). The pulse calls it with the herdr snapshot's idle agents; the end of a turn with
    `only` its position, need_idle False and a longer wait (herdr may still say working for a moment). `events`: only
    these recorded answers (`of asks deliver --now`, after the questions screen recorded them as it left). Returns the
    number of items typed."""
    import of_relay_client
    now = now or time.time()
    todo = pending(conn, asks, positions, now, min_age=min_age, only=only)
    if events is not None:  # a proposal's id names its accepted decision and today's answer written from it too
        import of_decisions
        events = set(events) | {f(e) for e in events for f in (of_decisions.accepted_id, of_decisions.legacy_id)}
        todo = [d for d in todo if d["key"].startswith("answer:") and d["key"][7:].rsplit(":", 1)[0] in events]
    if not todo:
        return 0
    live = {p["name"]: ag for p, ag in (bind(positions, agents)[0] if bind and agents is not None else [])}
    lock = _lock()
    try:
        tries = _tries_load(now)
        ready = []
        for d in todo:
            ag = live.get(d["position"])
            past = tries.get(d["key"]) or []
            if not ag or (need_idle and ag.get("agent_status") not in ("idle", "done")) \
                    or len(past) >= REDELIVER_TRIES or (past and now - past[-1] < REDELIVER_EVERY_MIN * 60):
                continue
            ready.append(d)
        sent = 0
        for group in prompts(ready):
            first = group[0]
            ag = live[first["position"]]
            session = (ag.get("agent_session") or {}).get("value")
            # taken or typed meanwhile (the popup, another pass): the rest goes in the next pass
            skip = (lambda g=group: any(delivered(conn, d["position"], d["marks"], d["since"]) for d in g))
            text = joined(group)
            if deliver_fn:
                ok, why = deliver_fn(ag["pane_id"], text, session, first["sender"], first["channel"], skip)
            else:
                ok, why = of_relay_client.herdr_deliver(ag["pane_id"], text, session, first["sender"], wait_s=wait_s,
                                                        human_channel=first["channel"], skip_if=skip)
            if ok is True:
                for d in group:
                    tries.setdefault(d["key"], []).append(now)
                sent += len(group)
                log(f"redelivered {', '.join(d['key'].split(':')[0] for d in group)} to {first['position']}")
        _tries_save(tries)
    finally:
        lock.close()
    return sent


def _propose_or_record(ids, fields, act=None, position=None, session=None, ship=True):
    """A mark of the owner's screen as a proposal per ask, which the background child sends (ship_soon), or today's
    answer where its asks name no organization."""
    import of_events
    import of_store
    conn = of_store.connect()
    try:
        pairs = propose(conn, ids, fields, act=act, proposer={"person": "owner"})
        if pairs:
            decide(conn, pairs)  # sent now from the screen's thread, so the card closes at once where it is accepted
    finally:
        conn.close()
    if not pairs:
        of_events.emit("agent_question_answered", dict(fields, ask_id=ids[0], ask_ids=list(ids)), position=position,
                       session=session)
    if ship:
        ship_soon()


def not_a_question(item, kind=None):
    """The owner's verdict in the popup (key n): this was not a question. It closes the ask (and its
    group) and stores a label for calibrating the heuristic (the classifier's version goes up after a
    re-calibration). Returns a status line."""
    import of_events
    why = not_the_owner()
    if why:
        return why
    ids = item.get("ids") or []
    if not ids:
        return "nothing to mark"
    _propose_or_record(ids, {"via": "asks-ui", "verdict": "not_a_question", "by": "owner"}, act=item.get("act"),
                       ship=False)  # its label below goes with it: one shipper
    of_events.emit("question_labelled", {"ask_id": ids[0], "ask_ids": ids, "label": "not_a_question",
                                         "kind": kind or item.get("kind"), "text": (item.get("text") or "")[:600],
                                         "by": "owner"})
    ship_soon()
    return "marked: not a question (kept as a label for the heuristic)"


def answer_blocked(c, text):
    """Press the option's keys in that pane, only if the screen still shows the same dialog."""
    import of_blocked
    why = not_the_owner()
    if why:
        return False, why
    b = c["blocked"]
    opt = next((o for o in b["options"] if text.startswith(o["key"] + " ") or text == o["key"]), None)
    if not opt:
        return False, "pick one of the dialog's options"
    r = subprocess.run(["herdr", "pane", "read", b["pane"], "--source", "visible", "--lines", "40"],
                       capture_output=True, text=True, timeout=10)
    now = of_blocked.detect(r.stdout if r.returncode == 0 else "")
    if not now or now["fingerprint"] != b["fingerprint"]:
        return False, "the dialog has changed: open the session (g)"
    keys = of_blocked.keys_for(opt)
    s = subprocess.run(["herdr", "pane", "send-keys", b["pane"], *keys], capture_output=True, text=True, timeout=10)
    if s.returncode != 0:
        return False, f"keys not sent: {(s.stderr or s.stdout).strip()[:120]}"
    import of_events
    import of_hook
    # the keys are pressed: the record says so, as a proposal like any answer (event store step 1), so it closes the
    # card after its organization's cutover too; the background child sends it
    _propose_or_record(c["ids"], {"answer": of_hook.mask(text), "via": "asks-ui", "keys": keys, "by": "owner"},
                       position=c.get("position"), session=c.get("session"))
    return True, f"pressed {' '.join(keys)} in {c.get('position') or b['pane']}"


if __name__ == "__main__" and sys.argv[1:] == ["--ship"]:  # ship_soon's child
    sys.exit(_ship_now() or 0)
