"""Dual-read bridge and YAML-to-Lua migrator for organization registries (`config/organization.lua`).

During the strangler-fig migration, an organization can live on either:
  - legacy `registry/positions.yaml`
  - new `config/organization.lua` (evaluated strictly inside Bench's closed OS-sandboxed Lua reader)

This module provides:
  - `load_org_config(org_dir)` — reads `config/organization.lua` if present, else `registry/positions.yaml`
  - `render_organization_lua(data)` — deterministic, human-readable Lua renderer
  - `migrate_to_lua(org_dir, dry_run=True)` — converts `registry/positions.yaml` -> `config/organization.lua`
    and verifies zero semantic drift by round-tripping through Bench's sandboxed Lua reader before writing.
"""

import datetime
import hashlib
import json
import os

import yaml

import of_benchpath

LIST_KEYS = frozenset({
    "positions", "units", "systems", "works", "goals", "conditions", "people",
    "delegations", "training_cards", "tools_excluded", "credential_roots",
    "protected_code", "paths", "aliases", "doers", "depends_on", "stages",
    "rules", "members", "tags", "keychain", "scopes", "readers", "writers",
    "allowed_positions", "owners", "watchers", "enabled_by", "uses",
})


def _load_bench():
    of_benchpath.ensure()
    import bench
    return bench


def _normalize_yaml(v):
    """Normalize YAML-native types (dates, datetimes, sets, None-omission) to plain JSON/Lua-compatible data."""
    if isinstance(v, datetime.datetime):
        return v.isoformat()
    if isinstance(v, datetime.date):
        return v.isoformat()
    if isinstance(v, dict):
        out = {}
        for k, val in v.items():
            if val is None:
                continue
            key = str(k) if not isinstance(k, (str, int)) or isinstance(k, bool) else k
            out[key] = _normalize_yaml(val)
        return out
    if isinstance(v, (list, tuple)):
        return [_normalize_yaml(x) for x in v if x is not None]
    return v


def _normalize_lua(v, key=None):
    """Normalize Lua JSON output: empty Lua tables `{}` decode as `{}` in JSON; restore `[]` for known list keys."""
    if isinstance(v, dict):
        if not v and key in LIST_KEYS:
            return []
        return {k: _normalize_lua(val, key=k) for k, val in v.items()}
    if isinstance(v, list):
        return [_normalize_lua(x) for x in v]
    return v


def _is_ident(k):
    return isinstance(k, str) and len(k) > 0 and (k[0].isalpha() or k[0] == "_") and all(c.isalnum() or c == "_" for c in k) and k not in {
        "and", "break", "do", "else", "elseif", "end", "false", "for", "function",
        "goto", "if", "in", "local", "nil", "not", "or", "repeat", "return",
        "then", "true", "until", "while",
    }


def _lua_pretty(v, bench_mod, depth=0):
    indent = "  " * depth
    child = "  " * (depth + 1)
    if isinstance(v, dict):
        if not v:
            return "{}"
        lines = ["{"]
        for k in v:
            val = v[k]
            if val is None:
                continue
            lhs = k if _is_ident(k) else f"[{bench_mod.lua_lit(k)}]"
            lines.append(f"{child}{lhs} = {_lua_pretty(val, bench_mod, depth + 1)},")
        lines.append(f"{indent}}}")
        return "\n".join(lines)
    if isinstance(v, list):
        if not v:
            return "{}"
        # Keep short scalar lists on one line for readability
        if len(v) <= 6 and all(isinstance(x, (str, int, float, bool)) and len(str(x)) <= 40 for x in v):
            return "{ " + ", ".join(bench_mod.lua_lit(x) for x in v) + " }"
        lines = ["{"]
        for x in v:
            lines.append(f"{child}{_lua_pretty(x, bench_mod, depth + 1)},")
        lines.append(f"{indent}}}")
        return "\n".join(lines)
    return bench_mod.lua_lit(v)


def render_organization_lua(data):
    """Render normalized registry dict DATA into a clean Lua module returning the table."""
    bench = _load_bench()
    norm = _normalize_yaml(data)
    header = (
        "-- config/organization.lua\n"
        "-- Organization structure, systems, units, positions, works, goals and credentials.\n"
        "-- Evaluated inside Bench's closed Lua reader.\n\n"
    )
    return header + "return " + _lua_pretty(norm, bench, 0) + "\n"


def _read_locked_organization_json(org_dir, lua_path, allow_stale=False):
    """Fast, zero-subprocess, sandbox-safe read from canonical JSON `Benchfile.lock`.
    When `allow_stale=False` (default), requires `config/organization.lua`'s SHA-256 digest
    to match the locked entry byte-for-byte. When `allow_stale=True`, returns the last locked
    snapshot even if the file drifted (for loud-warning resilience when live Lua evaluation
    cannot start inside a sandbox without systemd user D-Bus)."""
    lock_path = os.path.join(org_dir, "Benchfile.lock")
    if not os.path.isfile(lock_path):
        return None
    try:
        digest = None
        if not allow_stale:
            with open(lua_path, "rb") as fh:
                digest = "sha256:" + hashlib.sha256(fh.read()).hexdigest()
        with open(lock_path, "r", encoding="utf-8") as fh:
            doc = json.load(fh)
        pkgs = doc.get("packages") if isinstance(doc, dict) else None
        if not isinstance(pkgs, dict):
            return None
        for entry in pkgs.values():
            cfgs = entry.get("configs") if isinstance(entry, dict) else None
            if not isinstance(cfgs, dict):
                continue
            item = cfgs.get("config/organization.lua")
            if isinstance(item, dict) and isinstance(item.get("values"), dict):
                if allow_stale or item.get("digest") == digest:
                    return _normalize_lua(item["values"])
    except Exception:
        return None
    return None


_WARNED_STALE_LOCK = set()


def read_organization_lua(path):
    """Evaluate `config/organization.lua` (preferring SHA-256-verified `Benchfile.lock` JSON so
    sandboxed sessions without `systemd-run --user` D-Bus can read it cleanly, else Bench Lua,
    else falling back to the last locked `Benchfile.lock` snapshot with a loud stderr warning)."""
    import sys

    org_dir = os.path.dirname(os.path.dirname(os.path.abspath(path)))
    locked = _read_locked_organization_json(org_dir, path, allow_stale=False)
    if locked is not None:
        return locked
    try:
        bench = _load_bench()
        r = bench.read_file(path, bench.NO_WORDS, name=os.path.basename(path))
        got = r.get("returned")
        if not isinstance(got, dict):
            raise ValueError(f"{path}: expected `return {{ ... }}` table")
        if org_dir not in _WARNED_STALE_LOCK:
            _WARNED_STALE_LOCK.add(org_dir)
            sys.stderr.write(
                f"of: WARNING: {path} drifted from Benchfile.lock; evaluated live Lua. "
                f"Run `of-rs bench install --project {org_dir}` to re-lock.\n"
            )
        return _normalize_lua(got)
    except Exception as exc:
        stale = _read_locked_organization_json(org_dir, path, allow_stale=True)
        if stale is not None:
            if org_dir not in _WARNED_STALE_LOCK:
                _WARNED_STALE_LOCK.add(org_dir)
                sys.stderr.write(
                    f"of: WARNING: {path} drifted from Benchfile.lock and live Lua evaluation failed ({exc}). "
                    f"Using last locked snapshot from Benchfile.lock — run `of-rs bench install --project {org_dir}` to re-lock!\n"
                )
            return stale
        raise


def load_org_config(org_dir):
    """Dual-read bridge: read `config/organization.lua` if present, else `registry/positions.yaml`.
    Returns (source_kind, data) where source_kind is 'lua' or 'yaml'."""
    lua_path = os.path.join(org_dir, "config", "organization.lua")
    if os.path.isfile(lua_path):
        return "lua", read_organization_lua(lua_path)
    yaml_path = os.path.join(org_dir, "registry", "positions.yaml")
    if os.path.isfile(yaml_path):
        with open(yaml_path, "r", encoding="utf-8") as fh:
            return "yaml", _normalize_yaml(yaml.safe_load(fh) or {})
    raise FileNotFoundError(f"{org_dir}: neither config/organization.lua nor registry/positions.yaml found")


def diff_structures(a, b, path="$"):
    """Return list of human-readable semantic differences between normalized dicts A and B."""
    diffs = []
    # Empty list vs empty dict in Lua is indistinguishable unless key is in LIST_KEYS; treat {} == []
    if (a == [] and b == {}) or (a == {} and b == []):
        return diffs
    if type(a) is not type(b):
        # int vs float equality in JSON/Lua
        if isinstance(a, (int, float)) and isinstance(b, (int, float)) and not isinstance(a, bool) and not isinstance(b, bool):
            if a == b:
                return diffs
        diffs.append(f"{path}: type {type(a).__name__} != {type(b).__name__} ({a!r} vs {b!r})")
        return diffs
    if isinstance(a, dict):
        for k in sorted(set(a) | set(b), key=str):
            if k not in a:
                diffs.append(f"{path}.{k}: only in lua")
            elif k not in b:
                diffs.append(f"{path}.{k}: only in yaml")
            else:
                diffs.extend(diff_structures(a[k], b[k], f"{path}.{k}"))
    elif isinstance(a, list):
        if len(a) != len(b):
            diffs.append(f"{path}: list length {len(a)} != {len(b)}")
        else:
            for i, (x, y) in enumerate(zip(a, b)):
                diffs.extend(diff_structures(x, y, f"{path}[{i}]"))
    elif a != b:
        diffs.append(f"{path}: {a!r} != {b!r}")
    return diffs


def migrate_to_lua(org_dir, dry_run=True, out_path=None):
    """Convert ORG_DIR/registry/positions.yaml to Lua, round-trip verify via Bench's sandboxed Lua reader,
    and optionally write to ORG_DIR/config/organization.lua (or OUT_PATH).
    Returns {'yaml_bytes': int, 'lua_bytes': int, 'diffs': [...], 'written': str|None}."""
    yaml_path = os.path.join(org_dir, "registry", "positions.yaml")
    with open(yaml_path, "r", encoding="utf-8") as fh:
        raw_text = fh.read()
    yaml_data = _normalize_yaml(yaml.safe_load(raw_text) or {})
    lua_text = render_organization_lua(yaml_data)

    # Round-trip through Bench's closed sandboxed Lua reader
    bench = _load_bench()
    r = bench.evaluate({"organization.lua": lua_text}, "organization.lua", bench.NO_WORDS, name="organization.lua")
    lua_data = _normalize_lua(r.get("returned") or {})
    diffs = diff_structures(yaml_data, lua_data)

    written = None
    if not dry_run and not diffs:
        target = out_path or os.path.join(org_dir, "config", "organization.lua")
        os.makedirs(os.path.dirname(target), exist_ok=True)
        with open(target, "w", encoding="utf-8") as fh:
            fh.write(lua_text)
        written = target
    return {
        "yaml_bytes": len(raw_text.encode("utf-8")),
        "lua_bytes": len(lua_text.encode("utf-8")),
        "diffs": diffs,
        "written": written,
        "positions": len(lua_data.get("positions") or []),
        "systems": len(lua_data.get("systems") or []),
        "works": len(lua_data.get("works") or []),
    }


def main(argv=None):
    import argparse
    import sys

    ap = argparse.ArgumentParser(
        prog="of_org_lua.py",
        description="Convert registry/positions.yaml to config/organization.lua with zero-drift Lua round-trip verification.",
    )
    ap.add_argument("org_dir", help="Path to the organization repository containing registry/positions.yaml")
    ap.add_argument("--apply", action="store_true", help="Write config/organization.lua (default is dry-run)")
    ap.add_argument("--out", default=None, help="Optional output path (defaults to <org_dir>/config/organization.lua)")
    args = ap.parse_args(argv)

    res = migrate_to_lua(os.path.expanduser(args.org_dir), dry_run=not args.apply, out_path=args.out)
    print(json.dumps(res, indent=2))
    if res["diffs"]:
        sys.stderr.write(f"ERROR: {len(res['diffs'])} semantic diff(s) detected; refusing to write.\n")
        return 1
    if not args.apply:
        sys.stderr.write("Dry-run passed with 0 semantic diffs. Re-run with --apply to write config/organization.lua.\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
