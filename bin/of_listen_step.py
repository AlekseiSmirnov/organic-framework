#!/usr/bin/env python3
"""Oneshot incremental processor runner invoked by native Rust `of-rs listen`.

Runs one bounded incremental pass of a legacy view/tick processor (e.g. `asks`,
`waits`, `blocked`, `handover_scopes`, `prompt_origin`, `capacity`, `deliver`)
and exits immediately so no long-lived Python daemon remains resident in RAM.
"""

import fcntl
import os
import sys
import time

HERE = os.path.dirname(os.path.realpath(__file__))
if HERE not in sys.path:
    sys.path.insert(0, HERE)

import of_events
import of_listen
import of_store


def _lock(name):
    path = os.path.join(of_events.STATE_DIR, f"listen-oneshot-{name}.lock")
    fh = os.fdopen(of_events.open_own(path, os.O_WRONLY | os.O_CREAT), "w")
    try:
        fcntl.flock(fh, fcntl.LOCK_EX | fcntl.LOCK_NB)
        return fh
    except BlockingIOError:
        fh.close()
        return None


def run_asks(conn):
    of_events.CARD_REFS_LATER = True
    p = of_listen.AsksProcessor()
    cursors = of_listen.prepare(conn, [p], rebuild=False)
    changed = of_listen.step(conn, [p], cursors, budget=False)
    if p.dirty:
        p.write(conn)
        p.dirty = False
        changed = True
    return 0 if changed or True else 0


def run_handover_scopes(conn):
    import json
    import of_handover
    # Bounded incremental read: use the handover_scopes fold view when populated, else bounded query.
    rows = []
    for ev_id, ts, name, pos, pl_s in conn.execute(
        "SELECT event_id, ts, name, position, payload FROM event "
        "WHERE name IN ('of.handover_created','of.handover_accepted','of.handover_withdrawn',"
        "'of.handover_declined','of.handover_expired','of.handover_completed','of.handover_rejected') "
        "AND rowid > 0 ORDER BY rowid ASC LIMIT 10000"
    ):
        try:
            pl = json.loads(pl_s) if isinstance(pl_s, str) else (pl_s or {})
        except ValueError:
            pl = {}
        rows.append({"event_id": ev_id, "ts": ts, "name": name, "position": pos, "payload": pl})
    of_handover.write_scopes(of_handover.project(rows))
    return 0


def run_waits(conn):
    of_listen.refresh_waits(conn, time.time())
    return 0


def run_blocked(conn):
    p = of_listen.BlockedProcessor()
    p.tick(conn, time.time())
    return 0


def run_prompt_origin(conn):
    p = of_listen.PromptOriginProcessor()
    p.tick(conn, time.time())
    return 0


def run_capacity(conn):
    import of_capacity
    p = of_capacity.ListenerProcessor()
    cursors = of_listen.prepare(conn, [p], rebuild=False)
    of_listen.step(conn, [p], cursors, budget=True)
    p.tick(conn, time.time())
    return 0


def run_paste(conn):
    import of_paste
    of_paste.run(conn, since=of_events.now_iso(time.time() - 2 * 86400), log=lambda m: None)
    return 0


def main():
    if len(sys.argv) < 2:
        print("usage: of_listen_step.py <asks|handover_scopes|waits|blocked|prompt_origin|capacity|paste>", file=sys.stderr)
        return 2
    target = sys.argv[1]
    lk = _lock(target)
    if lk is None:
        return 0
    try:
        conn = of_store.connect()
        handlers = {
            "asks": run_asks,
            "handover_scopes": run_handover_scopes,
            "waits": run_waits,
            "blocked": run_blocked,
            "prompt_origin": run_prompt_origin,
            "capacity": run_capacity,
            "paste": run_paste,
        }
        fn = handlers.get(target)
        if fn is None:
            print(f"unknown oneshot processor: {target}", file=sys.stderr)
            return 2
        return fn(conn)
    finally:
        try:
            fcntl.flock(lk, fcntl.LOCK_UN)
            lk.close()
        except OSError:
            pass


if __name__ == "__main__":
    sys.exit(main())
