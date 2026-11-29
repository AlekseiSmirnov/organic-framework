#!/usr/bin/env python3
"""One-time Organic Framework v1 -> v2 data migration helper.

Pure Python 3 standard library (no third-party packages required).
Helps organizations migrating from the frozen OF v1 (`v1` branch / `v0.2.0`)
onto pure Rust + Lua OF v2 (`v2.0.0+`):

1. Converts a v1 `registry/positions.yaml` into a starter v2 `config/organization.lua`
   (or defers to `of-rs init --from-yaml` when available).
2. Exports and/or merges strictly single-organization events from a v1 SQLite `of.db`
   into a v2 SQLite `of.db` (or JSONL archive) using `INSERT OR IGNORE` so migrations
   are idempotent and never leak events across organizations.

Safety:
- Never modifies v1 source files.
- Always creates a timestamped backup before modifying an existing v2 `of.db`.
- Defaults to dry-run; pass `--apply` to write files or modify `--v2-db`.
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import re
import shutil
import sqlite3
import sys
from pathlib import Path
from typing import Any


def _lua_quote(value: str) -> str:
    escaped = (
        value.replace("\\", "\\\\")
        .replace('"', '\\"')
        .replace("\n", "\\n")
        .replace("\r", "\\r")
        .replace("\t", "\\t")
    )
    return f'"{escaped}"'


def _lua_str_list(items: list[str]) -> str:
    if not items:
        return "{}"
    return "{ " + ", ".join(_lua_quote(str(x)) for x in items) + " }"


def _strip_yaml_scalar(raw: str) -> str:
    s = raw.strip()
    if not s:
        return ""
    if (s.startswith('"') and s.endswith('"')) or (s.startswith("'") and s.endswith("'")):
        return s[1:-1]
    # Strip trailing unquoted comment
    if " #" in s:
        s = s.split(" #", 1)[0].strip()
    return s


def parse_positions_yaml(path: Path) -> dict[str, Any]:
    """Parse v1 `registry/positions.yaml` (uses PyYAML if installed, else stdlib fallback)."""
    text = path.read_text(encoding="utf-8")
    try:
        import yaml  # type: ignore

        loaded = yaml.safe_load(text)
        if isinstance(loaded, dict):
            return loaded
    except Exception:
        pass

    # Stdlib fallback parser for standard v1 positions.yaml structure.
    org_name = ""
    positions: list[dict[str, Any]] = []
    in_positions = False
    current: dict[str, Any] | None = None
    current_list_key: str | None = None

    for raw_line in text.splitlines():
        if not raw_line.strip() or raw_line.lstrip().startswith("#"):
            continue
        indent = len(raw_line) - len(raw_line.lstrip(" "))
        line = raw_line.strip()

        if indent == 0:
            current_list_key = None
            if line.startswith("positions:"):
                in_positions = True
                continue
            in_positions = False
            if ":" in line:
                k, v = line.split(":", 1)
                if k.strip() in ("org", "organization", "name"):
                    org_name = _strip_yaml_scalar(v)
            continue

        if not in_positions:
            continue

        if line.startswith("- ") and indent <= 4:
            if current is not None:
                positions.append(current)
            current = {}
            current_list_key = None
            rest = line[2:].strip()
            if ":" in rest:
                k, v = rest.split(":", 1)
                current[k.strip()] = _strip_yaml_scalar(v)
            continue

        if current is None:
            continue

        if line.startswith("- ") and current_list_key:
            val = _strip_yaml_scalar(line[2:])
            if val:
                current.setdefault(current_list_key, []).append(val)
            continue

        if ":" in line:
            k, v = line.split(":", 1)
            key = k.strip()
            val_raw = v.strip()
            if not val_raw:
                current_list_key = key
                current.setdefault(key, [])
            elif val_raw.startswith("[") and val_raw.endswith("]"):
                current_list_key = None
                inner = val_raw[1:-1].strip()
                items = [_strip_yaml_scalar(x) for x in inner.split(",") if x.strip()]
                current[key] = items
            else:
                current_list_key = None
                current[key] = _strip_yaml_scalar(val_raw)

    if current is not None:
        positions.append(current)

    return {"org": org_name, "positions": positions}


def render_organization_lua(data: dict[str, Any], org_override: str | None = None) -> tuple[str, int]:
    """Render v2 `config/organization.lua` from parsed v1 positions data."""
    org_name = org_override or str(data.get("org") or data.get("organization") or "acme")
    raw_positions = data.get("positions") or []
    if isinstance(raw_positions, dict):
        # Support mapping style: positions: { name: { ... } }
        items = []
        for k, v in raw_positions.items():
            entry = dict(v) if isinstance(v, dict) else {}
            entry.setdefault("name", str(k))
            items.append(entry)
        raw_positions = items

    lines = [
        "-- Generated by scripts/migrate-v1-data.py from v1 registry/positions.yaml",
        "-- Review unit boundaries, realms, and access rules before locking Benchfile.lock.",
        "",
        "return {",
        f"  org = {_lua_quote(org_name)},",
        "  positions = {",
    ]

    count = 0
    for pos in raw_positions:
        if not isinstance(pos, dict):
            continue
        name = str(pos.get("name") or pos.get("id") or "").strip()
        if not name:
            continue
        count += 1
        title = str(pos.get("title") or pos.get("role") or name)
        status = str(pos.get("status") or "active")
        unit = str(pos.get("unit") or pos.get("realm") or "core")
        runtime = str(pos.get("runtime") or pos.get("harness") or "claude")
        aliases = pos.get("aliases") or []
        if isinstance(aliases, str):
            aliases = [aliases]
        aliases = [str(a) for a in aliases if str(a).strip()]

        lines.append("    {")
        lines.append(f"      name = {_lua_quote(name)},")
        lines.append(f"      title = {_lua_quote(title)},")
        lines.append(f"      unit = {_lua_quote(unit)},")
        lines.append(f"      status = {_lua_quote(status)},")
        lines.append(f"      runtime = {_lua_quote(runtime)},")
        if aliases:
            lines.append(f"      aliases = {_lua_str_list(aliases)},")
        lines.append("    },")

    lines.append("  },")
    lines.append("}")
    lines.append("")
    return "\n".join(lines), count


def _ensure_events_schema(conn: sqlite3.Connection) -> None:
    conn.execute(
        """
        CREATE TABLE IF NOT EXISTS events (
            id TEXT PRIMARY KEY,
            ts TEXT NOT NULL,
            name TEXT NOT NULL,
            org TEXT,
            actor TEXT,
            session_id TEXT,
            machine_id TEXT,
            payload TEXT NOT NULL
        )
        """
    )


def migrate_sqlite_events(
    v1_db: Path,
    org: str,
    jsonl_out: Path | None,
    v2_db: Path | None,
    apply: bool,
) -> dict[str, Any]:
    """Export and optionally merge single-org events from a v1 SQLite `of.db`."""
    src = sqlite3.connect(f"file:{v1_db}?mode=ro", uri=True)
    src.row_factory = sqlite3.Row
    try:
        cols = [r[1] for r in src.execute("PRAGMA table_info(events)").fetchall()]
        if not cols:
            raise RuntimeError(f"no 'events' table found in {v1_db}")

        if "org" in cols:
            rows = src.execute("SELECT * FROM events WHERE org = ? ORDER BY rowid ASC", (org,)).fetchall()
        else:
            raise RuntimeError(f"events table in {v1_db} has no 'org' column; refusing unscoped export")
    finally:
        src.close()

    result: dict[str, Any] = {
        "v1_db": str(v1_db),
        "org": org,
        "matched_events": len(rows),
        "columns": cols,
        "jsonl_written": None,
        "v2_db_inserted": 0,
        "v2_db_backup": None,
    }

    if not apply:
        return result

    if jsonl_out is not None:
        jsonl_out.parent.mkdir(parents=True, exist_ok=True)
        with jsonl_out.open("w", encoding="utf-8") as fh:
            for row in rows:
                fh.write(json.dumps(dict(row), ensure_ascii=False, sort_keys=True) + "\n")
        result["jsonl_written"] = str(jsonl_out)

    if v2_db is not None:
        v2_db.parent.mkdir(parents=True, exist_ok=True)
        if v2_db.exists():
            stamp = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
            backup = v2_db.with_name(f"{v2_db.name}.bak-{stamp}")
            shutil.copy2(v2_db, backup)
            result["v2_db_backup"] = str(backup)

        dst = sqlite3.connect(str(v2_db))
        try:
            dst_cols = [r[1] for r in dst.execute("PRAGMA table_info(events)").fetchall()]
            if not dst_cols:
                _ensure_events_schema(dst)
                dst_cols = [r[1] for r in dst.execute("PRAGMA table_info(events)").fetchall()]

            common = [c for c in cols if c in dst_cols]
            if not common:
                raise RuntimeError("no common columns between v1 and v2 events tables")

            placeholders = ", ".join("?" for _ in common)
            col_sql = ", ".join(common)
            before = dst.total_changes
            with dst:
                dst.executemany(
                    f"INSERT OR IGNORE INTO events ({col_sql}) VALUES ({placeholders})",
                    [tuple(row[c] for c in common) for row in rows],
                )
            result["v2_db_inserted"] = dst.total_changes - before
        finally:
            dst.close()

    return result


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="One-time Organic Framework v1 -> v2 data migration helper (dry-run by default)."
    )
    parser.add_argument("--org", required=True, help="Organization slug (strictly scopes SQLite event migration)")
    parser.add_argument("--v1-positions", type=Path, help="Path to v1 registry/positions.yaml")
    parser.add_argument("--out-org-lua", type=Path, help="Output path for v2 config/organization.lua")
    parser.add_argument("--v1-db", type=Path, help="Path to v1 SQLite of.db (opened read-only)")
    parser.add_argument("--v2-db", type=Path, help="Optional target v2 SQLite of.db to merge events into")
    parser.add_argument("--out-jsonl", type=Path, help="Optional JSONL file to write exported single-org events")
    parser.add_argument("--apply", action="store_true", help="Write outputs (default is dry-run)")
    args = parser.parse_args(argv)

    if not re.fullmatch(r"[a-z0-9][a-z0-9_-]{0,63}", args.org):
        print(f"error: invalid --org slug: {args.org!r}", file=sys.stderr)
        return 2

    if not args.v1_positions and not args.v1_db:
        print("error: specify at least one of --v1-positions or --v1-db", file=sys.stderr)
        return 2

    summary: dict[str, Any] = {
        "ok": True,
        "mode": "apply" if args.apply else "dry-run",
        "org": args.org,
    }

    if args.v1_positions:
        if not args.v1_positions.is_file():
            print(f"error: --v1-positions not found: {args.v1_positions}", file=sys.stderr)
            return 2
        parsed = parse_positions_yaml(args.v1_positions)
        lua_text, count = render_organization_lua(parsed, org_override=args.org)
        out_path = args.out_org_lua or Path("config/organization.lua")
        summary["positions"] = {
            "source": str(args.v1_positions),
            "target": str(out_path),
            "count": count,
            "written": False,
        }
        if args.apply:
            out_path.parent.mkdir(parents=True, exist_ok=True)
            tmp = out_path.with_name(f".{out_path.name}.tmp.{os.getpid()}")
            tmp.write_text(lua_text, encoding="utf-8")
            tmp.replace(out_path)
            summary["positions"]["written"] = True

    if args.v1_db:
        if not args.v1_db.is_file():
            print(f"error: --v1-db not found: {args.v1_db}", file=sys.stderr)
            return 2
        summary["events"] = migrate_sqlite_events(
            v1_db=args.v1_db,
            org=args.org,
            jsonl_out=args.out_jsonl,
            v2_db=args.v2_db,
            apply=args.apply,
        )

    print(json.dumps(summary, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
