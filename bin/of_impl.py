"""Per-organization OF implementation switcher and dispatcher.

Allows multiple OF implementations (for example `v1` legacy Python monolith and `v2` Lua + Bench rebuild)
to coexist on the same machine, with each organization in `~/.config/of/orgs.yaml` selecting its own
implementation via `implementation: <name>` and falling back to `~/.config/of/implementations.yaml`'s
`default`. Switching a team between implementations or rolling back is a single atomic config update,
without rewriting harness settings or symlinks on each switch.
"""

import json
import os
import re
import stat
import subprocess
import sys
import tempfile

import yaml

IMPL_NAME = re.compile(r"^[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}$")
SHIM_TOOLS = ("of", "of-hook", "of-statusline")


class ImplError(Exception):
    pass


def config_dir():
    return os.path.realpath(os.path.expanduser(os.environ.get("OF_CONFIG_DIR") or "~/.config/of"))


def impl_file():
    return os.path.join(config_dir(), "implementations.yaml")


def orgs_file():
    return os.path.join(config_dir(), "orgs.yaml")


def _atomic_write_yaml(path, data):
    os.makedirs(os.path.dirname(path), mode=0o700, exist_ok=True)
    fd, tmp = tempfile.mkstemp(dir=os.path.dirname(path), prefix=f".{os.path.basename(path)}.")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            yaml.safe_dump(data, fh, sort_keys=False, allow_unicode=True)
        os.chmod(tmp, 0o600)
        os.replace(tmp, path)
    finally:
        if os.path.exists(tmp):
            os.unlink(tmp)


def _read_yaml(path):
    if not os.path.isfile(path):
        return {}
    with open(path, "r", encoding="utf-8") as fh:
        return yaml.safe_load(fh) or {}


def load_implementations():
    """Return {'default': name|None, 'implementations': {name: {path, bench?, description?}}}."""
    doc = _read_yaml(impl_file())
    if not isinstance(doc, dict):
        raise ImplError(f"{impl_file()}: expected a YAML mapping")
    raw = doc.get("implementations") or {}
    if not isinstance(raw, dict):
        raise ImplError(f"{impl_file()}: implementations must be a mapping")
    impls = {}
    for name, cfg in raw.items():
        if not isinstance(name, str) or not IMPL_NAME.fullmatch(name):
            raise ImplError(f"{impl_file()}: invalid implementation name {name!r}")
        if not isinstance(cfg, dict) or not cfg.get("path"):
            raise ImplError(f"{impl_file()}: implementation {name!r} needs a path")
        entry = {"path": os.path.realpath(os.path.expanduser(str(cfg["path"])))}
        if cfg.get("bench"):
            entry["bench"] = os.path.realpath(os.path.expanduser(str(cfg["bench"])))
        if cfg.get("description"):
            entry["description"] = str(cfg["description"])
        impls[name] = entry
    default = doc.get("default")
    if default is not None and default not in impls:
        raise ImplError(f"{impl_file()}: default {default!r} is not in implementations")
    return {"default": default, "implementations": impls}


def save_implementations(data):
    _atomic_write_yaml(impl_file(), data)


def load_orgs():
    doc = _read_yaml(orgs_file())
    if not isinstance(doc, dict):
        return {"orgs": []}
    return doc


def org_name(entry):
    if not isinstance(entry, dict):
        return None
    if entry.get("name"):
        return str(entry["name"])
    p = entry.get("path")
    return os.path.basename(os.path.normpath(os.path.expanduser(str(p)))) if p else None


def _abs_org_path(raw_path, base_dir):
    p = os.path.expanduser(str(raw_path))
    if not os.path.isabs(p):
        p = os.path.join(base_dir, p)
    return os.path.realpath(p)


def org_match_paths(entry, base_dir):
    out = []
    if entry.get("path"):
        out.append(_abs_org_path(entry["path"], base_dir))
    for p in entry.get("paths") or []:
        out.append(_abs_org_path(p, base_dir))
    return out


def match_org_by_path(target_path, orgs_doc=None):
    """Longest-prefix match of TARGET_PATH against orgs.yaml path/paths."""
    if not target_path:
        return None
    orgs_doc = orgs_doc if orgs_doc is not None else load_orgs()
    base_dir = os.path.dirname(os.path.abspath(orgs_file()))
    try:
        real = os.path.realpath(os.path.expanduser(str(target_path)))
    except OSError:
        return None
    best = None
    best_len = -1
    for entry in orgs_doc.get("orgs") or []:
        if not isinstance(entry, dict):
            continue
        for prefix in org_match_paths(entry, base_dir):
            if real == prefix or real.startswith(prefix + os.sep):
                if len(prefix) > best_len:
                    best = entry
                    best_len = len(prefix)
    return best


def find_org(name, orgs_doc=None):
    orgs_doc = orgs_doc if orgs_doc is not None else load_orgs()
    for entry in orgs_doc.get("orgs") or []:
        if org_name(entry) == name:
            return entry
    return None


def active_bench_path(checkout_path):
    """If CHECKOUT_PATH matches a registered implementation with `bench:`, return that path."""
    if not os.path.isfile(impl_file()):
        return None
    data = load_implementations()
    real = os.path.realpath(checkout_path)
    env_impl = os.environ.get("OF_IMPL")
    if env_impl and env_impl in data["implementations"]:
        entry = data["implementations"][env_impl]
        if os.path.realpath(entry["path"]) == real and entry.get("bench"):
            return entry["bench"]
    for entry in data["implementations"].values():
        if os.path.realpath(entry["path"]) == real and entry.get("bench"):
            return entry["bench"]
    return None


def _extract_flag(argv, flag):
    for i, a in enumerate(argv):
        if a == flag and i + 1 < len(argv):
            return argv[i + 1]
        if a.startswith(flag + "="):
            return a.split("=", 1)[1]
    return None


def _extract_hook_path(stdin_bytes):
    if not stdin_bytes:
        return None
    try:
        payload = json.loads(stdin_bytes.decode("utf-8", "replace"))
    except ValueError:
        return None
    if not isinstance(payload, dict):
        return None
    for key in ("cwd", "transcript_path"):
        if isinstance(payload.get(key), str) and payload[key]:
            return payload[key]
    ws = payload.get("workspace")
    if isinstance(ws, dict):
        for key in ("current_dir", "project_dir"):
            if isinstance(ws.get(key), str) and ws[key]:
                return ws[key]
    return None


def resolve(tool="of", argv=(), env=None, cwd=None, stdin_bytes=None):
    """Resolve which registered OF implementation should handle this invocation.

    Returns {'name': str, 'path': str, 'bench': str|None, 'org': str|None, 'reason': str, 'executable': str}.
    """
    env = env if env is not None else os.environ
    cwd = cwd or os.getcwd()
    data = load_implementations()
    impls = data["implementations"]
    if not impls:
        raise ImplError(f"no implementations registered in {impl_file()}; run `of-switch add <name> <path>`")
    orgs_doc = load_orgs()

    chosen_name = None
    chosen_org = None
    reason = None

    # 1. Explicit env override (must be a registered implementation name)
    env_impl = env.get("OF_IMPL")
    if env_impl:
        if env_impl not in impls:
            raise ImplError(f"OF_IMPL={env_impl!r} is not registered in {impl_file()} "
                            f"(known: {', '.join(sorted(impls))})")
        chosen_name = env_impl
        reason = f"OF_IMPL={env_impl}"

    # 2. Resolve org from CLI flags, env, hook payload, or cwd
    if chosen_name is None:
        org_flag = _extract_flag(argv, "--org") or env.get("OF_ORG")
        entry = find_org(org_flag, orgs_doc) if org_flag else None
        if entry is not None:
            chosen_org = org_name(entry)
            if entry.get("implementation"):
                chosen_name = str(entry["implementation"])
                reason = f"org {chosen_org} (--org/OF_ORG)"
        if chosen_name is None:
            proj = _extract_flag(argv, "--project")
            if proj:
                entry = match_org_by_path(proj, orgs_doc)
                if entry is not None:
                    chosen_org = org_name(entry)
                    if entry.get("implementation"):
                        chosen_name = str(entry["implementation"])
                        reason = f"org {chosen_org} (--project)"
        if chosen_name is None and (tool in ("of-hook", "of-statusline") or (tool == "of" and argv[:1] == ["hook"])) and stdin_bytes:
            hook_path = _extract_hook_path(stdin_bytes)
            if hook_path:
                entry = match_org_by_path(hook_path, orgs_doc)
                if entry is not None:
                    chosen_org = org_name(entry)
                    if entry.get("implementation"):
                        chosen_name = str(entry["implementation"])
                        reason = f"org {chosen_org} (hook payload)"
        if chosen_name is None:
            entry = match_org_by_path(cwd, orgs_doc)
            if entry is not None:
                chosen_org = org_name(entry)
                if entry.get("implementation"):
                    chosen_name = str(entry["implementation"])
                    reason = f"org {chosen_org} (cwd)"

    # 3. Fallback to default implementation
    if chosen_name is None:
        if not data["default"]:
            raise ImplError(f"no default implementation set in {impl_file()}")
        chosen_name = data["default"]
        reason = "default"

    if chosen_name not in impls:
        raise ImplError(f"implementation {chosen_name!r} (from {reason}) is not in {impl_file()}")

    entry = impls[chosen_name]
    exe = os.path.join(entry["path"], "bin", tool)
    if not os.path.isfile(exe):
        raise ImplError(f"implementation {chosen_name!r} has no {exe}")
    return {
        "name": chosen_name,
        "path": entry["path"],
        "bench": entry.get("bench"),
        "org": chosen_org,
        "reason": reason,
        "executable": exe,
    }


def add_implementation(name, path, bench=None, description=None, make_default=False):
    if not IMPL_NAME.fullmatch(name):
        raise ImplError(f"invalid implementation name {name!r}")
    real = os.path.realpath(os.path.expanduser(path))
    if not os.path.isfile(os.path.join(real, "bin", "of")):
        raise ImplError(f"{real}: no bin/of found")
    entry = {"path": real}
    if bench:
        breal = os.path.realpath(os.path.expanduser(bench))
        if not os.path.isfile(os.path.join(breal, "bin", "bench.py")):
            raise ImplError(f"{breal}: no bin/bench.py found")
        entry["bench"] = breal
    if description:
        entry["description"] = description
    data = load_implementations() if os.path.isfile(impl_file()) else {"default": None, "implementations": {}}
    data["implementations"][name] = entry
    if make_default or data["default"] is None:
        data["default"] = name
    save_implementations(data)
    return entry


def remove_implementation(name):
    data = load_implementations()
    if name not in data["implementations"]:
        raise ImplError(f"no implementation {name!r}")
    if data["default"] == name:
        raise ImplError(f"cannot remove {name!r}: it is the default implementation")
    orgs_doc = load_orgs()
    used_by = [org_name(o) for o in orgs_doc.get("orgs") or [] if isinstance(o, dict) and o.get("implementation") == name]
    if used_by:
        raise ImplError(f"cannot remove {name!r}: used by {', '.join(used_by)}")
    del data["implementations"][name]
    save_implementations(data)


def set_default(name):
    data = load_implementations()
    if name not in data["implementations"]:
        raise ImplError(f"unknown implementation {name!r} (known: {', '.join(sorted(data['implementations']))})")
    data["default"] = name
    save_implementations(data)


def set_org_implementation(org, impl):
    """Bind ORG in orgs.yaml to IMPL (or clear override with 'default')."""
    data = load_implementations()
    if impl != "default" and impl not in data["implementations"]:
        raise ImplError(f"unknown implementation {impl!r} (known: {', '.join(sorted(data['implementations']))})")
    doc = load_orgs()
    entry = find_org(org, doc)
    if entry is None:
        known = [org_name(o) for o in doc.get("orgs") or [] if org_name(o)]
        raise ImplError(f"unknown org {org!r} in {orgs_file()} (known: {', '.join(known) or 'none'})")
    if impl == "default":
        entry.pop("implementation", None)
    else:
        entry["implementation"] = impl
    _atomic_write_yaml(orgs_file(), doc)
    return entry


def _git_head(folder):
    try:
        r = subprocess.run(["git", "-C", folder, "rev-parse", "--abbrev-ref", "HEAD"],
                           capture_output=True, text=True, timeout=3)
        b = r.stdout.strip() if r.returncode == 0 else "?"
        r2 = subprocess.run(["git", "-C", folder, "rev-parse", "--short", "HEAD"],
                            capture_output=True, text=True, timeout=3)
        c = r2.stdout.strip() if r2.returncode == 0 else "?"
        return f"{b}@{c}"
    except OSError:
        return "?"


def check_all():
    """Validate every registered implementation and org binding. Returns list of problem strings."""
    problems = []
    if not os.path.isfile(impl_file()):
        return [f"{impl_file()} does not exist yet"]
    data = load_implementations()
    for name, entry in sorted(data["implementations"].items()):
        for tool in SHIM_TOOLS:
            p = os.path.join(entry["path"], "bin", tool)
            if not os.path.isfile(p):
                problems.append(f"{name}: missing {p}")
        if entry.get("bench"):
            bp = os.path.join(entry["bench"], "bin", "bench.py")
            if not os.path.isfile(bp):
                problems.append(f"{name}: missing bench at {bp}")
    orgs_doc = load_orgs()
    for entry in orgs_doc.get("orgs") or []:
        o = org_name(entry)
        imp = entry.get("implementation")
        if imp and imp not in data["implementations"]:
            problems.append(f"org {o}: references unknown implementation {imp!r}")
    return problems


def format_status():
    if not os.path.isfile(impl_file()):
        return f"No {impl_file()} configured yet. Run `of-switch add v1 <path>` to register implementations."
    data = load_implementations()
    lines = [f"Config: {impl_file()}", f"Default: {data['default'] or '(none)'}", "", "Implementations:"]
    for name, entry in sorted(data["implementations"].items()):
        mark = "*" if name == data["default"] else " "
        rev = _git_head(entry["path"])
        bench_note = f"  bench={entry['bench']}" if entry.get("bench") else ""
        desc = f"  ({entry['description']})" if entry.get("description") else ""
        lines.append(f" {mark} {name:<12} {entry['path']} [{rev}]{bench_note}{desc}")
    orgs_doc = load_orgs()
    lines.append("")
    lines.append("Organizations:")
    for entry in orgs_doc.get("orgs") or []:
        o = org_name(entry)
        pin = entry.get("implementation")
        eff = pin or data["default"] or "(none)"
        src = "pinned" if pin else "default"
        lines.append(f"   {o:<26} -> {eff:<12} ({src})")
    return "\n".join(lines)


def install_shims(bin_dir, dispatch_script, dry_run=True):
    """Install thin wrapper shims in BIN_DIR that delegate to DISPATCH_SCRIPT."""
    bin_dir = os.path.realpath(os.path.expanduser(bin_dir))
    dispatch_script = os.path.realpath(dispatch_script)
    actions = []
    for tool in SHIM_TOOLS:
        target = os.path.join(bin_dir, tool)
        body = (
            "#!/bin/sh\n"
            f'exec "{sys.executable}" "{dispatch_script}" "{tool}" "$@"\n'
        )
        actions.append((target, body))
        if not dry_run:
            os.makedirs(bin_dir, exist_ok=True)
            fd, tmp = tempfile.mkstemp(dir=bin_dir, prefix=f".{tool}.")
            try:
                with os.fdopen(fd, "w", encoding="utf-8") as fh:
                    fh.write(body)
                os.chmod(tmp, 0o755)
                os.replace(tmp, target)
            finally:
                if os.path.exists(tmp):
                    os.unlink(tmp)
    return actions
