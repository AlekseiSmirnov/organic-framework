"""of capacity: model limits as a budgeted resource (docs/capacity.md).

The founder has several Claude accounts, one per config dir (`~/.claude`, `~/.claude-<name>`).
Each has a 5-hour and a 7-day window. When one runs out, the positions running on it move to
another: a Workplace change with the same holder (RFC 0001 v3 §5.6).

  status   per config dir: the account, logged in or not, both windows (utilization, reset), and
           the positions and sessions running on it. Active sessions report their windows through the
           status line. Accounts without recent readings use a minimal `claude -p` probe on the cheapest model.

Pure functions take their inputs; the CLI (`bin/of`) wires them to the registries and the disk.
"""

import calendar
from datetime import datetime, timezone
import glob
import hashlib
import json
import math
import os
import sqlite3
import stat
import subprocess
import sys
import tempfile
import time

import of_events

STATE_DIR = of_events.STATE_DIR
PROBE_EVERY_MIN = 30
PASSIVE_MAX_AGE_S = 1800
PASSIVE_FILE_LIMIT = 5
PASSIVE_MAX_BYTES = 64 * 1024
PASSIVE_TAIL_BYTES = 256 * 1024  # a transcript tail read for its last real response
PROBE_MODEL = "haiku"
PROBE_PROMPT = "Reply with the single word: ok"
PROBE_TIMEOUT_S = 120
THRESHOLDS = {"seven_day": 90, "five_hour": 95}   # a position's account past these: propose a move
WINDOWS = ("five_hour", "seven_day")


def _iso(t):
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(t))


def _reading_iso(t):
    """Keep subsecond precision when comparing a probe with a session file."""
    return datetime.fromtimestamp(t, timezone.utc).isoformat().replace("+00:00", "Z")


def _ts(iso):
    try:
        t = datetime.fromisoformat(iso.replace("Z", "+00:00"))
        return (t if t.tzinfo else t.replace(tzinfo=timezone.utc)).timestamp()
    except (ValueError, TypeError, AttributeError, OverflowError):
        return None


# ------------------------------------------------------------ config dirs

def config_dirs(home=None):
    """The machine's accounts, sorted (docs/accounts.md): the folders listed in ~/.config/of/accounts.yaml, else
    `~/.claude` and every `~/.claude-<name>` directory (of_accounts.discovered)."""
    import of_accounts
    return of_accounts.dirs(home)


def short(d, home=None):
    home = home or os.path.expanduser("~")
    return "~" + d[len(home):] if d.startswith(home + "/") else d


def account_file(d, home=None):
    """The default dir keeps its account in ~/.claude.json; a named dir in <dir>/.claude.json."""
    home = home or os.path.expanduser("~")
    if os.path.normpath(d) == os.path.join(home, ".claude"):
        return os.path.join(home, ".claude.json")
    return os.path.join(d, ".claude.json")


def account_of(d, home=None):
    try:
        with open(account_file(d, home)) as fh:
            return (json.load(fh).get("oauthAccount") or {}).get("emailAddress") or None
    except Exception:
        return None


_API_BILLING_TOKENS = ("api", "console", "payg", "usage", "credit", "prepaid")
_SUB_ORG_TYPES = ("pro", "max", "ultra", "team", "enterprise")


def account_billing(d, home=None, policy=None, accounts=None):
    """Billing model for a Claude config dir (no secrets): {billing: 'subscription'|'api'|'unknown', plan, tier,
    monthly_usd}. Explicit `billing` and `monthly_usd` in accounts.yaml win; otherwise read from the profile's
    non-secret `oauthAccount` fields (`billingType`, `organizationType`, `organizationRateLimitTier`,
    `subscriptionCreatedAt`) and capacity.yaml `tiers:`."""
    import of_accounts
    norm = of_accounts.expand(d, home)
    billing, monthly_usd = None, None
    for e in of_accounts.entries(home) if accounts is None else accounts:
        if isinstance(e, dict) and e.get("config_dir") and of_accounts.expand(e["config_dir"], home) == norm:
            b = str(e.get("billing") or "").strip().lower()
            if b in of_accounts.BILLING_KINDS:
                billing = b
            m = e.get("monthly_usd")
            if isinstance(m, (int, float)) and not isinstance(m, bool) and m >= 0:
                monthly_usd = float(m)
            break
    try:
        with open(account_file(norm, home)) as fh:
            oa = json.load(fh).get("oauthAccount") or {}
    except Exception:
        oa = {}
    plan = oa.get("planDisplayName") or oa.get("organizationType") or None
    tier = oa.get("organizationRateLimitTier") or None
    if billing is None:
        bt = str(oa.get("billingType") or "").lower()
        ot = str(oa.get("organizationType") or "").lower()
        rt = str(tier or "").lower()
        if "subscription" in bt:
            billing = "subscription"
        elif bt and any(tok in bt for tok in _API_BILLING_TOKENS):
            billing = "api"
        elif ot in ("api", "console", "api_console"):
            billing = "api"
        elif ot.startswith("claude_") or ot in _SUB_ORG_TYPES:
            billing = "subscription"
        elif rt.startswith("default_claude_") or rt in TIER_WEEK_USD:
            billing = "subscription"
        elif oa.get("subscriptionCreatedAt"):
            billing = "subscription"
    if billing is None or tier is None:
        pol = load_policy() if policy is None else policy
        tiers = pol.get("tiers") or {}
        if isinstance(tiers, dict):
            norm_tiers = {of_accounts.expand(k, home): v for k, v in tiers.items() if isinstance(k, str)}
            pol_tier = norm_tiers.get(norm)
            if pol_tier:
                tier = tier or pol_tier
                if billing is None and (str(pol_tier).startswith("default_claude_") or pol_tier in TIER_WEEK_USD):
                    billing = "subscription"
    return {"billing": billing or "unknown", "plan": plan, "tier": tier, "monthly_usd": monthly_usd}


# --------------------------------------------------------------- sessions

def _alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    except Exception:
        return False


def live_sessions(d, alive=_alive):
    """The harness's live sessions in this config dir: `<dir>/sessions/<pid>.json` whose pid runs."""
    out = []
    for path in sorted(glob.glob(os.path.join(d, "sessions", "*.json"))):
        try:
            with open(path) as fh:
                j = json.load(fh)
            if not alive(int(j["pid"])):
                continue
            out.append({"pid": j["pid"], "session": j.get("sessionId"), "status": j.get("status"),
                        "name": j.get("name"), "cwd": j.get("cwd"), "file": path, "started": j.get("startedAt"),
                        "kind": j.get("kind")})
        except Exception:
            continue
    return out


def positions_by_dir(positions, sessions):
    """sessions: {config dir: live_sessions(dir)}. Returns {dir: {positions, others, sessions, busy}}:
    the registry positions whose holder session runs there, the live sessions no position claims."""
    by_session = {}
    for p in positions:
        s = ((p.get("holder") or {}).get("session") or "").strip()
        if s:
            by_session[s] = p
    out = {}
    for d, ss in sessions.items():
        names, others, by_org = [], [], {}
        for s in ss:
            p = by_session.get(s["session"])
            if p:
                names.append(p["name"])
                by_org.setdefault(p.get("_org") or "?", []).append(p["name"])
            else:
                others.append(s.get("name") or (s.get("session") or "")[:8])
        out[d] = {"positions": names, "by_org": by_org, "others": others, "sessions": len(ss),
                  "busy": sum(1 for s in ss if s.get("status") == "busy")}
    return out


def dir_of_position(p, sessions):
    s = ((p.get("holder") or {}).get("session") or "").strip()
    for d, ss in sessions.items():
        if any(x["session"] == s for x in ss):
            return d
    return None


# ------------------------------------------------------------------ probe

def is_default(d, home=None):
    """`~/.claude` is the default dir: the harness uses it with CLAUDE_CONFIG_DIR *unset*. Setting the
    variable to ~/.claude gives a different identity (`~/.claude/.claude.json`, not `~/.claude.json`),
    which is not logged in: a probe or a resume must unset it instead (found 2026-11-06)."""
    home = home or os.path.expanduser("~")
    return os.path.normpath(os.path.expanduser(d)) == os.path.join(home, ".claude")


def probe_env(d, home=None):
    """The environment of every automation step (AGENTS.md): the target config dir, no herdr binding
    for the nested run, no SSH agent, OF_AUTOMATION."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("HERDR_") and k != "CLAUDE_CODE_SESSION_ID"}
    env.update({
        "CLAUDE_CONFIG_DIR": d,
        "OF_AUTOMATION": "1",
        "SSH_AUTH_SOCK": "",
        "OF_PROBE": "1",
        "DISABLE_TELEMETRY": "1",
        "DISABLE_ERROR_REPORTING": "1",
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
        "CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY": "1",
    })
    import pwd  # the harness finds its login in the keychain by user name: a bare job environment lacks it
    user = pwd.getpwuid(os.getuid()).pw_name
    env.setdefault("USER", user)
    env.setdefault("LOGNAME", user)
    env.setdefault("HOME", os.path.expanduser("~"))
    if is_default(d, home):
        env.pop("CLAUDE_CONFIG_DIR")
    return env


def claude_bin():
    """launchd and systemd jobs run with a short PATH (no ~/.local/bin): look in the usual places too."""
    import shutil
    found = shutil.which("claude")
    if found:
        return found
    for c in ("~/.local/bin/claude", "/opt/homebrew/bin/claude", "/usr/local/bin/claude"):
        c = os.path.expanduser(c)
        if os.path.exists(c):
            return c
    return "claude"


def probe_command(model=PROBE_MODEL):
    """No hooks (the probe is not a session of any position, so the recorder must not see it), no MCP servers (half
    the cost of a plain call, and nothing spawned) and no transcript: its folder is fresh for each process, so every
    probe left one under a project folder of its own (of_review on organic-framework PR 600: 31 on one machine)."""
    return [claude_bin(), "-p", PROBE_PROMPT, "--model", model, "--output-format", "stream-json", "--verbose",
            "--max-turns", "1", "--settings", '{"disableAllHooks": true}', "--strict-mcp-config",
            "--no-session-persistence"]


def pct(u):
    """Utilization as a whole percent. The CLI reports a fraction (0.99) today; older builds whole percents."""
    if u is None:
        return None
    return int(round(u * 100)) if isinstance(u, float) or u <= 1 else int(u)


def parse_probe(lines, stderr, returncode):
    """The reading from one probe's stream: the `rate_limit_event` (windows) and the `result` (cost)."""
    r = {"logged_in": False, "status": None, "overage": None, "windows": {}, "error": None,
         "probe": {"model": None, "cost_usd": None, "tokens": None, "duration_ms": None}}
    result = None
    for line in lines:
        try:
            j = json.loads(line)
        except ValueError:
            continue
        if j.get("type") == "rate_limit_event":
            info = j.get("rate_limit_info") or {}
            r["logged_in"] = True
            r["status"] = info.get("status")
            r["overage"] = info.get("overageDisabledReason") or info.get("overageStatus")
            for w, v in (info.get("unifiedWindows") or {}).items():
                r["windows"][w] = {"utilization": pct(v.get("utilization")), "status": v.get("status"),
                                   "resets_at": _iso(v["resetsAt"]) if v.get("resetsAt") else None}
        elif j.get("type") == "result":
            result = j
    if result:
        u = result.get("usage") or {}
        mu = result.get("modelUsage") or {}
        r["probe"].update({
            "model": next(iter(mu), None),
            "cost_usd": result.get("total_cost_usd"),
            "duration_ms": result.get("duration_ms"),
            "tokens": {"input": u.get("input_tokens", 0), "output": u.get("output_tokens", 0),
                       "cache_read": u.get("cache_read_input_tokens", 0),
                       "cache_creation": u.get("cache_creation_input_tokens", 0)}})
        if result.get("is_error") and not r["logged_in"]:
            r["error"] = str(result.get("result") or result.get("subtype"))[:300]
    if not r["logged_in"]:
        err = (stderr or "").strip().splitlines()
        r["error"] = r["error"] or (err[-1][:300] if err else f"no reading (exit {returncode})")
        r["probe"]["cost_usd"] = r["probe"]["cost_usd"] if result else None
        # only the harness saying so means "not logged in", an expired login among it (2026-11-24: "this login reached
        # its time limit"); a missing binary or a timeout is no reading
        said = " ".join([r["error"] or "", stderr or "", str((result or {}).get("result") or "")]).lower()
        login_errors = ("not logged in", "/login", "this login reached its time limit")
        r["logged_in"] = False if any(phrase in said for phrase in login_errors) else None
    return r


def _drop_empty_project(d, cwd):
    """The project folder a probe's start leaves in config dir `d` for its fresh folder `cwd`: with no transcript
    (probe_command), Claude Code still makes it with an empty memory folder, one per process and account. Removed
    while empty; os.rmdir removes nothing else."""
    proj = os.path.join(d, "projects", folder_key(os.path.realpath(cwd)))
    for x in (os.path.join(proj, "memory"), proj):
        try:
            os.rmdir(x)
        except OSError:
            return


def probe(d, now=None, runner=subprocess.run):
    """One minimal call on the cheapest model, from a neutral cwd (no project instructions to load): a fresh folder
    of its own process outside OF's state folder, which a session's sandbox can write on Linux, so no project settings
    or instructions are planted where the probe reads them (of_events.model_cwd; of_platform, message
    01a20515-b293)."""
    now = now or time.time()
    cwd = of_events.model_cwd()
    try:
        out = runner(probe_command(), cwd=cwd, env=probe_env(d), capture_output=True, text=True,
                     timeout=PROBE_TIMEOUT_S)
        r = parse_probe(out.stdout.splitlines(), out.stderr, out.returncode)
    except FileNotFoundError:
        r = parse_probe([], "claude not found", 127)
    except subprocess.TimeoutExpired:
        r = parse_probe([], f"probe timed out after {PROBE_TIMEOUT_S}s", 124)
    _drop_empty_project(d, cwd)
    r.update({"config_dir": d, "account": account_of(d), "observed_at": _reading_iso(now)})
    return r


# ------------------------------------------------------------- status line

def ensure_statusline(config_dir, log=print):
    """Install the capacity writer in a Claude account that has no status line."""
    path = os.path.realpath(os.path.join(config_dir, "settings.json"))
    command = os.path.join(os.path.dirname(os.path.realpath(__file__)), "of-statusline")
    try:
        with open(path) as fh:
            settings = json.load(fh)
            mode = stat.S_IMODE(os.fstat(fh.fileno()).st_mode)
    except FileNotFoundError:
        settings, mode = {}, 0o600
    if not isinstance(settings, dict):
        raise ValueError(f"{path} must contain a JSON object")
    if "statusLine" in settings:
        current = settings["statusLine"]
        if not isinstance(current, dict) or current.get("command") != command or current.get("type") != "command":
            log(f"{config_dir} keeps its own statusLine. Passive capacity readings are unavailable for this account.")
        return False
    settings["statusLine"] = {"type": "command", "command": command}
    fd, tmp = tempfile.mkstemp(dir=os.path.dirname(path), prefix=".settings.")
    try:
        with os.fdopen(fd, "w") as fh:
            json.dump(settings, fh, indent=2)
            fh.write("\n")
            os.fchmod(fh.fileno(), mode)
        os.replace(tmp, path)
    finally:
        if os.path.exists(tmp):
            os.unlink(tmp)
    return True


def _statusline_files():
    """List completed status line files, including the default account's hidden files."""
    root = os.path.join(STATE_DIR, "capacity", "statusline")
    try:
        with os.scandir(root) as entries:
            for entry in entries:
                if not entry.name.endswith(".json"):
                    continue
                account, _, session = entry.name[:-5].rpartition("--")
                if not account or not session:
                    continue
                try:
                    if entry.is_file(follow_symlinks=False):
                        yield account, (entry.stat(follow_symlinks=False).st_mtime_ns, session, entry.path)
                except OSError:
                    continue
    except OSError:
        return


def _passive_candidates(now, max_age_s):
    by_account = {}
    for account, file in _statusline_files():
        if file[0] / 1e9 >= now - max_age_s:
            by_account.setdefault(account, []).append(file)
    return {account: sorted(files, reverse=True)[:PASSIVE_FILE_LIMIT] for account, files in by_account.items()}


def _read_regular(path, limit, tail=False):
    """At most `limit` bytes of a regular file (its last ones with `tail`), opened without following a link and
    without blocking; None for anything else. A path can come from a file an agent session may write, and a FIFO
    there would hold the listener's 15-second watch (of_review, PR 477: no return in 8 s)."""
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | getattr(os, "O_NOFOLLOW", 0))
    except (OSError, ValueError, TypeError):
        return None
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            return None
        if tail and st.st_size > limit:
            os.lseek(fd, st.st_size - limit, os.SEEK_SET)
        out, left = [], limit
        while left > 0:
            chunk = os.read(fd, min(left, 1 << 16))
            if not chunk:
                break
            out.append(chunk)
            left -= len(chunk)
        return b"".join(out), st
    except OSError:
        return None
    finally:
        os.close(fd)


def _reading_time(data, mtime, projects=None):
    """When a status line file's rate_limits were current: its session's last transcript write, never later than the
    file's own time. The status line redraws an idle session too, with the rate_limits of its last API response, which
    can be days old (2026-11-20: an idle session on a spent account read its week at 0% while a probe read 100%), and
    a session's transcript is written at each response. The transcript must be a regular file inside the account's own
    `projects` folder (`projects`; of_review, PR 477). None when it cannot be read."""
    tp = data.get("transcript_path") if isinstance(data, dict) else None
    if not isinstance(tp, str) or not tp or not projects:
        return None
    real, root = os.path.realpath(tp), os.path.realpath(projects)
    if os.path.commonpath([real, root]) != root or real == root or not real.endswith(".jsonl"):
        return None
    got = _read_regular(real, PASSIVE_TAIL_BYTES, tail=True)
    if not got:
        return None
    lines = got[0].decode("utf-8", "replace").splitlines()
    # the last response the API gave: a main-thread assistant record that is not the harness's synthetic error (a
    # session on a spent account gets typed-in prompts, writes records and gets only refusals, while its status line
    # keeps the rate_limits of its last real response; 2026-11-20, a week read at 4% on an account the probe read 100%)
    for ln in reversed(lines):
        if '"assistant"' not in ln:
            continue
        try:
            j = json.loads(ln)
        except ValueError:
            continue
        if j.get("type") != "assistant" or j.get("isSidechain") or j.get("isApiErrorMessage") \
                or (j.get("message") or {}).get("model") == "<synthetic>":
            continue
        t = _ts(j.get("timestamp") or "")
        return min(mtime, t) if t else None
    return None


def _newest_passive(files, now, max_age_s=PASSIVE_MAX_AGE_S, config_dir=None):
    best = None
    projects = os.path.join(config_dir, "projects") if config_dir else None
    for mtime_ns, session, path in files:
        got = _read_regular(path, PASSIVE_MAX_BYTES + 1)
        if not got:
            continue
        raw, st = got
        if len(raw) > PASSIVE_MAX_BYTES or st.st_mtime_ns != mtime_ns:
            continue
        try:
            data = json.loads(raw)
        except (ValueError, RecursionError):
            continue
        limits = data.get("rate_limits") if isinstance(data, dict) else None
        if not isinstance(limits, dict):
            continue
        windows = {}
        for name in WINDOWS:
            w = limits.get(name)
            if not isinstance(w, dict):
                continue
            used, reset = w.get("used_percentage"), w.get("resets_at")
            if type(used) not in (float, int) or type(reset) not in (float, int) or reset <= now:
                continue
            try:
                if math.isfinite(used) and used >= 0:
                    windows[name] = {"utilization": used, "resets_at": _iso(reset)}
            except (OverflowError, OSError, ValueError):
                continue
        if not windows:
            continue
        seen = _reading_time(data, mtime_ns / 1e9, projects)  # read only for a file with a usable window
        if seen is None or seen < now - max_age_s or (best and seen <= _ts(best["observed_at"])):
            continue
        best = {"windows": windows, "observed_at": _reading_iso(seen), "session": session}
    return best


def passive_readings(dirs, now=None, max_age_s=PASSIVE_MAX_AGE_S):
    """The most recent usable session reading for each config dir, timed by the writer's mtime."""
    now = time.time() if now is None else now
    files = _passive_candidates(now, max_age_s)
    readings = {}
    for d in dirs:
        reading = _newest_passive(files.get(os.path.basename(os.path.normpath(d)), ()), now, max_age_s, d)
        if reading:
            readings[d] = reading
    return readings


def prune_statusline_files(now, keep_s=86400):
    for _, (mtime_ns, _, path) in _statusline_files():
        if mtime_ns / 1e9 < now - keep_s:
            try:
                # The writer may have replaced this session's file since the directory listing.
                if os.stat(path, follow_symlinks=False).st_mtime_ns == mtime_ns:
                    os.unlink(path)
            except FileNotFoundError:
                continue


# ------------------------------------------------------------------ cache

def _cache_path():
    return os.path.join(STATE_DIR, "capacity.json")


def load_cache():
    try:
        with open(_cache_path()) as fh:
            return json.load(fh)
    except Exception:
        return {}


def save_cache(c):
    os.makedirs(STATE_DIR, mode=0o700, exist_ok=True)
    tmp = f"{_cache_path()}.{os.getpid()}.tmp"
    with open(os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w") as fh:
        json.dump(c, fh, indent=1)
    os.replace(tmp, _cache_path())


def readings_behind(dirs=None, now=None, factor=2, home=None):
    """The config dirs whose last reading is older than `factor` probe periods (or missing): a detached balancer that
    stalls or fails stops probing, and the pulse then probes for itself (of_review on PR 297)."""
    now = now or time.time()
    cache = load_cache()
    out = []
    for d in (dirs if dirs is not None else config_dirs(home)):
        snap = cache.get(d) or {}
        t = _ts(snap.get("observed_at") or "")
        if t is None or now - t >= factor * _probe_period(snap, now):  # a spent week's period too (of_review, PR 526)
            out.append(d)
    return out


PROBE_RETRY_MIN = 10       # a failed probe waits this long before the next try
SPENT_PROBE_EVERY_MIN = 120  # an account whose week is spent until a known reset: probed this often, not every 30 min


def _probe_period(snap, now):
    """Seconds a reading is good for: PROBE_EVERY_MIN, or SPENT_PROBE_EVERY_MIN for a week spent until a later reset
    (an owner's bought reset still shows within that). readings_behind reads the same period, or every spent account
    would read as a stalled balancer and the pulse would balance inline (of_review on PR 526)."""
    week = (snap.get("windows") or {}).get("seven_day") or {}
    spent = (week.get("utilization") or 0) >= 100 and (_ts(week.get("resets_at") or "") or 0) > now
    return (SPENT_PROBE_EVERY_MIN if spent else PROBE_EVERY_MIN) * 60


def _stale(snap, now):
    """A reading is good for its _probe_period; a failed probe is retried after PROBE_RETRY_MIN, not at the next run.
    2026-11-22: at load 190 the probes of seven accounts passed their 120 s, and each pulse, every 5 minutes, started
    all seven again, each a claude process that timed out."""
    failed = _ts(snap.get("probe_failed_at") or "")
    if failed is not None and now - failed < PROBE_RETRY_MIN * 60:
        return False
    t = _ts(snap.get("observed_at") or "")
    return (t is None or snap.get("logged_in") is None or now - t >= _probe_period(snap, now)
            or (snap.get("source") == "passive" and not snap["windows"]))


def _kept_on_failure(new, old, now):
    """A probe that got no reading (a timeout, an error) stays a reading of nothing, so the account is no target
    (headroom None), with the time it failed for the retry's wait. The last good reading is not kept: one with room
    made an account that fails every probe a target for moves and spawns (of_review on PR 526)."""
    if new.get("logged_in") is not None or new.get("windows"):
        return new
    return dict(new, probe_failed_at=_iso(now))


# ----------------------------------------------------------------- status

def _passive_status(windows, previous):
    if any(w["utilization"] >= 100 for w in windows.values()):
        return "rejected"
    if windows:
        return "allowed" if previous in (None, "rejected") else previous
    return None


def _record_week(cache, d, snap, observed, now):
    week = (snap.get("windows") or {}).get("seven_day") or {}
    history = cache.setdefault("_week_hist", {}).setdefault(d, [])
    history.append([observed, week.get("utilization"), week.get("resets_at")])
    history[:] = [point for point in history if point[0] >= now - WEEK_HIST_KEEP_S]


def status(positions, dirs=None, now=None, fresh=False, probe=True, probe_fn=None, sessions_fn=live_sessions,
           emit=None, home=None):
    """Use newer session readings and probe accounts that still need a reading. A forced probe refreshes
    every account. Live sessions and positions are always current."""
    now = time.time() if now is None else now
    dirs = dirs if dirs is not None else config_dirs(home)
    probe_fn = probe_fn or globals()["probe"]
    emit = emit if emit is not None else (lambda kind, payload: of_events.emit(kind, payload))
    cache = load_cache()
    pol = load_policy()
    sessions = {d: sessions_fn(d) for d in dirs}
    by_dir = positions_by_dir(positions, sessions)
    rows, changed = [], False
    passive = {} if probe and fresh else passive_readings(dirs, now)
    due = []
    for d in dirs:
        snap = cache.get(d) or {}
        if snap.get("source") == "passive":
            # A cached passive window can reset between two reads of the same file.
            live = {k: w for k, w in snap["windows"].items() if (_ts(w["resets_at"]) or 0) > now}
            if live != snap["windows"]:
                snap.update(windows=live, status=_passive_status(live, snap.get("status")))
                changed = True
        reading = passive.get(d)
        seen = _ts(reading["observed_at"]) if reading else None
        cached_at = _ts(snap.get("observed_at") or "")
        newer = seen is not None and (cached_at is None or seen > cached_at)
        if reading and (newer or (snap.get("source") == "passive" and not snap["windows"])):
            if not snap:
                snap = {"config_dir": d, "account": account_of(d, home), "logged_in": True, "probe": {}, "error": None}
            windows = reading["windows"]
            snap.update(windows=windows, status=_passive_status(windows, snap.get("status")),
                        source="passive", observed_at=reading["observed_at"])
            cache[d] = snap
            if newer:
                _record_week(cache, d, snap, seen, now)
            changed = True
        recent = seen is not None and now - seen < PROBE_EVERY_MIN * 60
        if probe and (fresh or (not recent and _stale(snap, now))):
            due.append(d)
    # the accounts due are probed at once, not one after another (of_platform, 2026-11-17, msg 01a1ea50-3a54: four
    # probes in a row took 37 s of a pulse at load 90); a probe only runs `claude -p` and parses it, the cache is ours
    fresh_snaps = {}
    if len(due) > 1:
        from concurrent.futures import ThreadPoolExecutor
        with ThreadPoolExecutor(max_workers=min(len(due), 8)) as pool:
            fresh_snaps = dict(zip(due, pool.map(lambda d: probe_fn(d, now), due)))
    elif due:
        fresh_snaps = {due[0]: probe_fn(due[0], now)}
    for d in dirs:
        snap = cache.get(d)
        probed = d in fresh_snaps
        if probed:
            snap = _kept_on_failure(fresh_snaps[d], snap, now)
            cache[d] = snap
            changed = True
            if snap.get("logged_in"):
                _record_week(cache, d, snap, now, now)
        row = dict(snap or {"config_dir": d, "account": account_of(d, home), "logged_in": None, "windows": {},
                            "observed_at": None, "probe": {}, "error": "not probed yet"})
        row.setdefault("tier", tier_of(d, pol))
        row.update(by_dir.get(d) or {"positions": [], "others": [], "sessions": 0, "busy": 0})
        rows.append(row)
        if probed:
            emit("capacity_snapshot", {k: row.get(k) for k in (
                "config_dir", "account", "logged_in", "status", "overage", "windows", "probe", "error",
                "observed_at", "positions", "others", "sessions", "busy")})
    if changed:
        save_cache(cache)
    return rows


def _window_headroom(row):
    used = [w["utilization"] for w in (row.get("windows") or {}).values() if w and w.get("utilization") is not None]
    return 100 - max(used) if used else None


def headroom(row):
    """The free share of the tightest window, in percent; None when the account gives no reading."""
    return _window_headroom(row) if row.get("logged_in") else None


def free_capacity(row, usd=None):
    """The tightest window's free share weighted, as rescue weighs it, by dollars per 1% of the week: `usd`, the
    account's measured figure, when given, else its plan's (TIER_WEEK_USD; an unknown tier counts as Pro). 2026-11-19:
    relief ranked targets by the share alone, so a fresh Pro at 0% took six sessions, one with a 541k-token context,
    while a Max 20x account had 69% of its week free."""
    free = headroom(row)
    if free is None:
        return None
    if usd is None:
        usd = TIER_WEEK_USD.get(row.get("tier"), TIER_WEEK_USD["default_claude_ai"])
    return free * usd


def best_target(rows, exclude=None, ok=None):
    """The logged-in account to put work on, other than `exclude` (a config dir), among those `ok(dir)` accepts
    (default: all): one that accepts work before an exhausted one (its probe says rejected, or a window is full), one
    below both thresholds before one over_threshold reports, each later kind only when nothing else is left; then the
    most free_capacity, then the lowest week. With tiers, a Max 20x at 96% of its week would otherwise beat a Pro at
    40%, and over_threshold alone, reading utilization only, put a rejected account under both thresholds first
    (of_review, PR 385)."""
    cands = [r for r in rows if r.get("config_dir") != exclude and headroom(r) is not None
             and (ok is None or ok(r["config_dir"]))]
    if not cands:
        return None
    cands.sort(key=lambda r: (exhausted(r), bool(over_threshold(r)), -free_capacity(r),
                              (r.get("windows") or {}).get("seven_day", {}).get("utilization") or 0))
    return cands[0]


def over_threshold(row, thresholds=THRESHOLDS):
    """'<window> <util>% ≥ <threshold>%' for the first window past its threshold, else None."""
    if not row.get("logged_in"):
        return None
    for w in ("seven_day", "five_hour"):
        u = ((row.get("windows") or {}).get(w) or {}).get("utilization")
        if u is not None and u >= thresholds[w]:
            return f"{w} {u}% ≥ {thresholds[w]}%"
    return None


def _local(iso, with_date=False):
    t = _ts(iso or "")
    if t is None:
        return "—"
    return time.strftime("%d.%m %H:%M" if with_date else "%H:%M", time.localtime(t))


def _pct_text(u):
    return "—" if u is None else f"{u}%"


def format_table(rows, home=None):
    now = time.time()
    head = f"{'config dir':<18} {'account':<36} {'5h':>4} {'7d':>4}  {'resets 5h / 7d':<19} positions"
    out, detail = [head], []
    for r in rows:
        w = r.get("windows") or {}
        if r.get("logged_in"):
            five = _pct_text(w.get("five_hour", {}).get("utilization"))
            seven = _pct_text(w.get("seven_day", {}).get("utilization"))
            resets = f"{_local(w.get('five_hour', {}).get('resets_at'))} / {_local(w.get('seven_day', {}).get('resets_at'), True)}"
        else:
            five = seven = "—"
            resets = "not logged in" if r.get("logged_in") is False else f"no reading: {(r.get('error') or '—')[:40]}"
        names, by_org = r.get("positions") or [], r.get("by_org") or {}
        if len(names) <= 4 or not by_org:
            who = ", ".join(names) or "-"
        else:
            who = ", ".join(f"{org} {len(ns)}" for org, ns in sorted(by_org.items()))
            for org, ns in sorted(by_org.items()):
                detail.append(f"  {short(r['config_dir'], home)} {org}: {', '.join(ns)}")
        if r.get("others"):
            who += f"  +{len(r['others'])} other session(s)"
        if r.get("busy"):
            who += f"  ({r['busy']} busy)"
        out.append(f"{short(r['config_dir'], home):<18} {(r.get('account') or '?'):<36} {five:>4} {seven:>4}  {resets:<19} {who}")
    out.extend(detail)
    obs = [r.get("observed_at") for r in rows if r.get("observed_at")]
    if obs:
        oldest = min(obs, key=lambda stamp: _ts(stamp) or 0)
        t = _ts(oldest)
        age = int((now - t) // 60) if t else None
        cost = sum((r.get("probe") or {}).get("cost_usd") or 0 for r in rows)
        label = "oldest reading" if any(r.get("source") == "passive" for r in rows) else "probed"
        out.append(f"{label} {_local(oldest)} local ({age} min ago); next probe after {PROBE_EVERY_MIN} min, "
                   f"`--fresh` now; last probes cost ${cost:.4f}")
    return "\n".join(out)


# ------------------------------------------------------------------- other harnesses
#
# Codex (a ChatGPT plan) and Muse (Meta) are capacity too (the founder, prompt 01a1ee3c-3b01, 2026-11-18: use those
# accounts as well, since the Claude ones keep running out; RFC 0003 §4.7). They are shown beside the Claude accounts
# and never enter the balancer's rows, so no Claude session is moved onto them.

CODEX_APP_BIN = "/Applications/ChatGPT.app/Contents/Resources/codex-cli/bin/codex"
CODEX_WINDOWS = {300: "five_hour", 10080: "seven_day"}  # Codex names its windows by their length in minutes
CODEX_PROBE_PROMPT = "Reply with the single word OK."


def codex_home(home=None):
    d = os.environ.get("CODEX_HOME") or "~/.codex"
    if home and (d == "~" or d.startswith("~/")):
        return os.fspath(home) + d[1:]
    return os.path.expanduser(d)


def codex_bin():
    """The Codex CLI: on PATH, else the one ChatGPT.app ships; None when neither is there."""
    return shutil.which("codex") or (CODEX_APP_BIN if os.access(CODEX_APP_BIN, os.X_OK) else None)


def _codex_rollouts(home):
    pattern = os.path.join(glob.escape(home), "sessions", "*", "*", "*", "*.jsonl")
    try:
        return sorted(glob.glob(pattern), key=os.path.getmtime, reverse=True)
    except OSError:
        return []


def codex_seat_account(home):
    """Identify the sign-in by its account hash in the newest rollout's session metadata. Any process of the OS user
    can write a rollout, so this identity, and the training gate it keys, hold only while the guard and the sandbox
    keep agent sessions out of the Codex homes (of_review, PR 468); it is never read from the login file."""
    files = _codex_rollouts(home)
    if not files:
        return None
    try:
        with open(files[0], "rb") as fh:
            meta = json.loads(fh.readline())
        if isinstance(meta, dict) and meta.get("type") == "session_meta" and isinstance(meta.get("payload"), dict):
            account = meta["payload"].get("creator_account_id")
            if isinstance(account, str) and account:
                return hashlib.sha256(account.encode()).hexdigest()[:12]
    except (OSError, ValueError):
        pass
    return None


def codex_reading(home=None, newest=5):
    """The newest rate-limit reading Codex wrote into a session rollout (<home>/sessions/Y/M/D/*.jsonl, newest files
    first): {plan, windows: {five_hour|seven_day: {utilization, resets_at}}, observed_at, credits}, or None. Any
    Codex session writes one with each turn's token count, the founder's own included. An account can carry several
    limit buckets (`limit_id`); the "codex" bucket's newest reading is taken when there is one, else the newest of any
    (organic-framework-build reports/research/codex-0.170-as-a-holder-2026-11-20.md §6)."""
    for f in _codex_rollouts(home or codex_home())[:newest]:
        last = codex_last = None
        try:
            with open(f, errors="replace") as fh:
                for line in fh:
                    if '"rate_limits"' in line:
                        last = line
                        if '"limit_id": "codex"' in line or '"limit_id":"codex"' in line:
                            codex_last = line
        except OSError:
            continue
        last = codex_last or last
        try:
            j = json.loads(last) if last else None
        except ValueError:
            j = None
        rl = ((j or {}).get("payload") or {}).get("rate_limits")
        if not isinstance(rl, dict):
            continue
        windows = {}
        for w in (rl.get("primary"), rl.get("secondary")):
            if isinstance(w, dict) and w.get("window_minutes") in CODEX_WINDOWS:
                windows[CODEX_WINDOWS[w["window_minutes"]]] = {
                    "utilization": round(w.get("used_percent") or 0),
                    "resets_at": _iso(w["resets_at"]) if w.get("resets_at") else None}
        credits = rl.get("credits") or {}
        return {"plan": rl.get("plan_type"), "windows": windows, "observed_at": j.get("timestamp"),
                "limit_reached": rl.get("rate_limit_reached_type"),
                "credits": bool(credits.get("has_credits")) and not credits.get("unlimited")}
    return None


def codex_status(now=None, probe=True, fresh=False, home=None, runner=subprocess.run):
    """Codex's reading, after a minimal probe (`codex exec`, read-only sandbox, low effort, one word, in an empty
    folder) when the newest is older than PROBE_EVERY_MIN or `fresh`. None when Codex is not installed or never
    signed in; {"error": …} when a due probe failed and there is no reading. The probe loads none of the account's
    config.toml (`--ignore-user-config`; sign-in still comes from CODEX_HOME), so none of its MCP servers, its notify
    program or its hooks start, as the Claude probe starts none (of_review, PR 326). It still writes a rollout: the
    reading is in it, and `codex exec --json` does not carry it (checked 2026-11-18), so `--ephemeral` would lose it."""
    now = now or time.time()
    home = home or codex_home()
    if not os.path.isfile(os.path.join(home, "auth.json")):
        return None
    r = codex_reading(home)
    seen = _ts((r or {}).get("observed_at") or "") or 0
    exe = codex_bin()
    if probe and exe and (fresh or now - seen > PROBE_EVERY_MIN * 60):
        # outside OF's state folder, which a session's sandbox can write on Linux: Codex reads AGENTS.md from its
        # working folder (of_events.model_cwd; of_platform, message 01a20515-b293)
        work = os.path.join(of_events.model_cwd(), "codex")
        os.makedirs(work, mode=0o700, exist_ok=True)
        env = {k: v for k, v in os.environ.items() if not k.startswith("HERDR_")}
        env.update(OF_AUTOMATION="1", OF_PROBE="1", SSH_AUTH_SOCK="", CODEX_HOME=os.path.abspath(home))
        try:
            runner([exe, "exec", "--ignore-user-config", "--skip-git-repo-check", "--sandbox", "read-only", "-c",
                    "model_reasoning_effort=low", CODEX_PROBE_PROMPT], cwd=work, env=env, capture_output=True,
                   text=True, timeout=120)
        except (OSError, subprocess.SubprocessError) as e:
            return r or {"error": f"codex probe: {e}"[:120]}
        r = codex_reading(home) or r
    return r


def codex_seat_rows(seats=None, now=None, probe=True, fresh=False, runner=subprocess.run):
    import of_accounts
    rows = []
    for seat in of_accounts.codex_seats() if seats is None else seats:
        home = seat["home"]
        status = codex_status(now=now, probe=probe, fresh=fresh, home=home, runner=runner)
        if status is not None:
            rows.append(dict(status, seat=seat["name"], home=home, account=codex_seat_account(home)))
    return rows


def codex_headroom(row):
    """Percent remaining in the most used window, or None without a utilization reading."""
    return _window_headroom(row)


def codex_seat_for(rows, public=True, training=None):
    """Choose among the first usable rows for distinct accounts. Private runs require a verified off reading.
    An injected training map has the shape returned by training_readings_by_seat."""
    seen = set()
    best, most = None, None
    for row in rows:
        account = row.get("account")
        free = codex_headroom(row)
        if row.get("error") or row.get("limit_reached") or free is None or account in seen:
            continue
        if account:
            seen.add(account)
        if not public:
            if not account:
                continue
            if training is None:
                training = training_readings_by_seat()
            if training_verified("codex", readings=training, seat_account=account) != "off":
                continue
        if best is None or free > most:
            best, most = row, free
    return best


def muse_usage(runner=subprocess.run, timeout=60):
    """Muse's subscription allowance from `muse usage --json` (no model turn): {plan, windows: {window|weekly:
    {utilization, resets_at}}, observed_at}, {"error": …} when it gives none, None off macOS. It runs the way a Muse run
    does (of_subagent.command and sandbox_profile): a fresh home whose keychain is Muse's own login, inside the run's
    outer sandbox, so the owner's keychain is never reached; on another system a Muse run is refused, so is this.
    "window" is Muse's own name for its short window (it read 4h 37m to its reset on 2026-11-24): no length is assumed
    (of_architect, 2026-11-24: Muse as review overflow, "a run goes to it only with headroom")."""
    if sys.platform != "darwin":
        return None
    import of_subagent
    try:
        with tempfile.TemporaryDirectory(prefix="of-muse-usage-") as run_dir:
            work = os.path.join(run_dir, "work")
            os.makedirs(work)
            prompt = os.path.join(run_dir, "prompt.md")
            with open(prompt, "w") as fh:
                fh.write("usage\n")
            argv, env, reads, writes = of_subagent.command("muse", "read", run_dir, work, prompt,
                                                           os.path.join(run_dir, "answer.txt"), None, None, None, None)
            prof = os.path.join(run_dir, "sandbox.sb")
            with open(prof, "w") as fh:
                fh.write(of_subagent.sandbox_profile(run_dir, reads, writes))
            r = runner(["/usr/bin/sandbox-exec", "-f", prof, argv[0], "usage", "--json"], env=env,
                       capture_output=True, text=True, timeout=timeout, cwd=work, stdin=subprocess.DEVNULL)
    except (of_subagent.SubagentError, OSError, subprocess.SubprocessError) as e:
        return {"error": str(e)[:300]}
    try:
        d = json.loads(r.stdout or "")
        a = d["allowance"]
        if not isinstance(a, dict):
            raise TypeError
    except (ValueError, KeyError, TypeError):
        return {"error": ((r.stderr or r.stdout or "").strip() or f"muse usage: exit {r.returncode}")[-300:]}
    windows = {}
    for k in ("window", "weekly"):
        w = a.get(k) or {}
        if isinstance(w, dict) and isinstance(w.get("usedPercent"), (int, float)):
            at = w.get("resetsAtMs")
            windows[k] = {"utilization": round(w["usedPercent"]),
                          "resets_at": _iso(at / 1000) if isinstance(at, (int, float)) else None}
    seen = a.get("asOfMs")
    return {"plan": a.get("tier"), "windows": windows, "reason": d.get("reason"),
            "observed_at": _iso(seen / 1000 if isinstance(seen, (int, float)) else time.time())}


def _muse_usage_path():
    return os.path.join(STATE_DIR, "capacity", "muse-usage.json")


def muse_reading(probe=True, fresh=False, now=None, usage=None):
    """Muse's last allowance reading, read again when older than PROBE_EVERY_MIN or `fresh`; kept in a file of its own
    beside the cache (not in it: the balancer's pass saves the cache whole), as the other state files are written."""
    now = now or time.time()
    try:
        last = json.loads(of_events.read_own(_muse_usage_path(), cap=1 << 20))
    except (OSError, ValueError):
        last = None
    seen = _ts((last or {}).get("observed_at") or "") or 0
    if probe and (fresh or now - seen >= PROBE_EVERY_MIN * 60):
        got = (usage or muse_usage)()
        if got and not got.get("error"):
            of_events.own_dir(os.path.dirname(_muse_usage_path()))
            of_events.write_new(_muse_usage_path(), json.dumps(got))
            return got
        if got and not last:
            return got
    return last


def muse_room(reading=None, now=None, window_pct=95, week_pct=90):
    """True when Muse's reading leaves room in both its windows (under the thresholds the Claude accounts' asks use:
    95% of the short window, 90% of the week), False when either is at or past it, None with no usable reading (none,
    an error, or one older than two probe periods): the caller then sends no run there on this reading."""
    now = now or time.time()
    r = reading if reading is not None else muse_reading(probe=False)
    if not r or r.get("error"):
        return None
    if now - (_ts(r.get("observed_at") or "") or 0) > 2 * PROBE_EVERY_MIN * 60:
        return None
    w = r.get("windows") or {}
    if not w:
        return None
    for k, cap in (("window", window_pct), ("weekly", week_pct)):
        x = w.get(k) or {}
        reset = _ts(x.get("resets_at") or "")
        if x.get("utilization") is not None and x["utilization"] >= cap and not (reset and reset <= now):
            return False
    return True


def muse_status(path=None, probe=False, fresh=False, usage=None):
    """Muse (Meta): its model and contributor mode, from its settings, and its last allowance reading (muse_reading;
    read again only with `probe`, as `of capacity status` does); None when it is not installed."""
    path = path or os.path.expanduser("~/.config/muse/settings.json")
    if not shutil.which("muse") and not os.path.isfile(path):
        return None
    try:
        with open(path) as fh:
            s = json.load(fh) or {}
    except (OSError, ValueError):
        s = {}
    out = {"model": s.get("model") or "default", "contributor_mode": s.get("contributor_mode_enabled")}
    r = muse_reading(probe=probe, fresh=fresh, usage=usage)
    if r:
        out.update({k: r.get(k) for k in ("plan", "windows", "observed_at", "error") if r.get(k) is not None})
    return out


TRAINING_HARNESSES = ("codex", "muse")


def training_readings(conn=None):
    """{harness: {training, account, source, ts}}: the latest of.harness_training for each harness (RFC 0008 §3.1,
    "No training on the run"; `of subagent run` reads the same)."""
    conn = conn or of_events._conn()
    out = {}
    for h in TRAINING_HARNESSES:
        row = conn.execute("SELECT ts, payload FROM event WHERE name = 'of.harness_training' "
                           "AND json_extract(payload, '$.harness') = ? ORDER BY ts DESC, rowid DESC LIMIT 1", (h,)).fetchone()
        if row:
            try:
                out[h] = dict(json.loads(row[1] or "{}"), ts=row[0])
            except ValueError:
                pass
    return out


TRAINING_READINGS_MAX = 500  # training readings are a few per seat: the newest 500 hold every seat's latest by far


def training_readings_by_seat(conn=None):
    """Latest Codex reading per account, including legacy readings from this machine's default home. Reads the newest
    TRAINING_READINGS_MAX readings only (tests/test_log_reads.py: no unbounded read of the event log)."""
    conn = conn or of_events._conn()
    rows = conn.execute("SELECT ts, payload FROM event WHERE name = 'of.harness_training' AND json_extract(payload, "
                        "'$.harness') = 'codex' AND (json_type(payload, '$.seat_account') = 'text' OR (json_type(payload, "
                        "'$.seat_account') IS NULL AND host_id = ?)) ORDER BY ts DESC, rowid DESC LIMIT ?",
                        (of_events.machine_id(), TRAINING_READINGS_MAX))
    out = {}
    legacy = None
    for ts, payload in rows:
        r = json.loads(payload)
        if "seat_account" not in r:
            if legacy is None:
                import of_accounts
                main = of_accounts.codex_seat("main")
                legacy = codex_seat_account(main["home"] if main else codex_home()) or ""
            r["seat_account"] = legacy
        account = r["seat_account"]
        if account and account not in out:
            out[account] = dict(r, ts=ts)
    return out


def _raw_training_cards(harness, docs):
    """{organization: card id} as each registry writes it for `harness`, well-formed ids only."""
    out = {}
    for o, doc in (docs or {}).items():
        tc = (doc or {}).get("training_cards") if isinstance(doc, dict) else None
        v = tc.get(harness) if isinstance(tc, dict) else None
        if of_events.REF_RE.match(str(v or "").strip()):
            out[o] = str(v).strip().upper()
    return out


def card_org(card, docs):
    """The organization a card belongs to, from the card itself: the organization whose registry lists the position
    that filed it (its `org` when the asks view carries one). None when no registry lists that position, or more than
    one does. Never from a declared card prefix, which two registries may share (of_review, PR 334)."""
    if not card:
        return None
    if card.get("org"):
        return card["org"]
    name = card.get("position")
    hits = [o for o, doc in (docs or {}).items() if isinstance(doc, dict)
            and any(isinstance(p, dict) and (p.get("name") == name or name in (p.get("aliases") or []))
                    for p in doc.get("positions") or [])]
    return hits[0] if len(hits) == 1 else None


def _asks(cards):
    if cards is not None:
        return cards
    import of_asks
    return of_asks.current_asks().get("asks") or []


def training_cards_named(harness, docs=None, org=None, cards=None):
    """{organization: card id} the listed registries name for a harness's training setting (`training_cards:
    {<harness>: <card id>}` at a registry's top level), each only when the card is that organization's own, or one
    the card's own organization names for the same harness (the account's setting confirmed once). A card's
    organization is read from the card (card_org), never from a declared prefix (of_review, PR 334). A registry is
    its structure keeper's committed and reviewed file, and it speaks for its own owner's cards only; capacity.yaml,
    which any agent session may write, names none (after of_server on start_in, PR 330). `org`: that one's alone."""
    docs = tool_docs_all() if docs is None else docs
    raw = _raw_training_cards(harness, docs)
    if not raw:
        return {}
    by_ref = {str(a.get("ref") or "").upper(): a for a in _asks(cards)}
    out = {}
    for o, card in raw.items():
        if org is not None and o != org:
            continue
        own = card_org(by_ref.get(card), docs)
        if own == o or (own and raw.get(own) == card):
            out[o] = card
    return out


def _card_prefix(org, doc=None):
    """An organization's card prefix: its registry's `card_prefix` when the doc says, else of_events'."""
    v = (doc or {}).get("card_prefix") if isinstance(doc, dict) else None
    return str(v) if v else of_events.card_prefix(org)


def tool_docs_all():
    """{org: registry doc} of every listed organization; {} when none or unreadable."""
    try:
        import of_tools
        return dict(of_tools.registries())
    except Exception:  # noqa: BLE001 - no registry reader: nothing is named
        return {}


def owner_closed_card(source, cards=None, harness="codex", docs=None, org=None):
    """The owner's card that confirms a harness's training setting, when `source` names it (by card id, or by its
    whole event id: a prefix is shared by several cards) and the owner himself closed it; else None. Only a card a
    registry's `training_cards` names for that setting counts (training_cards_named), and only as a task he marked
    done (his claim, then its asker's check). A task its asker closed on its own word, an ask closed by `of asks
    answered`, or an answered card about something else unlocks nothing (of_secrets-review and of_review, PR 334).
    `cards`: the asks as the listener's view holds them (of_asks.current_asks, never a read of the whole log)."""
    src = str(source or "").strip()
    if not src:
        return None
    cards = _asks(cards)
    named = set(training_cards_named(harness, docs, org, cards).values())
    if not named:
        return None
    for a in cards or []:
        ref, eid = str(a.get("ref") or ""), str(a.get("event_id") or "")
        if ref.upper() == src.upper() or eid == src:
            ok = ref.upper() in named and bool(a.get("task")) and a.get("state") == "done" \
                and bool(a.get("claimed_at"))
            return a if ok else None
    return None


def record_training(harness, training, account, source, emit=None, cards=None, docs=None, seat_account=None):
    """Write of.harness_training: whether the provider may train on the harness account's runs, and the reading's
    source. Codex shows its data controls nowhere a program can read, so its `off` stands only on the owner's card
    named for that setting and closed by his own claim (owner_closed_card; of_review and of_secrets-review, PR 334:
    any text, then any closed card, was taken, and the reading unlocks material that is not public for Codex runs).
    Muse's comes from its settings (sync_muse_training)."""
    if harness not in TRAINING_HARNESSES or training not in ("off", "on") or not str(source or "").strip():
        raise ValueError(f"training: harness {'|'.join(TRAINING_HARNESSES)}, --set off|on and a --source are needed")
    payload = {"harness": harness, "training": training, "account": account or "?", "source": str(source).strip()}
    if harness == "codex":
        payload["seat_account"] = seat_account
    if harness == "codex" and training == "off":
        card = owner_closed_card(source, cards, harness, docs)
        if not card:
            raise ValueError(f"training: codex off needs --source to name the card a registry's training_cards names "
                             f"for codex, a task the owner himself marked done; {str(source).strip()!r} is not it")
        payload.update(card=card.get("ref"), card_event=card.get("event_id"), closed_by=card.get("closed_by"))
    (emit or of_events.emit)("harness_training", payload)


def training_cards_problems(org, doc, cards=None, prefix=None, docs=None):
    """`of registry check`'s lines for an organization's `training_cards`: a mapping of a known harness to a card id
    that resolves, in the listener's asks view, to a task for the owner's hands, filed in this organization (card_org)
    or one its own organization names for the same harness, as training_cards_named counts it at run time (of_architect
    and a user organization's structure keeper, PR 334). Anything else is a problem."""
    tc = (doc or {}).get("training_cards") if isinstance(doc, dict) else None
    if tc is None:
        return []
    where = f"{org}:registry/positions.yaml: training_cards"
    if not isinstance(tc, dict):
        return [f"{where}: a mapping of a harness to a card id, e.g. {{codex: OF-27}}"]
    docs = {org: doc} if docs is None else docs
    pre = str(prefix or _card_prefix(org, doc)).upper()
    try:
        cards = _asks(cards)
    except Exception:  # noqa: BLE001 - no store here: the card cannot be resolved
        cards = []
    out = []
    for h, ref in tc.items():
        if h not in TRAINING_HARNESSES:
            out.append(f"{where}.{h}: not a harness this machine reads ({', '.join(TRAINING_HARNESSES)})")
            continue
        if not of_events.REF_RE.match(str(ref or "").strip()):
            out.append(f"{where}.{h}: {ref!r} is no card id (like {pre}-27)")
            continue
        card = next((a for a in cards if str(a.get("ref") or "").upper() == str(ref).strip().upper()), None)
        if not card:
            out.append(f"{where}.{h}: no card {ref} in the asks")
            continue
        if not card.get("task"):
            out.append(f"{where}.{h}: {ref} is a question, not a task for the owner's hands")
            continue
        own = card_org(card, docs)
        if own != org and not (own and _raw_training_cards(h, docs).get(own) == str(ref).strip().upper()):
            out.append(f"{where}.{h}: {ref} is {own or 'no listed organization'}'s card, and "
                       f"{'it does not name it for ' + h if own else 'none can be placed'}")
    return out


def training_registry_problems(docs=None, cards=None):
    """`of registry check`'s lines for every listed registry's training_cards (training_cards_problems), and a card
    prefix two registries claim while one of them names a card: such a prefix owns no card (of_review and
    of_secrets-review, PR 334)."""
    docs = tool_docs_all() if docs is None else docs
    claims = {}
    for o, doc in (docs or {}).items():
        claims.setdefault(str(_card_prefix(o, doc)).upper(), []).append(o)
    out = []
    for o, doc in sorted((docs or {}).items()):
        if not isinstance(doc, dict) or doc.get("training_cards") is None:
            continue
        pre = str(_card_prefix(o, doc)).upper()
        out += training_cards_problems(o, doc, cards, prefix=pre, docs=docs)
        if len(claims.get(pre, [])) > 1:
            out.append(f"{o}:registry/positions.yaml: training_cards: card prefix {pre} is also "
                       f"{', '.join(x for x in sorted(claims[pre]) if x != o)}'s, so its card ids are ambiguous; set "
                       f"card_prefix")
    return out


def training_verified(harness, readings=None, cards=None, docs=None, org=None, seat_account=None):
    """The latest training reading for `harness` ('off', 'on' or None), with a Codex 'off' re-checked against its
    card on each read: it stands only while a registry's training_cards still names that card, closed by the owner's
    own claim. `org`: for that organization's runs, its own named entry must hold. With no `org`, every registry
    that names a card must name the same one and every such entry must hold, or the reading is unknown (of_review,
    PR 334). A reading written any other way, or with no card, reads as None (unknown), so a gate that sends only on
    'off' stays shut (of_secrets-review, PR 334)."""
    if harness == "codex" and seat_account is not None:
        r = (readings if readings is not None else training_readings_by_seat()).get(seat_account) or {}
    else:
        r = (readings if readings is not None else training_readings()).get(harness) or {}
    v = r.get("training")
    if harness == "codex" and v == "off":
        docs = tool_docs_all() if docs is None else docs
        cards = _asks(cards)
        raw = _raw_training_cards(harness, docs)
        named = training_cards_named(harness, docs, None, cards)
        if org is not None:
            if org not in named:
                return None
        elif not raw or named != raw or len(set(raw.values())) != 1:
            return None
        if not owner_closed_card(r.get("card_event") or "", cards, harness, docs, org):
            return None
    return v if v in ("off", "on") else None


def sync_muse_training(latest=None, path=None, emit=None):
    """Record Muse's reading when its settings' contributor mode (Meta trains on the sessions) differs from the latest
    one recorded; the balancer runs it. Returns what it recorded, or None."""
    m = muse_status(path, probe=False)
    if not m or m.get("contributor_mode") not in (True, False):
        return None
    want = "on" if m["contributor_mode"] else "off"
    if ((latest if latest is not None else training_readings()).get("muse") or {}).get("training") == want:
        return None
    record_training("muse", want, "Muse on this machine",
                    f"Muse settings: contributor_mode_enabled {str(m['contributor_mode']).lower()} (of_capacity read)",
                    emit=emit)
    return want


def format_other(codex, muse, training=None):
    """Status lines under the Claude table. Training readings are keyed by Codex account hash or harness name."""
    out = []
    seen = {}
    single = isinstance(codex, dict)
    for row in [codex] if single else codex or []:
        w = row.get("windows") or {}
        if row.get("error"):
            line = f"no reading: {row['error']}"
        else:
            parts = [f"{k} {_pct_text(w[k].get('utilization'))}, resets {_local(w[k].get('resets_at'), True)}"
                     for k in ("five_hour", "seven_day") if k in w]
            line = "; ".join(parts) or "no window reported"
            line += f"  (read {_local(row.get('observed_at'), True)} local)"
            if row.get("limit_reached"):
                line += f"  LIMIT REACHED: {row['limit_reached']}"
        seat = row.get("seat", "main")
        account = row.get("account")
        if account in seen:
            line += f"  same account as {seen[account]}: one seat's limits"
        elif account:
            seen[account] = seat
        key = "codex" if single and "seat" not in row else account
        out.append(f"{'codex:' + seat:<18} {'ChatGPT ' + str(row.get('plan') or '?'):<36} {line}"
                   + _training_text((training or {}).get(key)))
    if muse is not None:
        mode = {True: "contributor mode ON: its sessions go to Meta for training",
                False: "contributor mode off"}.get(muse.get("contributor_mode"), "contributor mode unknown")
        w = muse.get("windows") or {}
        if w:
            limits = ", ".join(f"{name} {_pct_text(w[k].get('utilization'))} (resets {_local(w[k].get('resets_at'), True)})"
                               for k, name in (("window", "window"), ("weekly", "week")) if k in w)
            limits += f"  (read {_local(muse.get('observed_at'), True)} local)"
        else:
            limits = f"no limits read: {muse['error']}" if muse.get("error") else "limits not read"
        out.append(f"{'muse':<18} {str(muse.get('plan') or muse.get('model')):<36} {limits}; {mode}"
                   + _training_text((training or {}).get("muse")))
    if out:
        out.insert(0, "other harnesses (not targets for Claude sessions):")
    return "\n".join(out)


def _training_text(r):
    """The training reading as `of capacity status` shows it beside a harness."""
    if not r:
        return "; training: not read (of capacity training)"
    return f"; training {r.get('training')} since {_local(r.get('ts'), True)} ({str(r.get('source') or '')[:60]})"


# ------------------------------------------------------------------- move
#
# A Workplace change with the same holder (docs/capacity.md): between turns, carry the session's
# files to the target config dir, merge memory three-way, resume in the same herdr pane under the
# canonical name, record `of.holder_changed`. The pure pieces are below; `move()` wires them.

import re as _re
import shutil

ANSI = _re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
TRUST_DIALOG = _re.compile(r"Is this a project you created or one you trust|Yes, I trust this folder")
BYPASS_DIALOG = _re.compile(r"running in Bypass Permissions mode|Yes, I accept")
DIALOG_MARK = _re.compile(r"Enter to (select|confirm)|Esc to cancel|Ready to submit your answers|What do you want to do\?"
                          r"|enter confirm · esc|We recommend compacting earlier")  # the compaction offer, 2026-11-10
DIM = ("\x1b[2m", "38;2;153;153;153", "38;2;136;136;136", "38;5;8m", "\x1b[90m")


def find_transcript(d, sid):
    """The session's transcript in config dir `d`: of several copies under different folder keys, the freshest (by
    its modification time). The first one glob listed was taken until 2026-11-22: a session carried back from the agent
    host resumed from the laptop's older copy, losing its turns there."""
    hits = glob.glob(os.path.join(d, "projects", "*", f"{sid}.jsonl"))
    return max(hits, key=lambda t: (_mtime(t), t)) if hits else None


def continued_in(path):
    """The successor and its negative line number if the last JSON record names a session."""
    # Claude Code 2.1.331, 2026-11-24: the daemon handoff leaves the old pane alive.
    tail = _read_regular(path, 16 * 1024, tail=True)   # the record is one short line; a longer last line is not it
    if not tail:
        return None
    data, st = tail
    if st.st_size > len(data):
        data = data.partition(b"\n")[2]  # the first line may start outside the tail
    for n, line in enumerate(reversed(data.splitlines()), 1):
        try:
            record = json.loads(line)
        except (ValueError, RecursionError):
            continue
        if isinstance(record, dict) and record.get("type") == "continued-in":
            sid = record.get("continuedInSessionId")
            if isinstance(sid, str) and _re.fullmatch(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}", sid, _re.I):
                return sid, -n
        break
    return None


def continuation(dirs, sid, find=find_transcript, hops=5):
    """Return the last distinct session, evidence, and whether the chain ended there, or None for no handoff."""
    dirs = tuple(dirs)
    seen, evidence = {sid}, []
    for step in range(hops + 1):
        paths = [path for d in dirs if (path := find(d, sid))]
        if not paths:
            break
        # the newest copy only: an older one on the account a move left can end with a handoff the session came back
        # from, resumed and writing again elsewhere
        path = max(paths, key=lambda x: (_mtime(x), x))
        link = continued_in(path)
        if not link:
            break
        successor, _ = link
        record = f"{path}: continued-in {successor}"
        if step == hops or successor in seen:
            return sid, evidence or [record], False
        sid = successor
        seen.add(sid)
        evidence.append(record)
    return (sid, evidence, True) if evidence else None


def _mtime(path):
    """A file's modification time, or -1 when it went between the listing and the read (a move's rekey, a dangling
    link): such a copy counts as the oldest. Raising here ended a whole balancer run, rescue included (of_review on
    PR 538)."""
    try:
        return os.path.getmtime(path)
    except OSError:
        return -1.0


def _continues(path, other):
    """Whether `path` continues `other` rather than being another history: it holds `other`'s last record that has a
    uuid (looked for by that uuid), or, when none has one, its last line. A transcript seldom ends on a turn: of 194 on
    one machine, 182 ended on a record with no uuid (cost-state, file-history-snapshot), a line another history can hold
    too (of_review on PR 538)."""
    try:
        with open(other, "rb") as fh:
            lines = [x for x in fh.read().splitlines() if x.strip()]
        if not lines:
            return True
        uid = None
        for x in reversed(lines):
            try:
                uid = (json.loads(x) or {}).get("uuid")
            except (ValueError, AttributeError):
                uid = None
            if uid:
                break
        with open(path, "rb") as fh:
            data = fh.read()
        return (str(uid).encode() if uid else lines[-1]) in data
    except OSError:
        return False


def session_paths(d, sid):
    """Relative paths of one session's state in a config dir, those that exist (docs/capacity.md §move)."""
    t = find_transcript(d, sid)
    if not t:
        return []
    key = os.path.basename(os.path.dirname(t))
    cands = [f"projects/{key}/{sid}.jsonl", f"projects/{key}/{sid}", f"file-history/{sid}", f"session-env/{sid}",
             f"tasks/{sid}", f"todos/{sid}"]
    return [c for c in cands if os.path.exists(os.path.join(d, c))]


def project_key(d, sid):
    t = find_transcript(d, sid)
    return os.path.basename(os.path.dirname(t)) if t else None


def folder_key(path):
    """Claude Code's project key for a folder: every character other than a letter or digit becomes "-" (as
    of_carry.key_of)."""
    import re
    return re.sub(r"[^A-Za-z0-9]", "-", path)


def first_cwd(transcript, max_lines=5000):
    """The first folder a transcript records for its main thread: Claude Code's own record of where the session
    started, which a sandboxed session cannot change, since transcripts are denied to it. None when none is found."""
    try:
        with open(transcript, "rb") as fh:
            for i, ln in enumerate(fh):
                if i >= max_lines:
                    break
                if b'"cwd"' not in ln:
                    continue
                try:
                    j = json.loads(ln)
                except ValueError:
                    continue
                if isinstance(j, dict) and j.get("cwd") and not j.get("isSidechain"):
                    return j["cwd"]
    except (OSError, TypeError):
        return None
    return None


def started_folder(transcript, ran_in, p=None):
    """The folder a moved, resumed or restored session starts in, matched by exact path. Only folders the session did
    not choose count: the one `of spawn` starts its position in (spawn_folder, from the registry and orgs.yaml), and the first folder its
    transcript records (first_cwd). Of those holding `ran_in`, the folder it ran in, the deepest; when neither holds
    it, the registry's, else the transcript's, and the caller's note says where it ran. None when neither is known, or
    when it lies in a folder a session's sandbox writes (of_spawn). The folder a session starts in decides what Claude Code
    loads and trusts there, so the session never chooses it (of_server, message 01a205e4-b999; of_secrets-review,
    message 01a205e4-4f33). The registry's folder is only as much the owner's as the registry is: where the registry
    follows what sessions push, a pushed registry can name a position's folder. That is the owner's accepted risk there,
    not this function's to close (of_server, message 01a205f3-0f5b)."""
    real = lambda x: os.path.realpath(os.path.expanduser(str(x)))  # noqa: E731
    inside = lambda a, b: a == b or a.startswith(b.rstrip(os.sep) + os.sep)  # noqa: E731
    try:
        registry = spawn_folder(p) if p else None
    except Exception:  # noqa: BLE001  the transcript's own record still counts
        registry = None
    import of_spawn
    writes = of_spawn.sandbox_write_folders()
    cands = [x for x in (registry, first_cwd(transcript)) if x and not any(inside(real(x), w) for w in writes)]
    if not cands:
        return None
    holding = [x for x in cands if ran_in and inside(real(ran_in), real(x))]
    got = max(holding, key=lambda x: len(real(x))) if holding else cands[0]
    return ran_in if ran_in and real(got) == real(ran_in) else got


def spawn_folder(p):
    """The folder `of spawn` starts position `p` in: a folder of its own, <work_root>/<position>, when its organization
    names a work_root (of_spawn.position_folder; hand-over 4c70deab, of_platform's message 01a2051a-dadb), else its
    system's first repository under its organization's paths (of_spawn.work_dir), from the registry and orgs.yaml;
    None when there is none."""
    try:
        import yaml
        import of_spawn
        own = of_spawn.position_folder(p)
        if own:
            return own
        with open(of_events.config_path("orgs.yaml")) as fh:
            doc = yaml.safe_load(fh) or {}
        paths = next((list(o.get("paths") or []) for o in doc.get("orgs") or [] if o.get("name") == p.get("_org")), [])
        return of_spawn.work_dir(p, p.get("_systems") or {}, paths)
    except Exception:  # noqa: BLE001 - no registry folder: no start folder
        return None


def folder_orgs(path):
    """The organizations whose orgs.yaml folders hold `path`, as OF reads an entry: its `path` (its own repository)
    and its `paths`, its name as the registry loader gives it (of_init.org_entry_name). Every organization of the
    deepest folder that holds it, an empty set for none (of_review on PR 565: `path` was not read, an entry with no
    name protected nothing, and a folder two organizations list went to the first)."""
    try:
        import yaml
        import of_init
        with open(of_events.config_path("orgs.yaml")) as fh:
            doc = yaml.safe_load(fh) or {}
    except Exception:  # noqa: BLE001 - no orgs.yaml: no organization's folder
        return set()
    real, depth, out = os.path.realpath(os.path.expanduser(str(path))), -1, set()
    for o in doc.get("orgs") or []:
        if not isinstance(o, dict):
            continue
        name = of_init.org_entry_name(o)
        for d in ([o["path"]] if o.get("path") else []) + list(o.get("paths") or []):
            d = os.path.realpath(os.path.expanduser(str(d)))
            if name and (real == d or real.startswith(d + os.sep)):
                if len(d) > depth:
                    depth, out = len(d), {name}
                elif len(d) == depth:
                    out.add(name)
    return out


def ready_position_folder(name, folder, org, log=print, dry_run=False):
    """Before a session resumes in a position's own folder (of_spawn.in_position_folder), as of spawn does it: refuse
    when a clone below is not ready (of_spawn.clone_ready: its .git/commondir a file holding '.'; the sandbox would
    cover an absent name with a file git dies on). Called before anything irreversible, so a refusal leaves the session
    running where it was; a dry run makes the same check (of_platform on 1fd3337c). The folder's CLAUDE.md is written
    at the launch itself (launch_command), as of spawn and of resume-command write it at each start."""
    import of_spawn
    if not org or not of_spawn.in_position_folder(folder, org):
        return None
    unready = [c for c in of_spawn.position_clones(folder) if not of_spawn.clone_ready(c)]
    if unready:
        raise MoveError(f"{name}: {', '.join(unready)}: .git/commondir must be a file holding '.' before a session "
                        f"starts above it; the owner's setup writes it")
    log(f"  {folder}: a position's own folder; its CLAUDE.md is written at the launch")
    return folder


def _org_checkouts(org):
    """ORG's checkouts in this machine's orgs.yaml (`path`, `paths`), as of resume-command reads them."""
    try:
        import of_resume
        return of_resume._org_paths(org)
    except Exception:  # noqa: BLE001  no names: prepare_folder copies no clone's instructions
        return []


def _not_another_orgs(name, cur, want, p):
    """Refuse to resume a position in another organization's folder when its start folder cannot be had: two
    organizations' sessions in one folder leave that folder with neither's rules file (of_context.write_rules), and
    the other's sessions start without their binding rules. 2026-11-22: a position moved from one organization to
    another was restarted with its new start folder trusted nowhere, fell back to the old organization's root, and
    that organization's root rules file was removed."""
    orgs = folder_orgs(cur)
    if p and p.get("_org") and orgs and p["_org"] not in orgs:  # its own organization's folder is kept, shared or not
        other = ", ".join(sorted(orgs))
        raise MoveError(f"{name}: its start folder {want} cannot be used, and the folder it runs in, {cur}, is "
                        f"{other}'s; a {p['_org']} session there would leave {other} without its rules file in that "
                        f"folder. The owner trusts {want} first, or the move names a folder of {p['_org']}'s")


def start_folder(name, cur, cwd=None, policy=None, p=None, folder_of=None):
    """The folder a moved or restarted session resumes in: `cwd`, else, for a position capacity.yaml lists in
    `start_in`, the folder `of spawn` would start it in (from the registry), else the one it runs in (`cur`, returned
    unchanged). capacity.yaml names positions only, never a folder: any agent may write it, and a folder decides the
    instructions and hooks a session loads, so the folder comes from the registry, the structure keeper's reviewed
    file (of_server, PR 330). Raises MoveError for a start folder that does not exist or is not named.
    2026-11-18: a user organization's structure keeper ran in the OF team's repository, so OF wrote no binding-rules
    file for it, and it asked to resume in its own folder at its next move or restart."""
    want = cwd
    if not want:
        listed = (policy if policy is not None else load_policy()).get("start_in") or []
        if name not in (list(listed) if isinstance(listed, (list, tuple, dict)) else []):
            return cur
        want = (folder_of or spawn_folder)(p or {"name": name})
        if not want:
            raise MoveError(f"{name}: of spawn names no folder for it")
    want = os.path.realpath(os.path.expanduser(str(want)))
    if not os.path.isdir(want):
        raise MoveError(f"{name}: its start folder {want} does not exist")
    return cur if want == os.path.realpath(cur) else want


def resume_folder(name, cur, src, target, cwd=None, policy=None, log=print, trust=None, p=None, folder_of=None):
    """start_folder, checked: a start folder from capacity.yaml that no account trusts never stops a move (a rescue
    least of all), so the session resumes where it runs and the log says why; the owner decides the trust. A folder
    given as `cwd` is the caller's explicit choice, and the move's own trust check refuses it."""
    if cwd:
        return start_folder(name, cur, cwd, policy)
    try:
        want = start_folder(name, cur, None, policy, p=p, folder_of=folder_of)
    except MoveError as e:  # a start folder that is gone never stops a move either (of_review, PR 330) ...
        _not_another_orgs(name, cur, "(none)", p)  # ... unless where it runs is another organization's folder
        log(f"  {e}: resuming in {cur}")
        return cur
    if want == cur:
        return want
    try:
        (trust or ensure_trust)(src, target, want, dry_run=True)
    except MoveError:
        _not_another_orgs(name, cur, want, p)
        log(f"  start folder {want} is trusted in no config: resuming in {cur}; the owner decides the trust (the tool "
            f"never presses the trust dialog)")
        return cur
    return want


def rekey_session(d, sid, new_key, backup):
    """Leave one copy of a session in config dir `d`, under project key `new_key`: Claude Code finds a session to
    resume by its folder's key, whichever copy is there. The freshest transcript (by its
    modification time) is the session; every other copy, with its subagents folder, goes under `backup` (of_review,
    PR 330: a session moved back to an account that held it under its start folder's key had two copies there, and
    the stale one could win). Returns the paths the freshest copy now has, [] when it did not move."""
    keys = [os.path.basename(os.path.dirname(t)) for t in glob.glob(os.path.join(d, "projects", "*", f"{sid}.jsonl"))]
    if not keys or keys == [new_key]:
        return []
    fresh = max(keys, key=lambda k: (_mtime(os.path.join(d, "projects", k, f"{sid}.jsonl")), k))
    for k in keys:
        if k == fresh:
            continue
        for rel in (f"{sid}.jsonl", sid):
            a = os.path.join(d, "projects", k, rel)
            if os.path.exists(a):
                bk = os.path.join(backup, "projects", k, rel)
                os.makedirs(os.path.dirname(bk), exist_ok=True)
                if os.path.exists(bk):
                    (shutil.rmtree if os.path.isdir(bk) else os.remove)(bk)
                shutil.move(a, bk)
    if fresh == new_key:
        return []
    out = []
    for rel in (f"{sid}.jsonl", sid):
        a, b = os.path.join(d, "projects", fresh, rel), os.path.join(d, "projects", new_key, rel)
        if os.path.exists(a):
            os.makedirs(os.path.dirname(b), exist_ok=True)
            os.rename(a, b)
            out.append(b)
    return out


def _copy_over(s, t):
    """copy2 onto a target that may already exist read-only: Claude Code writes its file-history copies 0444, so
    a session moved back to an account it ran on before finds them there and copy2 cannot open them for writing
    (2026-11-18, a rescue stopped between exit and resume). The target was saved under the backup first."""
    if os.path.lexists(t) and not os.path.isdir(t):
        os.unlink(t)
    return shutil.copy2(s, t)


def copy_session(src, dst, sid, backup, dry_run=False):
    """Copy the session's files; anything already at the target is first saved under `backup`."""
    acts = []
    for rel in session_paths(src, sid):
        s, t = os.path.join(src, rel), os.path.join(dst, rel)
        if os.path.exists(t):
            acts.append(("backup", rel))
            if not dry_run:
                b = os.path.join(backup, rel)
                os.makedirs(os.path.dirname(b), exist_ok=True)
                (shutil.copytree if os.path.isdir(t) else shutil.copy2)(t, b)
        acts.append(("copy", rel))
        if not dry_run:
            os.makedirs(os.path.dirname(t), exist_ok=True)
            if os.path.isdir(s):
                shutil.copytree(s, t, dirs_exist_ok=True, copy_function=_copy_over)
            else:
                _copy_over(s, t)
    return acts


def set_source_aside(src, sid, dest):
    """After a move resumed on another account: the source account's copy of the session's transcript and its
    subagents go to `dest` (the move's backup, on the same volume: a rename), so prune_move_backups frees them with
    the rest of the backup after MOVE_BACKUP_KEEP_H. Until then a move gone wrong can still be undone from there.
    2026-11-20: moves had left 36.1 GiB of older copies in the accounts they left (440 files), and the Mac's disk
    fell from 66 to 40 GiB free in a day. Returns the relative paths set aside."""
    t = find_transcript(src, sid)
    if not t:
        return []
    key = os.path.basename(os.path.dirname(t))
    out = []
    for rel in (f"projects/{key}/{sid}.jsonl", f"projects/{key}/{sid}"):
        p = os.path.join(src, rel)
        if os.path.lexists(p) and not os.path.islink(p):
            q = os.path.join(dest, rel)
            os.makedirs(os.path.dirname(q), mode=0o700, exist_ok=True)
            os.replace(p, q)
            out.append(rel)
    return out


def _read(p):
    try:
        with open(p, "rb") as fh:
            return fh.read()
    except FileNotFoundError:
        return None


def _write(p, data):
    os.makedirs(os.path.dirname(p), exist_ok=True)
    with open(p, "wb") as fh:
        fh.write(data)


def merge_index(dst, src):
    """MEMORY.md: the target's lines, then the source's lines the target lacks (an index merges by union)."""
    have = set(dst.decode().splitlines())
    extra = [ln for ln in src.decode().splitlines() if ln.strip() and ln not in have]
    out = dst.decode().rstrip("\n")
    return ((out + "\n" + "\n".join(extra)) if extra else out).encode() + b"\n"


def _split_front(text):
    """(frontmatter, body) of a memory file: the frontmatter is the leading '---' block, or ''."""
    if text.startswith("---\n"):
        end = text.find("\n---\n", 4)
        if end != -1:
            return text[:end + 5], text[end + 5:]
    return "", text


def merge3(ours, base, theirs):
    """Three-way line merge of a memory file that never drops a line: where both sides changed the same place,
    both versions are kept (git merge-file --union). The frontmatter is taken from the side that differs from
    the base (ours if both do), so a 'modified:' line is never doubled. 2026-11-07: eight shared Acme
    memory files changed on two accounts at once; "keep the target" left the other side's notes aside."""
    import tempfile
    if isinstance(ours, bytes):
        dec = lambda x: x.decode("utf-8", "surrogateescape") if isinstance(x, bytes) else x  # noqa: E731
        return merge3(dec(ours), dec(base), dec(theirs)).encode("utf-8", "surrogateescape")
    fo, bo = _split_front(ours)
    fb, bb = _split_front(base or "")
    ft, bt = _split_front(theirs)
    front = fo if fo != fb or ft == fb else ft
    with tempfile.TemporaryDirectory() as d:
        paths = []
        for n, t in (("ours", bo), ("base", bb), ("theirs", bt)):
            paths.append(os.path.join(d, n))
            with open(paths[-1], "w") as fh:
                fh.write(t)
        env = dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
        out = subprocess.run(["git", "merge-file", "-p", "--union", *paths], capture_output=True, text=True, env=env)
    if out.returncode < 0 or (out.returncode > 0 and not out.stdout):
        raise RuntimeError(f"git merge-file failed: {out.stderr.strip()}")
    return front + out.stdout


def merge_memory(src, dst, base, conflicts, dry_run=False):
    """Three-way merge of one memory directory into another; never loses an edit.
    `base` holds the version last carried (per file). For each source file:
      same on both sides          -> nothing
      missing at the target       -> copy
      only the source changed     -> copy (the target still equals the base)
      only the target changed     -> keep the target
      no base, the target older   -> the source; the older target saved under `conflicts` (*.older-target)
      both changed, MEMORY.md     -> union of lines
      both changed, other file    -> a three-way line merge from the base, keeping both sides (merge3); the
                                     source is also saved under `conflicts`. With no base: keep the target and
                                     save the source there, to merge by hand
    Returns [(file, action)]."""
    acts = []
    if not os.path.isdir(src):
        return acts
    for name in sorted(os.listdir(src)):
        sp = os.path.join(src, name)
        if not os.path.isfile(sp):
            continue
        s, t, b = _read(sp), _read(os.path.join(dst, name)), _read(os.path.join(base, name))
        if t == s:
            act = "same"
        elif t is None:
            act = "copy"
        elif b is not None and t == b:
            act = "update"
        elif b is not None and s == b:
            act = "keep"
        elif b is None and os.path.getmtime(os.path.join(dst, name)) <= os.path.getmtime(sp):
            act = "replace_older"  # no base: the target is an older copy (an account left earlier); kept aside
        elif name == "MEMORY.md":
            act = "union"
        elif b is not None:
            act = "merge3"
        else:
            act = "conflict"
        acts.append((name, act))
        if dry_run or act in ("same", "keep"):
            if not dry_run and act == "same":
                _write(os.path.join(base, name), s)
            continue
        if act == "replace_older":
            _write(os.path.join(conflicts, name + ".older-target"), t)
        if act in ("copy", "update", "replace_older"):
            _write(os.path.join(dst, name), s)
            _write(os.path.join(base, name), s)
        elif act == "union":
            _write(os.path.join(dst, name), merge_index(t, s))
            _write(os.path.join(base, name), s)
        elif act == "merge3":
            merged = merge3(t, b, s)
            _write(os.path.join(conflicts, name), s)
            _write(os.path.join(dst, name), merged)
            _write(os.path.join(base, name), merged)
        else:
            _write(os.path.join(conflicts, name), s)
    return acts


# --------------------------------------------------------------- a position's memory (RFC 0006)
#
# Each position's auto-memory lives outside the accounts, in ~/.local/state/of/memory/<org>/<position>/, and its
# sessions start with --settings '{"autoMemoryDirectory": …}'. A move then carries nothing: every account reads the
# same directory. The directory is seeded from the folder memories of every account: the files whose
# originSessionId is one of the position's sessions, merged as a move merges them, never dropping a line. Files of
# no known position stay in the folder for the structure keeper. A move or resume starts on the directory when
# capacity.yaml says `position_memory: true` (after of_lab's interactive check) or when the session already ran on it.

MEMORY_ROOT = os.path.join(STATE_DIR, "memory")
# The directory and its scope come from bin/of_memory.py (of_platform, RFC 0006 step 1): one resolver for of spawn
# and of capacity. A moved session keeps the directory it ran on, whatever capacity.yaml says.
_ORIGIN = _re.compile(r"^\s*originSessionId:\s*['\"]?([\w-]{1,64})", _re.M)
_MODIFIED = _re.compile(r"^\s*modified:\s*['\"]?(\S+?)['\"]?\s*$", _re.M)
_LINK = _re.compile(r"\]\(([^)\s]+\.md)\)")


def session_owners(rows, positions):
    """{session: (org, position)} from (ts, session, org, position) rows of the event store, the registry's
    holder.session winning. A session whose position was renamed answers with the name its last event used,
    resolved through aliases to the canonical one; a name no registry knows is dropped (its files stay unattributed)."""
    canon = {}
    for p in positions:
        for n in [p["name"]] + [str(a) for a in p.get("aliases") or []]:
            canon.setdefault((p.get("_org"), n), (p.get("_org"), p["name"]))
            canon.setdefault((None, n), (p.get("_org"), p["name"]))
    out = {}
    for _, sid, org, name in sorted((r for r in rows if r[1] and r[3]), key=lambda r: str(r[0] or "")):
        hit = canon.get((org, name)) or canon.get((None, name))
        if hit:
            out[sid] = hit
    for p in positions:
        sid = ((p.get("holder") or {}).get("session") or "").strip()
        if sid:
            out[sid] = (p.get("_org"), p["name"])
    return out


def _session_rows():
    """(ts, session, org, position) from the event store: hook events carry both, of.holder_changed names both
    ends of every move."""
    db = of_events._conn()
    import of_spend  # its view of the (session, position) pairs, kept by a cursor; the log itself only before it
    rows = [(last, sid, org, pos) for sid, org, pos, _, _, last in of_spend.owner_groups(db) if sid and pos]
    for ts, pl in db.execute("SELECT ts, payload FROM event WHERE name = 'of.holder_changed'"):
        try:
            j = json.loads(pl or "{}")
        except ValueError:
            continue
        for k in ("previous_session", "new_session"):
            if j.get(k) and j.get("position"):
                rows.append((ts, j[k], None, j["position"]))
    return rows


def folder_memories(dirs):
    """[(config dir, folder key, memory dir)] of every account."""
    out = []
    for d in dirs:
        for m in sorted(glob.glob(os.path.join(d, "projects", "*", "memory"))):
            out.append((d, os.path.basename(os.path.dirname(m)), m))
    return out


_MEM_PATH = r"(\S*/projects/[^/\s'\"]+/memory/[^\s'\"/;|&)]+\.md)"
_MEM_SHELL_WRITE = _re.compile(r"(>>?|\btee(?:\s+-a)?|\bsed\s+-i(?:\s+''|\s+\S+)*?)\s*['\"]?" + _MEM_PATH)


def memory_writes(dirs):
    """{<folder key>/memory/<file>: [(ts, session, tool)]}: every Write, Edit or shell write (>, >>, tee, sed -i)
    into a folder memory file, from the largest copy of each session's transcript (subagents' under their parent).
    Bulk copies (cp, rsync: the old account syncs, of capacity move) are not authorship and are not counted.
    2026-11-09: 1,495 of 2,098 such writes were shell heredocs, not Write."""
    best = {}
    for d in dirs:
        for f in glob.glob(os.path.join(d, "projects", "*", "*.jsonl")) + \
                glob.glob(os.path.join(d, "projects", "*", "*", "subagents", "*.jsonl")):
            sub = os.sep + "subagents" + os.sep in f
            sid = os.path.basename(os.path.dirname(os.path.dirname(f))) if sub else os.path.basename(f)[:-6]
            k = (sid, os.path.basename(f) if sub else "")
            sz = _size(f)
            if k not in best or sz > best[k][0]:
                best[k] = (sz, f, sid)
    out = {}
    for _, f, sid in best.values():
        try:
            fh = open(f, "rb")
        except OSError:
            continue
        with fh:
            for ln in fh:
                if b"/memory/" not in ln or b"tool_use" not in ln:
                    continue
                try:
                    j = json.loads(ln)
                except ValueError:
                    continue
                content = (j.get("message") or {}).get("content") if j.get("type") == "assistant" else None
                for c in content if isinstance(content, list) else []:
                    if not isinstance(c, dict) or c.get("type") != "tool_use":
                        continue
                    inp = c.get("input") or {}
                    if c.get("name") in ("Write", "Edit", "MultiEdit"):
                        paths = [inp.get("file_path") or ""]
                    elif c.get("name") == "Bash":
                        paths = [m.group(2) for m in _MEM_SHELL_WRITE.finditer(inp.get("command") or "")]
                    else:
                        continue
                    for path in paths:
                        if "/projects/" in path and "/memory/" in path and path.endswith(".md"):
                            out.setdefault(path.split("/projects/", 1)[1], []).append(
                                (j.get("timestamp") or "", sid, c["name"]))
    return out


def _size(f):
    try:
        return os.path.getsize(f)
    except OSError:
        return 0


def attribute_memory(dirs, owners, writes=None):
    """({(org, position): {file: [(config dir, folder key, path)]}}, [unattributed paths]): every folder memory
    file but the index, by the owner of its originSessionId; failing that, with `writes` (memory_writes), by
    the last of its writers whose session has a position (of_architect, 2026-11-09: 742 files had no
    originSessionId)."""
    by, loose = {}, []
    for d, key, m in folder_memories(dirs):
        for f in sorted(os.listdir(m)):
            path = os.path.join(m, f)
            if f == "MEMORY.md" or not f.endswith(".md") or not os.path.isfile(path):
                continue
            head = (_read(path) or b"")[:4000].decode("utf-8", "replace")
            o = _ORIGIN.search(_split_front(head)[0] or head[:600])
            own = owners.get(o.group(1)) if o else None
            if not own and writes:
                known = [w for w in sorted(writes.get(f"{key}/memory/{f}") or []) if owners.get(w[1])]
                own = owners.get(known[-1][1]) if known else None
            if own:
                by.setdefault(own, {}).setdefault(f, []).append((d, key, path))
            else:
                loose.append(path)
    return by, loose


def union2(a, b):
    """Two copies with no common base, merged without dropping a line: the shared lines once, where they differ
    both sides (a's then b's). The frontmatter is the copy whose `modified:` is later (b's on a tie)."""
    import difflib
    dec = lambda x: x.decode("utf-8", "surrogateescape")  # noqa: E731
    fa, ba = _split_front(dec(a))
    fb, bb = _split_front(dec(b))
    ma, mb = (_MODIFIED.search(f) for f in (fa, fb))
    front = fa if (ma and mb and ma.group(1) > mb.group(1)) or (fa and not fb) else fb
    la, lb = ba.splitlines(keepends=True), bb.splitlines(keepends=True)
    out = []
    for op, i1, i2, j1, j2 in difflib.SequenceMatcher(None, la, lb, autojunk=False).get_opcodes():
        out += la[i1:i2]
        if op in ("replace", "insert"):
            out += lb[j1:j2]
    body = "".join(out)
    return (front + body).encode("utf-8", "surrogateescape")


def merge_copy(t, b, s):
    """(merged, action) of one source copy `s` into the position's copy `t`, `b` the source copy last taken."""
    if t is None:
        return s, "copy"
    if s == t:
        return t, "same"
    if b is not None and s == b:
        return t, "keep"
    if b is not None and t == b:
        return s, "update"
    if b is not None:
        return merge3(t, b, s), "merge3"
    return union2(t, s), "union"


def _mtime(path):
    try:
        return os.path.getmtime(path)
    except OSError:
        return 0


def _modified(data, path):
    m = _MODIFIED.search(_split_front((data or b"").decode("utf-8", "replace"))[0])
    if m:
        return m.group(1)
    return time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(_mtime(path)))


def build_index(mdir, known_lines):
    """The position's MEMORY.md: one line per file, newest first (frontmatter `modified:`, else the file's time).
    A file keeps the line its own index had, else a folder index's line, else one made from its name and
    description. Lines that name no file stay after the list."""
    cur = (_read(os.path.join(mdir, "MEMORY.md")) or b"").decode("utf-8", "replace").splitlines()
    own, rest = {}, []
    for ln in cur:
        m = _LINK.search(ln)
        if m and os.path.basename(m.group(1)) not in own:
            own[os.path.basename(m.group(1))] = ln
        elif ln.strip() and not m:
            rest.append(ln)
    files = [f for f in os.listdir(mdir) if f.endswith(".md") and f != "MEMORY.md"]
    stamped = []
    for f in files:
        data = _read(os.path.join(mdir, f))
        line = own.get(f) or known_lines.get(f)
        if not line:
            fm = _split_front((data or b"").decode("utf-8", "replace"))[0]
            nm = _re.search(r"^name:\s*(.+)$", fm, _re.M)
            ds = _re.search(r"^description:\s*['\"]?(.*?)['\"]?\s*$", fm, _re.M)
            line = f"- [{(nm.group(1).strip() if nm else f[:-3])}]({f})" + (f" — {ds.group(1)}" if ds else "")
        stamped.append((_modified(data, os.path.join(mdir, f)), f, line))
    lines = [x[2] for x in sorted(stamped, key=lambda x: (x[0], x[1]), reverse=True)] + rest
    return ("\n".join(lines) + "\n").encode() if lines else b""


def seed_position_memory(mdir, files, dirs, base_root=None, dry_run=False):
    """`mdir` is the scope's directory (of_memory.directory). Merge its attributed folder files (`files`: {file: [(config dir, key, path)]}) into its directory,
    oldest copy first, each against the copy last taken from that account and folder. Rebuilds the index when
    a file changed or it is missing. Returns [(file, action)] for the files that changed."""
    import of_memory
    base_root = base_root or os.path.join(STATE_DIR, "capacity", "memory-base", "positions")
    bkey = os.path.relpath(mdir, os.path.dirname(os.path.dirname(mdir)))  # <org>/<scope id>
    acts = []
    for f, copies in sorted(files.items()):
        t = _read(os.path.join(mdir, f))
        changed, last = False, None
        for d, key, path in sorted(copies, key=lambda c: _mtime(c[2])):
            bpath = os.path.join(base_root, bkey, short(d).strip("~/") or "default", key, f)
            s = _read(path)
            if s is None:
                continue
            t2, act = merge_copy(t, _read(bpath), s)
            if act not in ("same", "keep"):  # report the strongest: union > merge3 > update > copy
                changed = True
                last = max(last or act, act, key=["copy", "update", "merge3", "union"].index)
            t = t2
            if not dry_run:
                _write(bpath, s)
        if changed:
            acts.append((f, last))
            if not dry_run:
                of_memory.ensure(mdir)
                _write(os.path.join(mdir, f), t)
                # the newest copy's time, not the seeding's: a file with no `modified:` sorts by it in the index
                newest = max((_mtime(p) for _, _, p in copies), default=0)
                if newest:
                    os.utime(os.path.join(mdir, f), (newest, newest))
    if not dry_run and (acts or (os.path.isdir(mdir) and not os.path.exists(os.path.join(mdir, "MEMORY.md")))):
        known = {}
        for d, key, m in sorted(folder_memories(dirs), key=lambda x: _mtime(os.path.join(x[2], "MEMORY.md"))):
            for ln in (_read(os.path.join(m, "MEMORY.md")) or b"").decode("utf-8", "replace").splitlines():
                lm = _LINK.search(ln)
                if lm and os.path.basename(lm.group(1)) in files:
                    known[os.path.basename(lm.group(1))] = ln  # the newest folder index wins
        of_memory.ensure(mdir)
        _write(os.path.join(mdir, "MEMORY.md"), build_index(mdir, known))
    return acts


def seed_memory(positions, only=None, extra_sessions=None, dirs=None, root=None, dry_run=False, log=print,
                transcripts=False):
    """Seed every memory directory (or only the one of position `only` = (org, name)) from the accounts' folder
    memories (RFC 0006 §2.2), each position's files into its scope's directory (of_memory.directory).
    `extra_sessions` {session: (org, name)} adds sessions the store does not know yet. Returns {"positions":
    {dir: [(file, action)]}, "owners": {dir: {file: copies}}, "members": {dir: [names]}, "unattributed": [paths]}."""
    import of_memory
    dirs = dirs if dirs is not None else config_dirs()
    owners = session_owners(_session_rows(), positions)
    owners.update(extra_sessions or {})
    writes = memory_writes(dirs) if transcripts else None
    by, loose = attribute_memory(dirs, owners, writes)
    pos = {(p.get("_org"), p["name"]): p for p in positions}
    scoped, members = {}, {}
    for own, files in by.items():
        mdir = of_memory.directory(pos.get(own) or {"name": own[1], "_org": own[0]}, root)
        members.setdefault(mdir, []).append(own[1])
        for f, copies in files.items():
            scoped.setdefault(mdir, {}).setdefault(f, []).extend(copies)
    want = of_memory.directory(pos.get(only) or {"name": only[1], "_org": only[0]}, root) if only else None
    out = {}
    for mdir, files in sorted(scoped.items()):
        if want and (mdir != want or only[1] not in members[mdir]):
            continue
        out[mdir] = seed_position_memory(mdir, files, dirs, dry_run=dry_run)
    return {"positions": out, "owners": scoped, "members": members, "unattributed": loose, "writes": writes,
            "sessions": owners}


_TYPE_ORDER = ("feedback", "project", "reference", "user")


def _session_hint(dirs, sid):
    """(cwd, first prompt) of a session with no position, for the keeper who decides whose lessons they are."""
    best = max((f for d in dirs for f in glob.glob(os.path.join(d, "projects", "*", f"{sid}.jsonl"))),
               key=_size, default=None)
    if not best:
        return None, None
    cwd = first = None
    with open(best, "rb") as fh:
        for n, ln in enumerate(fh):
            if n > 400 or (cwd and first):
                break
            try:
                j = json.loads(ln)
            except ValueError:
                continue
            cwd = cwd or j.get("cwd")
            m = j.get("message") or {}
            if not first and j.get("type") == "user" and isinstance(m.get("content"), str):
                first = " ".join(m["content"].split())[:160]
    return cwd, first


def _org_paths():
    """[(folder key prefix, org)] from orgs.yaml `paths`, longest first (Claude Code's key: the path, / and . as -)."""
    out = []
    try:
        import yaml
        with open(of_events.config_path("orgs.yaml")) as fh:
            doc = yaml.safe_load(fh) or {}
    except Exception:
        return out
    for o in doc.get("orgs") or []:
        for pth in (o.get("paths") or []) + ([o["path"]] if o.get("path") else []):
            out.append((_re.sub(r"[/.]", "-", os.path.expanduser(pth)), o.get("name")))
    return sorted(out, key=lambda x: -len(x[0]))


def _org_of_folder(key, org_paths):
    return next((o for pre, o in org_paths if key == pre or key.startswith(pre + "-")), None)


def leftover_memory(loose, writes, owners, dirs, org_paths=None):
    """{org or None: [row]} of the files no position took, one row per file name and folder (its newest copy),
    feedback first: {type, file, folder, name, description, path, copies, writer, hint}. The org is the one of
    any position that ever wrote it, else the organization whose checkout holds the folder (None: unknown)."""
    groups = {}
    for path in loose:
        groups.setdefault(os.path.basename(path), []).append(path)
    hints, rows = {}, {}
    org_paths = _org_paths() if org_paths is None else org_paths
    for fname, paths in groups.items():
        path = max(paths, key=_mtime)
        rel = path.split("/projects/", 1)[1]
        folders = sorted({p.split("/projects/", 1)[1].split("/memory/")[0] for p in paths})
        fm = _split_front(((_read(path) or b"")[:4000]).decode("utf-8", "replace"))[0]
        typ = _re.search(r"^\s*type:\s*['\"]?(\w+)", fm, _re.M)
        nm = _re.search(r"^name:\s*(.+)$", fm, _re.M)
        ds = _re.search(r"^description:\s*['\"]?(.*?)['\"]?\s*$", fm, _re.M)
        ws = sorted(w for p in paths for w in (writes or {}).get(p.split("/projects/", 1)[1]) or [])
        org = next((owners[w[1]][0] for w in reversed(ws) if owners.get(w[1])), None) or \
            _org_of_folder(rel.split("/memory/")[0], org_paths)
        writer = ws[-1][1] if ws else None
        if writer and writer not in hints:
            hints[writer] = _session_hint(dirs, writer)
        rows.setdefault(org, []).append({
            "type": typ.group(1) if typ else None, "file": fname, "folder": rel.split("/memory/")[0], "folders": folders,
            "name": nm.group(1).strip() if nm else None, "description": ds.group(1) if ds else None, "path": path,
            "copies": len(paths), "writer": writer, "hint": hints.get(writer)})
    rank = lambda r: (_TYPE_ORDER.index(r["type"]) if r["type"] in _TYPE_ORDER else 9, r["folder"], r["file"])  # noqa: E731
    return {o: sorted(rs, key=rank) for o, rs in rows.items()}


def write_leftover_report(org, rows, root=None, now=None, dry_run=False):
    """The structure keeper's list of folder memory files no position took (RFC 0006 §2.2), feedback first, in
    the organization's memory directory (mode 700, never committed: memory can hold what a repository must not)."""
    import of_memory
    d = os.path.join(root or of_memory.root(), org or "_")
    path = os.path.join(d, "_unattributed.md")
    if dry_run:
        return path
    home = os.path.expanduser("~")
    sh = lambda x: ("~" + x[len(home):]) if x and x.startswith(home) else x  # noqa: E731
    out = [f"# Folder memory no position took ({org or 'no organization'})", "",
           f"Written by `of capacity memory --from-transcripts --report` on {_iso(now or time.time())[:16]}Z "
           "(RFC 0006 §2.2). Each file is in a folder memory, by its originSessionId or its writers no position "
           "could be named. Decide per file: a rule goes to a brief or a rules file, a position's lesson goes to "
           "its memory directory, the rest stays or is deleted. Feedback first.", ""]
    for typ in list(_TYPE_ORDER) + [None]:
        part = [r for r in rows if r["type"] == typ or (typ is None and r["type"] not in _TYPE_ORDER)]
        if not part:
            continue
        out += [f"## {typ or 'no type'} ({len(part)})", ""]
        for r in part:
            where = r["folder"] if len(r.get("folders") or []) <= 1 else f"{len(r['folders'])} folders"
            line = f"- `{r['file']}` ({where}, {r['copies']} cop{'y' if r['copies'] == 1 else 'ies'}): " \
                   f"{r['description'] or r['name'] or 'no description'}. Newest: {sh(r['path'])}."
            if r["writer"]:
                cwd, first = r["hint"] or (None, None)
                line += f" Written by session {r['writer'][:8]}" + (f" in {sh(cwd)}" if cwd else "") + \
                        (f", first task: \"{first}\"" if first else "") + "."
            out.append(line)
        out.append("")
    of_memory.ensure(d)
    _write(path, "\n".join(out).encode())
    return path



def input_draft(ansi_lines):
    """The text typed into Claude Code's input box, or '' (a dim suggestion is not a draft)."""
    plain_all = [ANSI.sub("", x) for x in ansi_lines]
    if any(DIALOG_MARK.search(x) for x in plain_all[-25:]):
        return None  # a menu or question dialog is open: there is no input box to type into
    start, marks = None, [i for i, x in enumerate(plain_all) if x.lstrip().startswith("❯")]

    def boxed(i):  # the input box sits right under a horizontal rule; history and agent lists do not
        j = i - 1
        while j >= 0 and not plain_all[j].strip():
            j -= 1
        return j >= 0 and plain_all[j].strip().startswith("─")
    boxes = [i for i in marks if boxed(i)]
    if boxes:
        start = boxes[-1]
    elif marks:
        start = marks[-1]  # the box is the last prompt mark; earlier ones are history
    if start is None:
        return None  # no input box on screen: not at an agent prompt
    if _re.match(r"^\s*❯\s*\d+\.\s", plain_all[start]):
        return None  # "❯ 1. …" is a selected menu option, never the input box
    out = []
    for ln in ansi_lines[start:]:
        plain = ANSI.sub("", ln)
        if plain.strip().startswith("─") and out:
            break
        body = plain.replace("❯", "", 1).replace("\xa0", " ").strip() if not out else plain.strip()
        if body and not any(m in ln for m in DIM):
            out.append(body)
        elif not out:
            out.append("")
    return "\n".join(x for x in out if x).strip()


def proc_env(pid):
    """Selected environment of a running process (macOS/Linux `ps eww`): Zellij and herdr placement."""
    try:
        out = subprocess.run(["ps", "eww", "-o", "command=", "-p", str(pid)], capture_output=True, text=True,
                             timeout=10).stdout
    except Exception:
        return {}
    keep = ("ZELLIJ_PANE_ID", "ZELLIJ_SESSION_NAME", "HERDR_PANE_ID", "CLAUDE_CONFIG_DIR")
    return dict(t.split("=", 1) for t in out.split() if t.split("=", 1)[0] in keep and "=" in t)


def proc_args(pid):
    try:
        return subprocess.run(["ps", "-o", "args=", "-p", str(pid)], capture_output=True, text=True,
                              timeout=10).stdout.strip()
    except Exception:
        return ""


def first_pane_id(result):
    """The first `pane_id` anywhere in a herdr JSON result (create/split answers differ in shape)."""
    if isinstance(result, dict):
        if isinstance(result.get("pane_id"), str):
            return result["pane_id"]
        for v in result.values():
            x = first_pane_id(v)
            if x:
                return x
    elif isinstance(result, list):
        for v in result:
            x = first_pane_id(v)
            if x:
                return x
    return None


def place_command(ws_label, tab_label, cwd, workspaces, tabs, panes):
    """Pure: the herdr command that opens a new shell pane in tab `tab_label` of workspace `ws_label`
    (creating either when missing). Returns (command, follow-up rename or None)."""
    ws = next((w for w in workspaces if w.get("label") == ws_label), None)
    if not ws:
        return ["workspace", "create", "--label", ws_label, "--cwd", cwd, "--no-focus"], ("tab", tab_label)
    tab = next((t for t in tabs if t["workspace_id"] == ws["workspace_id"] and t.get("label") == tab_label), None)
    if not tab:
        return ["tab", "create", "--workspace", ws["workspace_id"], "--label", tab_label, "--cwd", cwd, "--no-focus"], None
    ps = [x["pane_id"] for x in panes if x.get("tab_id") == tab["tab_id"]]
    split = "right" if len(ps) % 2 == 1 else "down"
    return ["pane", "split", ps[-1], "--direction", split, "--cwd", cwd, "--no-focus"], None


def launch_prompt(note_path, resumed=False, model=None, restarted=False):
    """The first prompt of a moved session: the text `_inject` declares and the command line carries.
    model: the new model, when the move changes it; restarted: a restart on the same account and model."""
    if restarted:
        return f"of_capacity restarted this session on the same account. Read {note_path} and follow it."
    if model:
        return f"of_capacity restarted this session on {model}. Read {note_path} and follow it."
    if resumed:
        return f"of_capacity resumed this session after a move that did not finish. Read {note_path} and follow it."
    return f"of_capacity moved this session to another account. Read {note_path} and follow it."


def launch_command(cwd, target, sid, name, note_path, model=None, effort=None, bypass=True, resumed=False,
                   memory_dir=None, prompt=None, deny=None, state_dir=None, tools=None, write=True, org=None,
                   position=None):
    """memory_dir: the position's own memory (RFC 0006), the same on every account; deny: its credential deny rules
    (deny_for), so a moved or resumed session keeps what of spawn gave it. Both go into one settings file, as of spawn
    writes it (of_spawn.settings_file): a fresh pane's shell takes at most 1,024 bytes a line, and the deny rules
    alone can pass 4 KB (of_platform, 2026-11-11). tools: (argv, settings keys) of the position's tool profile
    (tools_for; docs/tools.md §4): its --mcp-config and its allowedMcpServers / enabledPlugins, in the same file.
    org: the position's organization, whose work clone the Linux sandbox lets it write, as of spawn passes it (card
    OF-265, hand-over ab9ed07b; of_platform, message 01a204ac-af90).
    In a position's own folder (of_spawn.in_position_folder), write=True also does what of spawn and of
    resume-command do at each start: it refuses while a clone below is not ready, and writes the folder's CLAUDE.md as
    a fresh copy of the AGENTS.md of each clone named for one of the organization's repositories (of_spawn.repo_names
    of `position`; of_secrets-review on organic-framework PR 608, of_platform's message 01a207f5-c430).
    write=False: name the file and leave it as it is. A move, a resume and a restore build the line that way for
    their log and their dry run, and build it again with write=True right before record_launch, after the last step
    that can stop the launch. Until then the live session's file is the one its launch recorded, and a move that
    stops at /exit leaves it so; and nothing the session writes into the file while it exits is what it restarts on
    (of_review on PR 516)."""
    env = ["env", "-u", "CLAUDE_CONFIG_DIR"] if is_default(target) else [f"CLAUDE_CONFIG_DIR={_q(target)}"]
    parts = ["cd", _q(cwd), "&&", *env, "claude", "--resume", sid, "-n", name]
    import of_spawn
    if write and org and of_spawn.in_position_folder(cwd, org):
        unready = [c for c in of_spawn.position_clones(cwd) if not of_spawn.clone_ready(c)]
        if unready:
            raise MoveError(f"{name}: {', '.join(unready)}: .git/commondir must be a file holding '.' before a session "
                            f"starts above it; the owner's setup writes it")
        try:
            of_spawn.prepare_folder(cwd, org, of_spawn.repo_names(position or {}, _org_checkouts(org)))
        except Exception as e:  # noqa: BLE001 - its instructions would not load: no start there
            raise MoveError(f"{name}: the CLAUDE.md of {cwd} was not written ({type(e).__name__}: {e})")
    t_argv, t_settings = tools or ([], {})
    # the agents' settings as at spawn: feedback drafts off (PR 185), env GIT_CEILING_DIRECTORIES (of_platform,
    # PR 216), a tool profile's env joined to it
    settings = of_spawn.session_settings(json.dumps({"autoMemoryDirectory": memory_dir}) if memory_dir else None,
                                         list(deny) if deny else None, t_settings, scratch=(cwd, sid), org=org)
    parts += ["--settings", _q(of_spawn.settings_file(settings, sid, state_dir) if write
                               else os.path.join(state_dir or STATE_DIR, "spawn", f"{sid}.settings.json"))]
    parts += [_q(str(x)) for x in t_argv or []]
    if model:
        parts += ["--model", model]
    if effort:
        parts += ["--effort", effort]
    if bypass:
        parts.append("--dangerously-skip-permissions")
    parts.append(_q(prompt or launch_prompt(note_path, resumed)))
    return " ".join(parts)


def record_launch(sid, position, org, by, log=print, state_dir=None, emit=None):
    """Record the settings file a session is about to start on, as of spawn records it (of_spawn.record_settings):
    the agent host's bootstrap compares each running session's file with this record, and a moved session with none
    reads as not restarted (of_server, message 01a20340-445c). Called right before the launch, after launch_command
    wrote the file (write=True). A move never fails on it: the reason is logged."""
    try:
        import of_spawn
        return of_spawn.record_settings({"session": sid, "position": position, "org": org}, state_dir, emit, by=by)
    except Exception as e:  # noqa: BLE001
        log(f"  settings file not recorded ({type(e).__name__}: {e})")
        return None


def deny_for(p, log=print):
    """The position's credential deny rules, as of spawn writes them (docs/registry.md, Credentials; of_platform,
    2026-11-11). None without a position or with a broken catalogue: of registry check reports that, and the guard
    still applies."""
    if not p or not p.get("name"):
        return None
    try:
        import of_credentials
        import of_spawn
        return of_spawn.deny_rules(p["name"], p.get("_org"), of_credentials.load()) or None
    except Exception as e:  # noqa: BLE001
        log(f"credentials: no deny rules for {p['name']} ({type(e).__name__}: {e}); the guard still applies")
        return None


def _q(s):
    return s if _re.match(r"^[\w:./=@%+~-]+$", s) else "'" + s.replace("'", "'\\''") + "'"


def last_model(transcript):
    """The model of the session's last main-thread assistant message."""
    try:
        size = os.path.getsize(transcript)
        with open(transcript, "rb") as fh:
            fh.seek(max(0, size - 2_000_000))
            lines = fh.read().decode("utf-8", "replace").splitlines()
    except Exception:
        return None
    for ln in reversed(lines):
        try:
            j = json.loads(ln)
        except ValueError:
            continue
        m = j.get("message")
        if j.get("type") == "assistant" and isinstance(m, dict) and m.get("model") and not j.get("isSidechain") \
                and not str(m.get("model")).startswith("<"):
            return m["model"]
    return None


def limit_stop(transcript, tail=262_144):
    """When the session stopped on its account's usage limit and has not had a reply since: the epoch of the
    harness's synthetic "You've hit your ... limit" message (isApiErrorMessage, apiError usage_limit_reached) when
    it is the last main-thread assistant record; else None. Observed in the session itself, minutes before a probe
    sees the account rejected (2026-11-10: stop 20:08:15Z, probe 20:10:20Z; probes run at most every 30 minutes)."""
    try:
        size = os.path.getsize(transcript)
        with open(transcript, "rb") as fh:
            fh.seek(max(0, size - tail))
            lines = fh.read().decode("utf-8", "replace").splitlines()
    except Exception:
        return None
    for ln in reversed(lines):
        try:
            j = json.loads(ln)
        except ValueError:
            continue
        if j.get("type") != "assistant" or j.get("isSidechain"):
            continue
        if j.get("isApiErrorMessage") and (j.get("apiError") == "usage_limit_reached" or _re.search(
                r"hit your .{0,20}limit", json.dumps((j.get("message") or {}).get("content") or ""))):
            return _ts(j.get("timestamp") or "") or None
        return None
    return None


def last_field(transcript, key):
    """The last main-thread record's value of `key` (cwd, permissionMode) in a transcript."""
    try:
        size = os.path.getsize(transcript)
        with open(transcript, "rb") as fh:
            fh.seek(max(0, size - 2_000_000))
            lines = fh.read().decode("utf-8", "replace").splitlines()
    except Exception:
        return None
    for ln in reversed(lines):
        if f'"{key}"' not in ln:
            continue
        try:
            j = json.loads(ln)
        except ValueError:
            continue
        if j.get(key) and not j.get("isSidechain"):
            return j[key]
    return None


def pending_question(transcript):
    """The session's last AskUserQuestion that has no tool result yet: (input, timestamp) or None."""
    asked, answered = None, set()
    try:
        with open(transcript, encoding="utf-8", errors="replace") as fh:
            for ln in fh:
                if "AskUserQuestion" not in ln and "tool_result" not in ln:
                    continue
                try:
                    j = json.loads(ln)
                except ValueError:
                    continue
                m = j.get("message")
                for c in (m.get("content") if isinstance(m, dict) and isinstance(m.get("content"), list) else []):
                    if not isinstance(c, dict):
                        continue
                    if c.get("type") == "tool_use" and c.get("name") == "AskUserQuestion":
                        asked = (c.get("id"), c.get("input"), j.get("timestamp"))
                    elif c.get("type") == "tool_result":
                        answered.add(c.get("tool_use_id"))
    except Exception:
        return None
    if asked and asked[0] not in answered:
        return asked[1], asked[2]
    return None


def stopped_tasks(transcript_path, since_iso):
    """The scheduled tasks an exit stopped: each "Stopped scheduled task: <prefix>…" notice at or after `since_iso`,
    resolved to the latest CronCreate before it whose prompt starts with the prefix (its first 60 characters), else to a
    session_cron_carry task (recurring ones only are listed there), else {"prompt": prefix, "unmatched": True}.
    2026-11-20: Claude Code 2.1.329 stops a session's scheduled tasks when it exits through "Exit and stop tasks", and
    --resume no longer brings them back; 20 tasks in 9 sessions were stopped by moves that morning."""
    since = datetime.fromisoformat(since_iso.replace("Z", "+00:00"))
    marker = "Stopped scheduled task: "
    created, carried, stopped = [], [], {}
    by_tool_use = {}

    def latest_match(tasks, prefix):
        return next((t for t in reversed(tasks) if prefix and t["prompt"].startswith(prefix[:60])), None)

    with open(transcript_path, "rb") as fh:
        for line in fh:
            # a transcript runs to hundreds of MB: parse only the lines that can matter (a CronCreate call, its result,
            # a carry, a stop notice)
            if b"CronCreate" not in line and b"session_cron_carry" not in line and marker.encode() not in line \
                    and not (b"toolUseResult" in line and any(k.encode() in line for k in by_tool_use)):
                continue
            try:
                record = json.loads(line)
            except (ValueError, RecursionError):
                continue
            if not isinstance(record, dict):
                continue
            kind = record.get("type")
            if kind in ("assistant", "user"):
                message = record.get("message")
                blocks = message.get("content") if isinstance(message, dict) else None
                if not isinstance(blocks, list):
                    continue
                for block in blocks:
                    if not isinstance(block, dict):
                        continue
                    if kind == "assistant" and block.get("type") == "tool_use" and block.get("name") == "CronCreate":
                        task = block.get("input")
                        if not (isinstance(task, dict) and isinstance(task.get("prompt"), str)
                                and isinstance(task.get("cron"), str)):
                            continue
                        created.append(task)
                        if isinstance(block.get("id"), str):
                            by_tool_use[block["id"]] = task
                    elif kind == "user" and block.get("type") == "tool_result" and len(blocks) == 1:
                        use_id, result = block.get("tool_use_id"), record.get("toolUseResult")
                        if (isinstance(use_id, str) and use_id in by_tool_use and isinstance(result, dict)
                                and isinstance(result.get("id"), str)):
                            by_tool_use[use_id]["id"] = result["id"]
            elif kind == "attachment":
                attachment = record.get("attachment")
                if isinstance(attachment, dict) and attachment.get("type") == "session_cron_carry":
                    tasks = attachment.get("tasks")
                    if isinstance(tasks, list):
                        carried = [t for t in tasks if isinstance(t, dict) and isinstance(t.get("prompt"), str)
                                   and isinstance(t.get("cron"), str)]
            elif kind == "system":
                content, timestamp = record.get("content"), record.get("timestamp")
                if not isinstance(content, str) or not content.startswith(marker) or not isinstance(timestamp, str):
                    continue
                try:
                    if datetime.fromisoformat(timestamp.replace("Z", "+00:00")) < since:
                        continue
                except (TypeError, ValueError):
                    continue
                prefix = content[len(marker):].rstrip().rstrip("…").rstrip()
                if prefix in stopped:
                    continue
                task = latest_match(created, prefix)
                if task:
                    old_id = task.get("id")
                    if not old_id and task.get("recurring", True):
                        old_id = next((t.get("id") for t in reversed(carried)
                                       if t["prompt"] == task["prompt"] and t["cron"] == task["cron"]), None)
                    stopped[prefix] = {"cron": task["cron"], "recurring": task.get("recurring", True),
                                       "prompt": task["prompt"], "id": old_id}
                elif carry := latest_match(carried, prefix):
                    stopped[prefix] = {"cron": carry["cron"], "recurring": True, "prompt": carry["prompt"],
                                       "id": carry.get("id")}
                else:
                    stopped[prefix] = {"prompt": prefix, "unmatched": True}
    return list(stopped.values())


def _write_handover_note(path, note, stopped=(), log=print):
    if stopped:
        lines = ["", "The exit stopped these scheduled tasks, and they do not come back with --resume "
                 "(Claude Code 2.1.329 and later). Run CronList, then re-create with CronCreate each one "
                 "that is not there, with the same schedule and prompt:", ""]
        for task in stopped:
            if task.get("unmatched"):
                lines.append("- The full prompt was not found in the transcript. Recorded prefix:")
            else:
                kind = "recurring" if task["recurring"] else "one-shot"
                old_id = f"`{task['id']}`" if task["id"] else "unavailable"
                lines.append(f"- `{task['cron']}` ({kind}, old ID {old_id})")
            prompt = task["prompt"]
            fence = "```"
            while fence in prompt:
                fence += "`"
            lines.extend(["", "  " + fence, "  " + prompt.replace("\n", "\n  "), "  " + fence, ""])
        note += "\n".join(lines)
    with open(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w",
              encoding="utf-8", errors="backslashreplace") as fh:
        os.fchmod(fh.fileno(), 0o600)
        fh.write(note)
    if stopped:
        log(f"  recorded {len(stopped)} stopped scheduled task(s) in the hand-over note")


# Claude Code's own bridges to its sandbox's network proxies on Linux (2026-11-22, on the agent host: every sandboxed
# session has them, so each read as holding background work and no balancer move would take it). Their names exactly,
# as sandbox-runtime makes them: any other socat on a claude-*.sock is someone's work (of_review on PR 535).
_SANDBOX_PROXY = _re.compile(r"^socat UNIX-LISTEN:\S*/claude-(?:http|socks)-[0-9a-f]{16}\.sock,")


def background_processes(pid):
    """What runs under the harness process besides MCP servers and the harness's own helpers: the commands its
    background shells run."""
    out = []
    try:
        kids = subprocess.run(["pgrep", "-P", str(pid)], capture_output=True, text=True, timeout=10).stdout.split()
        for c in kids:
            a = proc_args(c)
            if (not a or "mcp" in a.split()[0].lower() or "mcp-" in a or a.startswith("caffeinate ")
                    or _SANDBOX_PROXY.match(a)):
                continue  # MCP servers, the keep-awake while a turn runs, the sandbox's proxy bridge
            cmd = a.split("&& eval ", 1)[-1] if "&& eval " in a else a
            out.append(cmd.rsplit(" < /dev/null", 1)[0].strip("'")[:400])
    except Exception:
        pass
    return out


def question_note(q, ts):
    qs = (q or {}).get("questions") or []
    lines = [f"Your question to the founder (asked {ts}) was open when the move closed its dialog; it is lost "
             "unless you ask again. **Ask it again with `of ask --blocking`**, with its options in "
             "`--options \"a|b\"`, so it shows in his popup and in herdr. Re-check any time it names first."]
    for x in qs:
        lines.append(f"- {x.get('header') or 'question'}: {x.get('question')}")
        for o in x.get("options") or []:
            lines.append(f"  - option «{o.get('label')}»: {o.get('description') or ''}")
    return "\n".join(lines)


def effort_of(d, model):
    try:
        with open(os.path.join(d, "settings.json")) as fh:
            return ((json.load(fh).get("modelSettings") or {}).get(model) or {}).get("effortLevel")
    except Exception:
        return None


HOLDER_LAG_NOTE = ("If `of inbox --mine` or `of send` answers `403 not_holder` right after this, the relay server has "
                   "not seen your new process yet; it should within about 10 seconds (of_server, 2026-11-07), so retry in "
                   "10 to 20 seconds, do not investigate.")

SCHEDULED_TASKS_NOTE = ("For scheduled tasks (crons, wake-ups), run CronList first. Re-create the tasks listed "
                        "below as stopped by the exit. Other listed tasks come back only on Claude Code versions "
                        "before 2.1.329. Re-create only what CronList lacks. Re-creating a task that came back "
                        "makes it run twice (2026-11-14).")


def balance_why(reason):
    """The sentence a balancer move's note gives for it, from the plan's reason (fill, relief, rescue or restore)."""
    kind = str(reason or "").split(":", 1)[0]
    if kind == "fill":
        return ("the balancer moved it to use model capacity that would otherwise expire unused "
                "(founder, 2026-11-06).")
    if kind == "rescue":
        if reason.startswith("rescue: woken on its account at "):
            return f"the session was {reason.split(': ', 1)[1]}."
        return "the old account stopped accepting work."
    if kind == "restore":
        names = str(reason).split(":", 1)[1].split(" missing on ", 1)[0].strip()
        return f"{names} (a tool your position uses) was missing on the old account; this one has it signed in."
    return "the old account is about to reach its model limits."


def handover_note(name, sid, src, dst, account, continuation, ts, extra=None, model=None, why=None, restarted=False,
                  bg=()):
    """model: (old, new) when the move changes the session's model; why: the reason, said to the session;
    restarted: a restart on the same account and model (move --restart); bg: the commands of the background
    processes the exit stopped (from `ps`), listed first: a window, a watch or a guard among them stands open with
    nothing behind it until the session re-attaches it (2026-11-22: a user organization's keeper lost two production
    windows' watchdogs in a relief move, and found them below the scheduled tasks)."""
    if why and why.strip() and why.strip()[-1] not in ".!?":
        why = why.strip() + "."  # a reason runs into the next sentence otherwise (PR 269 review)
    if restarted:
        lines = [f"# Restart: {name}, on {account}", "",
                 f"`of_capacity` restarted this session (`{sid}`) at {ts} on the same account, `{short(dst)}` "
                 f"({account}). " + (f"{why.strip()} " if why else "")
                 + "Same session, same pane, same name; your context, memory and files are carried, and your model, "
                   "effort and permissions are unchanged.", ""]
    elif model:
        moved = f" and moved it from `{short(src)}` to `{short(dst)}` ({account})" if src != dst else ""
        lines = [f"# Model change: {name}, on {account}", "",
                 f"`of_capacity` restarted this session (`{sid}`) at {ts} on `{model[1]}` (was `{model[0]}`){moved}. "
                 + (f"{why.strip()} " if why else "")
                 + "Same session, same pane, same name; your context, memory and files are carried, and your effort "
                   "and permissions are unchanged.", ""]
    else:
        # the reason is the caller's when it gives one (2026-11-17: a move by hand to drop a tool said
        # "near its model limits" and "nothing else changed", both untrue)
        lines = [f"# Account move: {name}, now on {account}", "",
                 f"`of_capacity` moved this session (`{sid}`) at {ts} from `{short(src)}` to `{short(dst)}` "
                 f"({account}): " + (why.strip() if why else "the old account is near its model limits.")
                 + " Same session, same pane, same name; your context, memory and files are carried."
                 + ("" if why else " Nothing else changed."), ""]
    if bg:
        lines += ["## First: your background work stopped", "",
                  "These processes ran under your old process and stopped with it at the move (from `ps`). A window, "
                  "a watch, a guard or a poll among them now stands with nothing behind it: re-attach or close those "
                  "first, before anything else in this note, then re-create the rest you still need:"]
        lines += [f"- `{c}`" for c in bg] + [""]
    crons = (continuation or {}).get("session_crons") or []
    tasks = [t for t in (continuation or {}).get("background_tasks") or [] if t.get("status") == "running"]
    if crons or tasks:
        lines.append(SCHEDULED_TASKS_NOTE + " Monitors and background shells died with the old process. "
                     "Your last record of them:")
        for c in crons:
            lines.append(f"- cron/wake-up: {json.dumps(c, ensure_ascii=False)[:2000]}")
        for t in tasks:
            lines.append(f"- background {t.get('type')}: {t.get('description') or ''} "
                         f"({(t.get('command') or '')[:160]!r})")
        lines += ["Re-create the ones you still need that are not there.", ""]
    else:
        lines += ["The pre-exit record lists no crons, monitors or background tasks.", ""]
    lines += ["Check that the move kept your context: reply in at most three lines with",
              "1. what you were working on before this message, and",
              "2. your next step.",
              "Then declare your state with `of status` as usual and carry on (or stay idle if you were waiting).",
              "", HOLDER_LAG_NOTE]
    if extra:
        lines += ["", "## From your organization", "", extra.strip()]
    return "\n".join(lines) + "\n"


def workplace_edit(text, name, account):
    """Set `account <dir>` in the position's holder.workplace line of a registry, keeping its formatting
    and its quoting. Returns (new text, changed); the text is unchanged unless the result is valid YAML
    (a lost closing quote once made a whole registry unreadable, 2026-11-06)."""
    lines = text.split("\n")
    in_pos, changed = False, False
    for i, ln in enumerate(lines):
        m = _re.match(r"^(\s*)- name:\s*(\S+)\s*$", ln)
        if m:
            in_pos = m.group(2) == name
            continue
        w = _re.match(r"^(\s+workplace:\s*)(.*?)\s*$", ln)
        if in_pos and w:
            head, value = w.group(1), w.group(2)
            q = value[0] if value[:1] in ("'", '"') and value[-1:] == value[:1] and len(value) > 1 else ""
            inner = value[1:-1] if q else value
            inner = _re.sub(r",\s*account [^,]+$", "", inner)
            new = f"{head}{q}{inner}, account {account}{q}"
            changed = new != ln
            lines[i] = new
            break
    out = "\n".join(lines)
    if changed:
        try:
            import yaml
            yaml.safe_load(out)
        except Exception:
            return text, False
    return out, changed


def _registry_session_edit(text, name, session, previous_session, on_no_edit=lambda _: None):
    import yaml

    def field(node, key):
        if isinstance(node, yaml.MappingNode):
            for k, v in node.value:
                if k.value == key:
                    return k, v
        return None, None

    _, positions = field(yaml.compose(text, Loader=getattr(yaml, "CSafeLoader", yaml.SafeLoader)), "positions")
    entries = positions.value if isinstance(positions, yaml.SequenceNode) else ()
    reason = "position is missing from the registry"
    for i, pos in enumerate(entries):
        _, label = field(pos, "name")
        if label is None or label.value != name:
            continue
        holder_key, holder = field(pos, "holder")
        key, old = field(holder, "session")
        if not isinstance(old, yaml.ScalarNode) or not old.value or old.tag == "tag:yaml.org,2002:null":
            reason = "no holder.session value"
            break
        if old.value == session:
            reason = "holder.session already names the successor"
            break
        if previous_session is not None and old.value != previous_session:
            reason = "holder.session has changed"
            break
        # Composed aliases point to the definition, which can belong to another field or position.
        holder_line = text.split("\n")[holder_key.start_mark.line]
        next_line = entries[i + 1].start_mark.line if i + 1 < len(entries) else float("inf")
        start, end = old.start_mark.index, old.end_mark.index
        if (any(field(other, "holder")[1] is holder for j, other in enumerate(entries) if j != i)
                or "&" in holder_line or "*" in holder_line
                or not holder_key.start_mark.line <= old.start_mark.line < next_line
                or not key.end_mark.index <= start < end <= holder.end_mark.index):
            reason = "holder or session uses an anchor or alias"
            break
        # Keep flow delimiters outside the scalar's span. A block value's comment described the old session: it is
        # replaced by where the new one came from.
        trailing_newline = "\n" if text[end - 1] == "\n" else ""
        rest = "" if trailing_newline else text[end:].partition("\n")[0]
        if not holder.flow_style and (not rest.strip() or rest.lstrip().startswith("#")):
            return (text[:start] + session + f"  # continued-in from {old.value[:8]} (of_capacity)" + trailing_newline
                    + text[end + len(rest):])
        return text[:start] + session + trailing_newline + text[end:]
    on_no_edit(reason)
    return text


def _registry_diff(text, new, rel):
    import difflib

    # Unified diff needs a marker when a context or changed line has no line ending.
    lines = difflib.unified_diff(text.splitlines(True), new.splitlines(True), f"a/{rel}", f"b/{rel}")
    return "".join(line if line.endswith("\n") else line + "\n\\ No newline at end of file\n" for line in lines)


def propose_registry(registry_file, name, account=None, workplace=None, out_dir=None, session=None,
                     previous_session=None, on_no_edit=lambda _: None):
    """The registry change a move implies, as a unified diff for the organization's structure keeper
    (single writer, of_architect 2026-11-06): `of capacity` never edits a registry. `workplace` replaces
    the holder.workplace value (a new runtime or pane). `session` replaces holder.session if it still matches
    `previous_session` when supplied. The account is runtime state, not structure (both
    registries dropped it on 2026-11-06): an account-only move implies no registry change. Returns
    (diff text, path written or None); empty diff when nothing changes or the result is not valid YAML."""
    with open(registry_file) as fh:
        text = fh.read()
    new = text
    if workplace:
        lines, in_pos = text.split("\n"), False
        for i, ln in enumerate(lines):
            m = _re.match(r"^(\s*)- name:\s*(\S+)\s*$", ln)
            if m:
                in_pos = m.group(2) == name
                continue
            w = _re.match(r"^(\s+workplace:\s*)", ln)
            if in_pos and w:
                lines[i] = f"{w.group(1)}{json.dumps(workplace, ensure_ascii=False)}"
                break
        new = "\n".join(lines)
    if session or workplace:
        try:
            import yaml
            if session:
                new = _registry_session_edit(new, name, session, previous_session, on_no_edit)
            yaml.safe_load(new)
        except Exception as e:
            new = text
            if session:
                on_no_edit(f"could not validate registry YAML: {e}")
    rel = "registry/positions.yaml" if registry_file.endswith("registry/positions.yaml") else os.path.basename(registry_file)
    diff = _registry_diff(text, new, rel)
    path = None
    if diff and out_dir:
        of_events.own_dir(out_dir)
        path = os.path.join(out_dir, "registry.diff")
        of_events.write_new(path, diff)
    return diff, path


class MoveError(Exception):
    def __init__(self, msg, untrusted=None, stuck=None, cancelled_wait=False, retry_next_run=False):
        super().__init__(msg)
        self.untrusted = untrusted  # a folder no config trusts: the owner decides (of ask), never the tool
        self.stuck = stuck  # a pane the tool could not put back as it was: someone must look at it now
        # the move pressed Esc on the session's limit wait and then failed: the session no longer continues by
        # itself when its window reopens, so the balancer tries again on its next run, not after FAILED_RETRY_S
        self.cancelled_wait = cancelled_wait
        self.retry_next_run = retry_next_run  # what stopped it passes in seconds (a paste about to be sent)


# Claude Code shows a long paste as one placeholder line until Enter sends it. The relay types a message as such a
# paste and presses Enter a moment later (of_relay_client); a move that reads the box in between sees a draft.
PASTE_ONLY = _re.compile(r"\[Pasted text #\d+(?: \+\d+ lines)?\]")


def draft_error(name, pane, draft, cancelled_wait=False):
    """The move's refusal for a box that holds text. A box holding only a paste placeholder is retried on the next
    run: 2026-11-15, a move read the box between the relay's paste of a message and its Enter, and the stopped
    session sat out FAILED_RETRY_S on a spent account. Anything else may be a person's words and waits as before."""
    return MoveError(f"{name}: the input box in {pane} holds a draft: {draft[:80]!r}", cancelled_wait=cancelled_wait,
                     retry_next_run=bool(PASTE_ONLY.fullmatch(draft.strip())))


AFTER_ESC_READS = 5      # reads, 2 s apart, for the input box to come back after the limit wait is cancelled
FAILED_RETRY_S = 1800    # a failed move is not retried before this, except one that cancelled a limit wait
UNTRUSTED_HOLD_S = 6 * 3600  # a move refused for an untrusted folder, until an account trusts it (rest_lifted)


def failed_hold_s(e):
    """How long the balancer leaves a session alone after its move failed with MoveError `e`: not every pulse, but a
    session whose limit wait the move cancelled is tried again on the next run (it no longer continues by itself), and
    so is one whose obstacle passes in seconds."""
    return UNTRUSTED_HOLD_S if e.untrusted else 0 if e.cancelled_wait or e.retry_next_run else FAILED_RETRY_S


def rest_lifted(sid, mark, sessions, dirs):
    """Whether the rest a refused move left on session `sid` ends now: a move refused for an untrusted folder rests
    UNTRUSTED_HOLD_S, but only until an account trusts that folder, since the owner decided or OF's trust read changed.
    The folder is the mark's, else, for a mark written before it kept one, the folder the session runs in.
    2026-11-23: a worktree read as untrusted at 23:33Z, the read was fixed at 00:16Z, and the session, stopped on its
    limit from 02:20Z, would have rested on its spent account until 05:33Z."""
    if len(mark) < 3 or mark[2] != "fail" or mark[1] < UNTRUSTED_HOLD_S:
        return False
    folder = mark[3] if len(mark) > 3 and mark[3] else next(
        (x.get("cwd") for xs in sessions.values() for x in xs if x.get("session") == sid), None)
    return bool(folder) and any(trusted_key(d, folder) for d in dirs)


# ------------------------------------------------------------ folder trust
#
# Claude Code asks once per folder whether to trust it (projects[<path>].hasTrustDialogAccepted in the
# config's .claude.json). A resumed session in an untrusted folder sits on that dialog (runners_keeper,
# 2026-11-06). Rule (of_architect, 2026-11-06):
# before a move, check the target; carry the source's trust (the owner's earlier decision) and record it;
# if no config trusts the folder, do not move and ask the owner. Never press the dialog.

def git_top(cwd):
    """The folder's own git top level, found as Claude Code finds it, by names alone and never by running git: the
    nearest folder from it up that holds an entry named .git of any kind. Never the home folder or a folder above it, as
    with GIT_CEILING_DIRECTORIES at the home. None outside a repository. A program outside the sandbox that ran git
    there would take the folder's own configuration, which a session may write (of_server, message 01a20540-997d;
    hand-over 4c70deab, condition 4)."""
    d, home = os.path.realpath(cwd), os.path.realpath(os.path.expanduser("~"))
    while not (d == home or home.startswith(d.rstrip(os.sep) + os.sep)):
        if os.path.lexists(os.path.join(d, ".git")):
            return d
        up = os.path.dirname(d)
        if up == d:
            return None
        d = up
    return None


def _read_plain(path, size=4096):
    """The text of a regular file reached through no link, or None: the folder above it is its real path, and the
    file is opened without following a link and without waiting (a name swapped for a pipe between a check and the
    open would hold a move or a spawn; of_server on PR 573, as of_context's readers open), then checked by fstat."""
    import stat
    try:
        if os.path.realpath(os.path.dirname(path)) != os.path.dirname(path):
            return None
        fd = os.open(path, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0))
    except OSError:
        return None
    try:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            return None
        return os.read(fd, size).decode()
    except (OSError, UnicodeDecodeError):
        return None
    finally:
        os.close(fd)


def worktree_main(top):
    """The main repository of the linked worktree whose top level is `top`, read by names as Claude Code 2.1.330 reads
    a worktree's canonical root, which its folder trust is keyed by: `top/.git` a file `gitdir: <admin>`, the admin
    folder `<common>/worktrees/<name>` by its own `commondir`, and its `gitdir` pointing back to `top/.git`; each file a
    regular one reached through no link. A worktree is read through its main repository only when Claude Code's own
    checks hold, the main repository's own .git naming it back. Trust is read only for the folder a session is started
    or restarted in, which the session never chooses (of_server, message 01a205d4-7bf7). A common dir not named .git
    (a bare repository) gives none: stricter than Claude Code, never looser. Never the home folder or above it. None
    when any check fails."""
    try:
        top = os.path.realpath(top)
        dotgit = os.path.join(top, ".git")
        first = (_read_plain(dotgit) or "").strip()
        if not first.startswith("gitdir:"):
            return None
        admin = os.path.normpath(os.path.join(top, first[7:].strip()))
        if os.path.realpath(admin) != admin:
            return None
        common, back = _read_plain(os.path.join(admin, "commondir")), _read_plain(os.path.join(admin, "gitdir"))
        if common is None or back is None:
            return None
        common = os.path.normpath(os.path.join(admin, common.strip()))
        if os.path.realpath(common) != common or os.path.dirname(admin) != os.path.join(common, "worktrees"):
            return None
        back = os.path.normpath(os.path.join(admin, back.strip()))
        if back != dotgit or os.path.basename(common) != ".git":
            return None
        main, home = os.path.dirname(common), os.path.realpath(os.path.expanduser("~"))
        if main == home or home.startswith(main.rstrip(os.sep) + os.sep) or main == top:
            return None
        return main
    except (OSError, ValueError):
        return None


def trust_candidates(cwd):
    """The keys a folder's trust is read from: the folder, its own git top level, and for a linked worktree its main
    repository, by the checks Claude Code makes before it keys a worktree's trust by it (worktree_main). 2026-11-23:
    without the main repository, every session of a user organization working in a worktree of a trusted repository
    read as untrusted, so no move, resume or rescue would take it, while Claude Code itself starts it there."""
    out = [cwd]
    top = git_top(cwd)
    if top and top not in out:
        out.append(top)
    main = worktree_main(top) if top else None
    if main and main not in out:
        out.append(main)
    return out


def _projects(d):
    try:
        with open(account_file(d)) as fh:
            return json.load(fh).get("projects") or {}
    except Exception:
        return {}


def trusted_key(d, cwd, candidates=None):
    projects = _projects(d)
    for k in candidates if candidates is not None else trust_candidates(cwd):
        if isinstance(projects.get(k), dict) and projects[k].get("hasTrustDialogAccepted"):
            return k
    return None


# Settings that belong to the machine and the owner, not to the claude.ai account. A new account's config dir
# has none of them (2026-11-07, mail@acme.example): its resume stopped at the Bypass Permissions warning, and its
# sessions would have run without the OF hooks (the collector and the guard). As with folder trust, the owner's
# earlier decision on the source account is carried, never pressed in a dialog; existing values are never
# overwritten.
CARRIED_SETTINGS = ("hooks", "skipDangerousModePermissionPrompt", "permissions", "modelSettings", "autoCompactEnabled",
                    "autoCompactWindow", "cleanupPeriodDays", "language")


def ensure_settings(src, dst, dry_run=False):
    """Carry the CARRIED_SETTINGS keys the target's settings.json lacks; returns the keys carried."""
    def load(d):
        try:
            with open(os.path.join(d, "settings.json")) as fh:
                return json.load(fh)
        except FileNotFoundError:
            return {}
    a, b = load(src), load(dst)
    keys = [k for k in CARRIED_SETTINGS if k in a and k not in b]
    if keys and not dry_run:
        b.update({k: a[k] for k in keys})
        path = os.path.join(dst, "settings.json")
        tmp = f"{path}.{os.getpid()}.tmp"
        with open(os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w") as fh:
            json.dump(b, fh, indent=2)
        os.replace(tmp, path)
    return keys


# Agent sessions run in Bypass Permissions mode (the owner's choice: they start with --dangerously-skip-permissions).
# On 2026-11-07 warehouse_keeper was resumed onto the new mail@acme.example account, whose settings then lacked
# skipDangerousModePermissionPrompt, and ran a day in auto mode, Claude Code's default since 2.1.x, with the flag
# still on its command line; the exact path was not reconstructed. Founder, 2026-11-08: agent sessions start and
# stay in bypass. So every start checks the footer, and every balance run turns such a pane back.
MODE_FOOTER = _re.compile(r"(?:⏵⏵|⏸)\s*(bypass permissions|auto mode|accept edits|plan mode|don't ask)\s+on")
MODE_NAMES = {"bypass permissions": "bypass", "auto mode": "auto", "accept edits": "accept", "plan mode": "plan",
              "don't ask": "dontask"}
BYPASS_FLAG = "--dangerously-skip-permissions"


def perm_mode(lines):
    """The permission mode in Claude Code's footer: bypass, auto, accept, plan, dontask; 'default' when the input
    box is drawn with no mode line; None when the screen shows neither (a dialog, a shell)."""
    plain = [ANSI.sub("", x) for x in lines]
    for x in reversed(plain[-12:]):
        m = MODE_FOOTER.search(x)
        if m:
            return MODE_NAMES[m.group(1)]
    return "default" if input_draft(lines) is not None else None


def ensure_bypass(read, key, log=print, presses=6, pause=1.2, sleep=time.sleep):
    """Turn a session started with --dangerously-skip-permissions back to bypass: shift+tab cycles the modes, one
    press at a time, the footer re-read after each. Only with the input box drawn and empty (no dialog, no draft).
    Returns the mode it ends in ('bypass' on success), or None when the screen shows no mode."""
    lines = read()
    mode = perm_mode(lines)
    if mode in (None, "bypass"):
        return mode
    for _ in range(presses):
        draft = input_draft(lines)
        if draft is None or draft:
            log(f"  permission mode {mode}: not switched ({'a dialog is open' if draft is None else 'a draft'})")
            return mode
        key("shift+tab")
        sleep(pause)
        lines = read()
        was, mode = mode, perm_mode(lines)
        if mode == "bypass":
            return mode
        if mode is None or mode == was:  # the press showed nothing: stop rather than cycle blind
            log(f"  permission mode: shift+tab left it at {mode}; stopped")
            return mode
    log(f"  permission mode still {mode} after {presses} presses of shift+tab")
    return mode


def ran_in_bypass(transcript):
    """The session ran in Bypass Permissions mode at any point (its transcript records the mode per prompt)."""
    try:
        with open(transcript, "rb") as fh:
            return any(b'"bypassPermissions"' in ln for ln in fh)
    except OSError:
        return False


def check_bypass_after_start(pane, log=print, wait=20, step=2, herdr=None, sleep=time.sleep, clock=time.time):
    """After a start with --dangerously-skip-permissions: the footer must say bypass; turn it back if not. Never
    fails the start: an error is logged, and the next balance run heals the pane. `herdr` as in _herdr; `sleep` and
    `clock` for tests (a wall-clock wait made one timing-flaky under load: of_release, 2026-11-17)."""
    herdr = herdr or _herdr

    def read():
        r = herdr("pane", "read", pane, "--source", "visible", "--lines", "40", "--format", "ansi")
        text = ((r or {}).get("read") or {}).get("text") if isinstance(r, dict) else r
        return (text or "").splitlines()
    try:
        end = clock() + wait
        while True:
            mode = perm_mode(read())
            # "default" is also an input box drawn before its footer's mode line: wait for a named mode, never press
            # on it (2026-11-14: shift+tab on such a read cycled a resumed session out of bypass into auto)
            if mode not in (None, "default") or clock() >= end:
                break
            sleep(step)
        if mode in (None, "bypass", "default"):
            return mode
        after = ensure_bypass(read, lambda k: herdr("pane", "send-keys", pane, k), log=log, sleep=sleep)
        log(f"  permission mode after start: {mode} -> {after}")
        return after
    except Exception as e:
        log(f"  permission mode after start: not checked ({e})")
        return None


MOVE_BACKUP_KEEP_H = 6  # a move gone wrong shows in minutes; 24 h held 2.2 GB on 2026-11-14 at 17 GiB free


def prune_move_backups(live_names, now=None, root=None, keep_h=MOVE_BACKUP_KEEP_H, log=print, dry_run=False):
    """Delete the `backup/` of a move work dir once the move is MOVE_BACKUP_KEEP_H old and its position runs live.
    The backup holds the target's older copy of the session's files, saved before the copy; it is only needed to
    undo a move gone wrong. note.md, conflicts/ and registry.diff stay (kilobytes). of_platform, 2026-11-09: 193 dirs
    held 7.2 GB in two days, storefront_operator's three moves 0.8 GB each, with the Mac's disk at 60 GiB free.
    Returns [(dir, bytes freed)]."""
    import shutil
    now = now or time.time()
    root = root or os.path.join(STATE_DIR, "capacity", "moves")
    out = []
    for name in sorted(os.listdir(root)) if os.path.isdir(root) else []:
        m = _re.match(r"^(?P<pos>.+)-(?P<ts>\d{8}T\d{6}Z)(?:-resume)?$", name)
        b = os.path.join(root, name, "backup")
        if not m or not os.path.isdir(b) or m.group("pos") not in live_names:
            continue
        ts = calendar.timegm(time.strptime(m.group("ts"), "%Y%m%dT%H%M%SZ"))
        if now - ts < keep_h * 3600:
            continue
        size = sum(os.path.getsize(os.path.join(dp, f)) for dp, _, fs in os.walk(b) for f in fs
                   if not os.path.islink(os.path.join(dp, f)))
        if not dry_run:
            shutil.rmtree(b, ignore_errors=True)
        out.append((name, size))
    if out:
        log(f"move backups: {'would free' if dry_run else 'freed'} {sum(x[1] for x in out) / 1e9:.1f} GB "
            f"in {len(out)} dir(s) older than {keep_h} h")
    return out


def heal_permission_modes(log=print, dirs=None, dry_run=False):
    """Every idle Claude Code pane whose process was started with --dangerously-skip-permissions but shows another
    mode is turned back to bypass. Runs with each balance. Returns [(pane, session, before, after)]."""
    dirs = dirs or config_dirs()
    pid_of = {s["session"]: s["pid"] for d in dirs for s in live_sessions(d)}
    out = []
    try:
        panes = _herdr("pane", "list")["panes"]
    except Exception as e:
        log(f"permission modes: herdr pane list failed: {e}")
        return out
    for p in panes:
        sid = (p.get("agent_session") or {}).get("value")
        if p.get("agent") != "claude" or not sid or p.get("agent_status") not in ("idle", "done"):
            continue
        if sid not in pid_of or BYPASS_FLAG not in proc_args(pid_of[sid]):
            continue
        pane = p["pane_id"]
        before = perm_mode(_pane_lines(pane))
        if before in (None, "bypass", "default"):  # only a mode the footer names; "default" may be an undrawn footer
            continue
        label = (p.get("label") or "").strip("■ ") or sid[:8]
        if dry_run:
            log(f"permission mode: {label} ({pane}) is in {before} mode; would switch to bypass")
            out.append((pane, sid, before, None))
            continue
        after = ensure_bypass(lambda: _pane_lines(pane), lambda k: _herdr("pane", "send-keys", pane, k), log=log)
        log(f"permission mode: {label} ({pane}) {before} -> {after}")
        of_events.emit("permission_mode_restored", {"pane": pane, "session": sid, "before": before, "after": after},
                       session=sid)
        out.append((pane, sid, before, after))
    return out


def has_herdr_hook(d):
    try:
        with open(os.path.join(os.path.expanduser(d), "settings.json")) as fh:
            return "herdr-agent-state" in json.dumps((json.load(fh).get("hooks") or {}).get("SessionStart") or [])
    except Exception:
        return False


def ensure_herdr_integration(d, run=subprocess.run, dry_run=False):
    """herdr learns which session runs in a pane from its SessionStart hook, installed per config dir. Without it a
    moved session is unbound in herdr: no name, no relay delivery, `of inbox` 403 (2026-11-08: seven sessions moved
    to ~/.claude-d, whose settings had hooks but not herdr's). Returns True if it installed it."""
    if has_herdr_hook(d):
        return False
    if not dry_run:
        env = {k: v for k, v in os.environ.items() if k != "CLAUDE_CONFIG_DIR"}
        if not is_default(d):
            env["CLAUDE_CONFIG_DIR"] = os.path.expanduser(d)
        out = run(["herdr", "integration", "install", "claude"], env=env, capture_output=True, text=True, timeout=60)
        if out.returncode != 0:
            raise MoveError(f"herdr integration install claude for {short(d)}: {(out.stderr or '').strip()[:200]}")
    return True


def ensure_trust(src, dst, cwd, dry_run=False):
    """('trusted', key) when the target already trusts the folder; ('carried', key) when the source's trust
    was copied to the target (the owner's earlier decision); raises MoveError(untrusted=cwd) otherwise."""
    cands = trust_candidates(cwd)
    k = trusted_key(dst, cwd, cands)
    if k:
        return "trusted", k
    k = trusted_key(src, cwd, cands) or trusted_key(os.path.expanduser("~/.claude"), cwd, cands)
    if not k:
        raise MoveError(f"folder {cwd} is trusted in no config; the owner decides (the tool never presses the "
                        f"trust dialog)", untrusted=cwd)
    if not dry_run:
        path = account_file(dst)
        with open(path) as fh:
            conf = json.load(fh)
        entry = (conf.setdefault("projects", {})).setdefault(k, {})
        entry["hasTrustDialogAccepted"] = True
        tmp = f"{path}.of-capacity.{os.getpid()}.tmp"
        with open(os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w") as fh:
            json.dump(conf, fh, indent=2)
        os.replace(tmp, path)
        time.sleep(1)
        if trusted_key(dst, cwd, [k]) != k:
            raise MoveError(f"could not carry the trust of {k} into {short(path)} (the file was rewritten)")
    return "carried", k


def _herdr(*args, timeout=30):
    out = subprocess.run([os.environ.get("OF_HERDR", "herdr"), *args], capture_output=True, text=True, timeout=timeout)
    if out.returncode != 0:
        raise MoveError(f"herdr {' '.join(args[:3])}: {(out.stderr or out.stdout).strip()[:300]}")
    try:
        return json.loads(out.stdout).get("result")
    except ValueError:
        return out.stdout


CLEAR_INPUT = "\x03"  # Ctrl-C as a raw byte: drops the whole input, continuation lines included; send-keys "ctrl+c"
# would arrive as a kitty sequence zsh types out (its "ctrl+u" typed "7;5u")


def _run_in_pane(pane, cmd, herdr=None):
    """Run `cmd` at the pane's shell prompt, its input emptied first (Ctrl-C).

    2026-11-12: the shell left behind by a session the founder closed by accident held a recalled history line (an
    older resume of another position's session). `herdr pane run` appended the resume to it, so that other session
    started a second copy in this pane, on another account, and the intended resume was chained behind it with
    `&&`. Nothing typed before the command may survive: Ctrl-C, not Ctrl-U, which empties only the current line and
    leaves a multi-line entry or a continuation prompt (of_review on PR 101)."""
    herdr = herdr or _herdr
    herdr("pane", "send-text", pane, CLEAR_INPUT)
    time.sleep(0.3)
    return herdr("pane", "run", pane, cmd)


def _agent_by_session(sid):
    for a in _herdr("agent", "list")["agents"]:
        if ((a.get("agent_session") or {}).get("value")) == sid:
            return a
    return None


def rename_agent(pane, name, sid, timeout=60, step=2):
    """herdr reports a resumed process as a new agent in its pane, without the name `of apply` gave the old
    one (platform_owner lost its name on 2026-11-06). Wait until herdr shows the session in the pane, then
    name it. Returns "named", "kept" (already named) or "unseen" (herdr never showed it; `of apply` may)."""
    def seen():
        return next((a for a in _herdr("agent", "list")["agents"] if a.get("pane_id") == pane
                     and (a.get("agent_session") or {}).get("value") == sid), None)
    a = _wait(seen, timeout, step=step)
    if not a:
        return "unseen"
    if a.get("name") == name:
        return "kept"
    _herdr("agent", "rename", pane, name)
    return "named"


def _pane_lines(pane, n=40):
    r = _herdr("pane", "read", pane, "--source", "visible", "--lines", str(n), "--format", "ansi")
    text = r.get("read", {}).get("text") if isinstance(r, dict) else r
    if isinstance(r, dict) and text is None:
        text = json.dumps(r)
        for k in ("text", "content", "output"):
            if isinstance(r.get(k), str):
                text = r[k]
    return (text or "").splitlines()


def last_effort(sid, model, conn=None):
    """The effort session `sid` last ran at on `model`, from its newest recorded start (of.holder_changed), or None.
    A closed session has no process to read it from, and the account's own setting may be another: on 2026-11-23 a
    session its organization ran at high would have resumed at the account's xhigh."""
    try:
        if conn is None:
            import of_store
            conn = of_store.connect()
        for (payload,) in conn.execute("SELECT payload FROM event WHERE name='of.holder_changed' AND session_id=? "
                                       "ORDER BY rowid DESC LIMIT 50", (sid,)):
            d = json.loads(payload or "{}")
            if d.get("effort") and d.get("model") in (None, model):
                return d["effort"]
    except Exception:  # noqa: BLE001  the account's setting stands in
        return None
    return None


def _continuation(sid):
    try:
        import of_store
        row = of_store.connect().execute("SELECT payload FROM event WHERE name='of.continuation' AND session_id=? "
                                         "ORDER BY ts DESC LIMIT 1", (sid,)).fetchone()
        return json.loads(row[0]) if row and row[0] else {}
    except Exception:
        return {}


def _wait(cond, timeout, step=0.5):
    end = time.time() + timeout
    while time.time() < end:
        v = cond()
        if v:
            return v
        time.sleep(step)
    return cond()


def _inject(sid, text, reason, log=None):
    import hashlib
    digest = hashlib.sha256(text.strip().encode()).hexdigest()
    of_events.emit("injected_prompt", {"injector": "of_capacity", "target_session": sid, "text_sha256": digest,
                                       "reason": reason}, position=actor())
    # as the other state files are written: a regular file of this user's, no link (of_events.append_own; of_server,
    # hand-over 58681935). The declaration is the event above; this file is the hook's cache of it, so one that cannot
    # be written is said and the move goes on: the listener's check of prompt origins reads the event within 15 minutes
    # (of_hook.correct_prompt_origins; of_server on PR 566)
    path = os.path.join(STATE_DIR, "injections.jsonl")
    try:
        of_events.append_own(path, json.dumps(
            {"ts": time.time(), "session": sid, "sha256": digest, "injector": "of_capacity"}) + "\n")
    except OSError as e:
        (log or _say)(f"  session {sid[:8]}: {path} was not written ({e}); its declaration is in the event store")


_SAID = set()


def _say(text):
    print(text, file=sys.stderr)


def _say_once(key, text):
    """A refused state file said once per process, never once per run (of_server on PR 566)."""
    if key not in _SAID:
        _SAID.add(key)
        _say(text)


EXIT_DIALOG = "Background work is running"
EXIT_STOP = "Exit and stop tasks"
WORKTREE_DIALOG = "Exiting worktree session"  # a session inside a git worktree (EnterWorktree) asks on /exit
WORKTREE_KEEP = "Keep worktree"                # "Keep worktree" or "Keep worktree and tmux session": nothing is lost
DIALOG_FOOTER = "Esc to cancel"
OPTION = _re.compile(r"^\s*❯\s*(\d+)\.\s*(.*)$")


def _dialog_cursor(lines, title):
    """The cursor's option in the dialog whose title is TITLE, its wrapped continuation lines joined (2026-11-20: a
    keeper's narrow pane wrapped "Exit and stop tasks", the move read the cursor as on '' and gave up), or None."""
    plain = [ANSI.sub("", x) for x in lines]
    at = next((i for i, x in enumerate(plain) if title in x), None)
    if at is None:
        return None
    j = next((i for i in range(at, len(plain)) if OPTION.match(plain[i])), None)
    if j is None:
        return ""
    text = OPTION.match(plain[j]).group(2).strip()
    for x in plain[j + 1:]:
        x = x.strip()
        if not x or _re.match(r"(?:❯\s*)?\d+\.", x) or "Enter to confirm" in x or DIALOG_FOOTER in x:
            break
        text = f"{text} {x}" if text else x
    return text


def _exit_dialog(lines):
    """The cursor's option in Claude Code's exit dialog ("Background work is running"), or None if it is not open."""
    return _dialog_cursor(lines, EXIT_DIALOG)


def _worktree_dialog(lines):
    """The cursor's option in Claude Code's "Exiting worktree session" dialog (keep or remove the worktree), or None."""
    return _dialog_cursor(lines, WORKTREE_DIALOG)


def _a_dialog(lines):
    """A dialog that would swallow typed text: the two above, or any other whose last lines say "Esc to cancel"."""
    if _exit_dialog(lines) is not None or _worktree_dialog(lines) is not None:
        return True
    tail = [x for x in (ANSI.sub("", y).strip() for y in lines) if x][-4:]
    return any(DIALOG_FOOTER in x for x in tail)


def set_drafts_aside(config_dir, sid, work):
    """Move the session's queued feedback drafts (Claude Code's SendFeedback tool, `<config>/feedback/drafts/*.json`
    with this `source_session_id`) into the move's work dir, before /exit. Returns the files moved.

    2026-11-14, a user organization's production keeper: with one draft queued, /exit first opened the drafts' review,
    which this did not read; the move gave up, and two Esc presses by a person cancelled the exit. Claude Code reads
    the drafts from disk when it exits: with the file set aside, the same session's next /exit went straight to the
    scheduled tasks' dialog and the move finished. Nothing is deleted, and the drafts are never sent (OF writes
    nothing to Anthropic); `feedbackDrafts: "off"` in a session's settings keeps new ones from being queued."""
    src = os.path.join(config_dir, "feedback", "drafts")
    out = []
    for f in sorted(os.listdir(src)) if os.path.isdir(src) else []:
        path = os.path.join(src, f)
        try:
            with open(path) as fh:
                mine = json.load(fh).get("source_session_id") == sid
        except (OSError, ValueError, AttributeError):
            continue
        if mine:
            dest = os.path.join(work, "feedback-drafts")
            os.makedirs(dest, mode=0o700, exist_ok=True)
            os.replace(path, os.path.join(dest, f))
            out.append(f)
    return out


def exit_session(pid, type_exit, read, key, allow_shells=False, wait=50, settle=8, step=1, log=print):
    """Type /exit and see it through by the screen; return once the process has exited.

    aws_keeper, 2026-11-07: a blind Enter 20 s after /exit missed the "Background work is running" dialog. The
    move failed and left the dialog open for 2.5 hours; two messages typed into it were lost, and someone finally
    picked "Move to background and exit" there. Now: answer the dialog only once it is on screen, and only with
    "Exit and stop tasks" (the cursor is checked; "Move to background" is never picked). A /exit still in the
    input box is submitted once. Without `allow_shells`, the dialog is cancelled. On any failure the dialog is
    closed with Esc ("Esc to cancel"), so the session stays as it was; `stuck` says when that did not work.

    2026-11-12, a user organization's session: inside a git worktree, a session answers /exit with "Exiting worktree session"
    (keep or remove it), which this did not read. The move gave up after 50 s and reported the dialog closed while
    it stayed open; two relay messages went into it and were lost, and the second one's Enter exited the session
    37 minutes later. Now that dialog is answered with "Keep worktree" (its default: the worktree, its branch and
    files stay, and the resume starts in it), and a failure counts any dialog still on screen as open."""
    def press(k):  # a key the pane rejects ends the attempt, never the restore below
        try:
            key(k)
            return True
        except Exception as e:  # noqa: BLE001
            log(f"  key {k}: {e}")
            return False
    type_exit()
    end, enters, ups, submitted, why = time.time() + wait, 0, 0, False, "did not exit"
    kept = 0
    while time.time() < end and _alive(pid):
        lines = read()
        wt = _worktree_dialog(lines)
        if wt is not None:  # keep the worktree: nothing is lost, with or without allow_shells
            if wt.startswith(WORKTREE_KEEP):
                if kept >= 2:
                    why = "the worktree exit dialog ignored Enter twice"
                    break
                if not press("Enter"):
                    why = "the pane rejected Enter"
                    break
                kept += 1
                _wait(lambda: not _alive(pid), settle, step=step)
                continue
            if ups >= 4:
                why = f"could not bring the cursor to {WORKTREE_KEEP!r} (it is on {wt!r})"
                break
            if not press("Up"):
                why = "the pane rejected Up"
                break
            ups += 1
            time.sleep(0.3)
            continue
        cur = _exit_dialog(lines)
        if cur is not None:
            if not allow_shells:
                why = "exiting would stop its background work or scheduled tasks; rerun with --allow-shells"
                break
            if cur.startswith(EXIT_STOP):
                if enters >= 2:
                    why = "the exit dialog ignored Enter twice"
                    break
                if not press("Enter"):
                    why = "the pane rejected Enter"
                    break
                enters += 1
                _wait(lambda: not _alive(pid), settle, step=step)
                continue
            if ups >= 4:
                why = f"could not bring the cursor to {EXIT_STOP!r} (it is on {cur!r})"
                break
            if not press("Up"):
                why = "the pane rejected Up"
                break
            ups += 1
            time.sleep(0.3)
            continue
        if not submitted and input_draft(lines) == "/exit":
            press("Enter")  # the /exit is still in the input box: submit it, once
            submitted = True
        time.sleep(step)
    if not _alive(pid):
        return
    for pause in (0, 2, 5, 10):  # a closed dialog can come back (2026-11-07: accounting_keeper's, open for 21 hours)
        time.sleep(pause * step)
        if _a_dialog(read()):
            press("Esc")
            _wait(lambda: not _a_dialog(read()), settle, step=step)
    if not _alive(pid):  # Esc on the worktree dialog means "keep" and exits: the move goes on
        return
    left = _a_dialog(read())
    log(f"  exit failed ({why}); the dialog is {'STILL OPEN' if left else 'closed, the session stays'}")
    raise MoveError(f"pid {pid}: {why}; " + ("the exit dialog is still open in its pane: look at it now"
                                             if left else "closed the exit dialog, the session stays as it was"),
                    stuck=left or None)


START_WAIT_S = int(os.environ.get("OF_CAPACITY_START_WAIT_S") or 300)  # the lab sets a few seconds; stay under
# the hook's 10-minute window (of_hook INJECT_SESSION_S)


def start_session(sid, name, cwd, target, prompt, run, read, key, reason, log=print, wait=START_WAIT_S, step=2):
    """Declare the first prompt (`_inject`), start the session with it (`run`) and wait until it is live.

    The hook takes a declaration for up to 10 minutes before the prompt (of_hook INJECT_SESSION_S). A start held
    longer lets the note in later as the owner's words: the folder trust dialog held platform_owner's resume
    from 09:27Z to 12:30Z on 2026-11-06. So when the session is not up in time and the trust dialog holds it,
    close the dialog with "No, exit" (grants nothing; the process exits and the note is never typed) and fail.
    With no dialog on screen the start may only be slow: declare once more, which covers ten more minutes."""
    _inject(sid, prompt, reason, log)
    t0 = time.time()
    time.sleep(1)
    run()
    new = _wait(lambda: next((x for x in live_sessions(target) if x["session"] == sid), None), wait, step=step)
    if not new:
        new = next((x for x in live_sessions(target) if x.get("name") == name and x.get("cwd") == cwd
                    and os.path.getmtime(x["file"]) >= t0), None)
    if new:
        return new
    screen = [ANSI.sub("", x) for x in read()]
    if any(BYPASS_DIALOG.search(x) for x in screen):
        key("Esc")
        raise MoveError(f"{name}: the start stopped at the Bypass Permissions warning on {short(target)}; closed it with "
                        f"\"No, exit\" (grants nothing), so the note was never typed. The account lacks the owner's "
                        f"skipDangerousModePermissionPrompt (a move carries it from the source now); then "
                        f"`of capacity resume {name} --session {sid} --to {short(target)} --pane <pane>`")
    if any(TRUST_DIALOG.search(x) for x in screen):
        key("Esc")
        raise MoveError(f"{name}: the start stopped at the folder trust dialog for {cwd}; closed it with \"No, exit\" "
                        f"(grants nothing), so the note was never typed. The owner decides the trust (of ask); then "
                        f"`of capacity resume {name} --session {sid} --to {short(target)} --pane <pane>`", untrusted=cwd)
    _inject(sid, prompt, reason + " (start still pending)", log)
    raise MoveError(f"{name}: no session came up on {short(target)} after {wait}s; read the pane. Its note is declared "
                    f"for ten more minutes; if it starts later than that, the hook records the note as the owner's")


def _zellij(session, *args, timeout=20):
    out = subprocess.run(["zellij", "--session", session, "action", *args], capture_output=True, text=True,
                         timeout=timeout)
    if out.returncode != 0:
        raise MoveError(f"zellij {' '.join(args[:2])}: {(out.stderr or out.stdout).strip()[:300]}")
    return out.stdout


def hold_after_move(session, now=None):
    """Any move holds the session on its new account for the cooldown, as the balancer's own moves do, so fill and
    relief do not undo a deliberate one (2026-11-11: of_docs was moved by hand to the account that can read a shared
    artifact, and fill prefers the account whose capacity expires first). Rescue still moves it if it stops."""
    try:
        c = load_cache()
        c.setdefault("_balanced", {})[session] = [now or time.time(), float(load_policy().get("cooldown_h", 2)) * 3600]
        save_cache(c)
    except Exception:
        pass


MIN_PANE_ROWS = 12  # fewer, and Claude Code's limit dialog or its input box does not fit on the pane's screen


def _give_room(pane, log=print):
    """Zoom herdr pane `pane` when it has fewer than MIN_PANE_ROWS rows, so a move can read its dialogs and its input
    box; return the undo, which turns the zoom off, or gives it back to the pane its tab had zoomed. 2026-11-23: on the
    agent host nine panes shared one tab, halved split by split, and of_tools, two rows high, stood on its limit while
    its rescue failed run after run with "no input box visible"."""
    try:
        lay = _herdr("pane", "layout", "--pane", pane)
        lay = (lay.get("layout") or lay) if isinstance(lay, dict) else {}
        rect = next(((x.get("rect") or {}) for x in lay.get("panes") or [] if x.get("pane_id") == pane), {})
        if lay.get("zoomed") and lay.get("focused_pane_id") not in (None, pane):
            rows = 0  # another pane fills the tab: this one is hidden
        elif rect.get("height"):
            # the layout's height, less the pane's label row: herdr's viewport_rows lags a pane moved to another tab
            # (of_herdr, message 01a207a2-34cd: 2 rows still read after the pane had the whole tab)
            rows = rect["height"] - 1
        else:
            got = _herdr("pane", "get", pane)
            rows = (((got.get("pane") or got).get("scroll") or {}).get("viewport_rows")) if isinstance(got, dict) \
                else None
        if rows is None or rows >= MIN_PANE_ROWS:
            return lambda: None
        before = lay.get("focused_pane_id") if lay.get("zoomed") else None
        _herdr("pane", "zoom", pane, "--on")
        time.sleep(1)
        log(f"  {pane} shows {rows} rows: zoomed for the move")
    except Exception as e:  # noqa: BLE001  the move reads the pane as it is, and says so if it cannot
        log(f"  {pane}: not zoomed ({e})")
        return lambda: None

    def undo():
        try:
            if before and before != pane:
                _herdr("pane", "zoom", before, "--on")
            elif not before:
                _herdr("pane", "zoom", pane, "--off")
        except Exception as e:  # noqa: BLE001
            log(f"  {pane}: zoom not turned back ({e})")
    return undo


def move(*args, **kwargs):
    """_move, with any pane it zoomed to read (_give_room) given back however the move ends."""
    room = []
    try:
        return _move(*args, _room=room, **kwargs)
    finally:
        for undo in room:
            undo()


def _check_pane_session(name, sid, sessions, exited=False):
    followed = continuation(sessions, sid)
    if followed:
        successor, evidence, resolved = followed
        if not resolved:
            prefix = "the old pane has exited. " if exited else ""
            raise MoveError(f"{name}: {prefix}the continuation of session {sid[:8]} is unresolved at {successor} "
                            f"({'; '.join(evidence)})")
        detail = f"session {sid[:8]} continued in {successor} ({'; '.join(evidence)})"
    elif any(s.get("kind") == "bg" and s["session"] == sid for xs in sessions.values() for s in xs):
        successor = sid
        detail = f"session {sid[:8]} runs in the background daemon (kind bg), outside the pane"
    else:
        return
    if exited:
        raise MoveError(f"{name}: the old pane has exited and the conversation goes on in {successor}. "
                        "Nothing was lost and nothing is to be resumed.")
    raise MoveError(f"{name}: {detail}")


def _move(p, target, dry_run=False, allow_shells=False, log=print, of_bin=None, registry_file=None, place=None,
          extra_note=None, in_place=False, assume_empty_input=False, model=None, why=None, allow_unsigned=False,
          ask=None, restart=False, positions=None, cwd=None, _room=None):
    """Move one position's live session to the config dir `target`. Raises MoveError before anything
    irreversible when a precondition fails; the old session then keeps running untouched.
    The session may run in a herdr pane (it resumes in the same pane) or in a Zellij pane (it resumes
    in a new herdr pane in `place` = (workspace label, tab label); the Zellij pane is left at its shell).
    `model` restarts it on another model (on the same account when `target` is None); `why` goes into its note.
    `restart` allows a restart on its own account and model, so the session starts with what a start gives it now
    (2026-11-12: two keepers moved with a partial tool profile got their tools back this way).
    An account where one of the position's account-bound tools is not signed in stops the move and files the
    founder's task for that account (docs/tools.md §5); `allow_unsigned` (a rescue) moves anyway, says so in the
    note and files the task. `ask`: the balancer's, else `of ask`. `positions`: every listed position, for the
    note's route to the capacity position (report_route)."""
    name, sid = p["name"], ((p.get("holder") or {}).get("session") or "").strip()
    if not sid:
        raise MoveError(f"{name}: no holder.session in the registry")
    if not target and not model and not restart:
        raise MoveError(f"{name}: give a target config dir, a model, or both")
    sessions = {d: live_sessions(d) for d in config_dirs()}
    _check_pane_session(name, sid, sessions)
    src = dir_of_position(p, sessions)
    if src is None:
        raise MoveError(f"{name}: session {sid[:8]} is not live in any config dir")
    target = os.path.abspath(os.path.expanduser(target)) if target else src
    if not os.path.isdir(target) or account_of(target) is None:
        raise MoveError(f"{short(target)}: not a config dir with an account")
    unsigned = missing_signins(name, target) if target != src else []
    # an entry missing because of a label (a labelled entry where the sign-in carries no such label, or a plain one
    # where it carries one) is not fixed by signing in: capacity.yaml `signins:` decides, so no task for the founder
    to_sign = [(i, e) for i, e in unsigned if not e.get("signin") and label_beside(e, target) is None]
    if unsigned:
        names = ", ".join(i for i, _ in unsigned)
        if not allow_unsigned:
            if not dry_run and to_sign:
                file_signin_task(target, to_sign, name, ask=ask, of_bin=of_bin, log=log)
            raise MoveError(f"{name}: not signed in on {short(target)}: {names} (docs/tools.md §5)"
                            + ("" if dry_run or not to_sign else "; the founder has the task"))
        log(f"  not signed in on {short(target)}: {names}; moving anyway (a rescue)")
        extra_note = (f"Your tool(s) {names} are not signed in on {account_of(target) or short(target)}, so they are "
                      f"missing in this session" + ("; the founder has the task to sign in" if to_sign else "") +
                      f". If work waits on them, tell "
                      f"{report_route(p, positions)}." + ("\n\n" + extra_note if extra_note else ""))
        if not dry_run and to_sign:
            file_signin_task(target, to_sign, name, ask=ask, of_bin=of_bin, moved=True, log=log)
    ctx_model = last_model(find_transcript(src, sid))
    switch = bool(model) and model != ctx_model  # the model changes: a restart on the same account is the point
    s = next(x for x in sessions[src] if x["session"] == sid)
    cont = _continuation(sid)
    if s["status"] == "busy":
        raise MoveError(f"{name}: busy (a turn or subagents running); move it between turns")
    if s["status"] not in ("idle", "shell", "waiting"):
        raise MoveError(f"{name}: session status {s['status']!r}")
    if s["status"] == "shell" and not allow_shells:
        tasks = [t.get("description") for t in cont.get("background_tasks") or [] if t.get("status") == "running"]
        raise MoveError(f"{name}: background shells are running ({'; '.join(map(str, tasks)) or 'see the pane'}); "
                        "exiting stops them. Agree with the holder, then pass --allow-shells")
    started = started_folder(find_transcript(src, sid), s["cwd"], p)
    if not started:
        raise MoveError(f"{name}: session {sid[:8]} has no start folder it did not choose: neither the registry nor its "
                        f"transcript names one outside the folders sessions write")
    run_cwd = resume_folder(name, started, src, target, cwd, log=log, p=p)
    ready_position_folder(name, run_cwd, p.get("_org"), log, dry_run=dry_run)
    if run_cwd != s["cwd"]:
        why = ("your position's start folder" if run_cwd != started else "the folder this session started in: a "
               "session resumes there, never in a folder it moved to; enter your worktree again if you worked in one")
        extra_note = (f"Your working folder changed from {s['cwd']} to {run_cwd} ({why}). "
                      f"Relative paths, git and the folder's agent rules now refer to the new folder; files you "
                      f"left in the old one are still there." + ("\n\n" + extra_note if extra_note else ""))
    env, args = proc_env(s["pid"]), proc_args(s["pid"])
    a = _agent_by_session(sid)
    if a:
        runtime, pane = "herdr", a["pane_id"]
        if src == target and not switch and not restart:
            raise MoveError(f"{name}: already on {short(target)} in herdr pane {pane}"
                            + (f", on {ctx_model}" if model else ""))
        if not dry_run and _room is not None:  # a pane too small to show the dialogs is zoomed for the move
            _room.append(_give_room(pane, log))
        lines = _pane_lines(pane)
        if a.get("agent_status") not in ("idle", "done") and not limit_cursor(lines) and _exit_dialog(lines) is None:
            # a session stopped on its account's limit is "blocked" in herdr: that is the case a move is for
            raise MoveError(f"{name}: herdr says {a.get('agent_status')} in {pane}")
    elif env.get("ZELLIJ_PANE_ID") and env.get("ZELLIJ_SESSION_NAME"):
        runtime, zs, zp = "zellij", env["ZELLIJ_SESSION_NAME"], env["ZELLIJ_PANE_ID"]
        pane = f"zellij {zs}:{zp}"
        if in_place:
            place = None
        elif not place:
            raise MoveError(f"{name}: runs in {pane}; give the herdr workspace and tab to resume in (--into W/T)")
        lines = _zellij(zs, "dump-screen", "--pane-id", zp, "--ansi").splitlines()[-60:]
    else:
        raise MoveError(f"{name}: neither a herdr pane nor a Zellij pane holds session {sid[:8]} (pid {s['pid']})")
    transcript = find_transcript(src, sid)
    question = pending_question(transcript)
    if question and any("Esc to cancel" in ANSI.sub("", x) and "Enter to select" in ANSI.sub("", x) for x in lines):
        log(f"  open question to the founder ({question[1]}): carried into the hand-over note")
        if not dry_run:  # Esc closes the dialog; the turn may then hit the old account's limit dialog
            if runtime == "herdr":
                _herdr("pane", "send-keys", pane, "esc")
            else:
                _zellij(zs, "send-keys", "--pane-id", zp, "Esc")
            time.sleep(6)
            lines = _pane_lines(pane) if runtime == "herdr" else \
                _zellij(zs, "dump-screen", "--pane-id", zp, "--ansi").splitlines()[-60:]
    if question:
        extra_note = question_note(*question) + ("\n\n" + extra_note if extra_note else "")
    running = background_processes(s["pid"])
    if running:
        log(f"  background processes that the exit stops: {len(running)}")
    if runtime == "herdr" and _exit_dialog(lines) is not None and not dry_run:
        # an exit dialog left open (by anyone): Esc means "Stay", always safe, then the move goes on. It can open
        # again at once, and the input box takes a moment to come back: read until it shows, Esc again while the
        # dialog does (2026-11-13: a keeper's came back and the move refused "no input box visible")
        for _ in range(AFTER_ESC_READS):
            if _exit_dialog(lines) is not None:
                _herdr("pane", "send-keys", pane, "esc")
            time.sleep(2)
            lines = _pane_lines(pane)
            if _exit_dialog(lines) is None and input_draft(lines) is not None:
                break
    if has_limit_dialog(lines) and not dry_run:
        # the old account's limit dialog: Enter only on "Stop and wait" (never usage credits, never "wait here"), read
        # again right before the key (of_server on PR 318)
        lines = _pane_lines(pane) if runtime == "herdr" else \
            _zellij(zs, "dump-screen", "--pane-id", zp, "--ansi").splitlines()[-60:]
        if not limit_cursor(lines):
            raise MoveError(f"{name}: the limit dialog's cursor is not on {LIMIT_DIALOG!r} in {pane}; left as it is")
        if runtime == "herdr":
            _herdr("pane", "send-keys", pane, "enter")
            time.sleep(2)
            lines = _pane_lines(pane)
        else:
            _zellij(zs, "send-keys", "--pane-id", zp, "Enter")
            time.sleep(2)
            lines = _zellij(zs, "dump-screen", "--pane-id", zp, "--ansi").splitlines()[-60:]
    cancelled_wait = False
    if any(AUTO_CONTINUE.search(ANSI.sub("", x)) for x in lines[-12:]) and not dry_run:
        # a session waiting out its limit ("continuing automatically at …, Esc to cancel"): Esc cancels only that wait,
        # and the move gives it capacity now (2026-11-07: 13 sessions held on an overflowed Pro account). The input
        # box can take a few seconds to come back; a single read missed it and left a watcher position with its wait
        # cancelled and no move (2026-11-11), so read until it shows.
        cancelled_wait = True
        for _ in range(AFTER_ESC_READS):
            if runtime == "herdr":
                if _ == 0:
                    _herdr("pane", "send-keys", pane, "esc")
                time.sleep(2)
                lines = _pane_lines(pane)
            else:
                if _ == 0:
                    _zellij(zs, "send-keys", "--pane-id", zp, "Esc")
                time.sleep(2)
                lines = _zellij(zs, "dump-screen", "--pane-id", zp, "--ansi").splitlines()[-60:]
            if input_draft(without_auto_continue(lines)) is not None:  # the cancelled notice stays in the history
                break
    draft = input_draft(without_auto_continue(lines) if dry_run or cancelled_wait else lines)
    if draft is None and assume_empty_input and s["status"] == "idle" and \
            not any(DIALOG_MARK.search(ANSI.sub("", x)) for x in lines[-25:]):
        log(f"  input box not drawn in {pane} (pane too small); no dialog on screen, session idle: proceeding")
        draft = ""
    if draft is None:
        raise MoveError(f"{name}: no input box visible in {pane} (a dialog?)", cancelled_wait=cancelled_wait)
    if draft:
        raise draft_error(name, pane, draft, cancelled_wait)
    used, there = connectors_used(transcript), connectors_seen(target)
    missing = sorted(used - there) if there is not None else []
    plugs = sorted(x.split(":", 1)[1].split("#", 1)[0]
                   for x in lacking(needs_with_labels(tools_used(transcript) - held_back(name), granted_labels(name)),
                                    account_tools(None, with_labels(plugins_ready(target), target))))
    if plugs:  # plugins are installed and signed in per config dir (2026-11-11: aws_keeper lost Cloudflare twice)
        log(f"  plugins not installed, not signed in or kept for other positions on {short(target)}: {', '.join(plugs)}")
        extra_note = (f"Your plugin(s) {', '.join(plugs)} are not installed, not signed in or kept for other positions on "
                      f"{account_of(target) or short(target)}, "
                      f"so their tools (mcp__plugin_…) are gone in this session. If work waits on them, tell "
                      f"{report_route(p, positions)} what waits: of_capacity moves you to an account that has them or has "
                      f"them installed here. Do not work around them." + ("\n\n" + extra_note if extra_note else ""))
    if missing:  # account-level connectors do not travel with the session (2026-11-07: Slack)
        log(f"  claude.ai connectors not seen on {short(target)}: {', '.join(missing)}")
        extra_note = (f"Your claude.ai connector(s) {', '.join(missing)} are tied to the old account and have not been "
                      f"seen on {account_of(target) or short(target)}. If a call to them fails, do not retry around "
                      f"it: give the founder a task (of ask --task) to connect {', '.join(missing)} at claude.ai, "
                      f"Settings, Connectors, signed in as {account_of(target) or 'this account'}, and say what "
                      f"waits on it." + ("\n\n" + extra_note if extra_note else ""))
    trust = ensure_trust(src, target, run_cwd, dry_run=True)  # refuses before anything irreversible
    # the effort the process runs at (its --effort), else the account's setting for the model: 40 of 49 sessions
    # ran at xhigh on accounts set to high (2026-11-10), and a move by the setting would have lowered them
    effort = flags_from_args(args)[1] or (effort_of(src, ctx_model) if ctx_model else None)
    model = model or ctx_model
    restarted = bool(restart) and src == target and not switch
    what = "restart" if restarted else "model change" if switch and src == target else "account move"
    bypass = "--dangerously-skip-permissions" in args or "bypassPermissions" in args
    stamp = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
    work = os.path.join(STATE_DIR, "capacity", "moves", f"{name}-{stamp}")
    note_path = os.path.join(work, "note.md")
    import of_memory
    on_own = bool(flags_from_args(args)[3])  # started by of spawn on its own directory: keep it
    mem_dir = of_memory.directory(p) if on_own or load_policy().get("position_memory") else None
    prompt = launch_prompt(note_path, model=model if switch else None, restarted=restarted)
    launch = dict(model=model, effort=effort, bypass=bypass, memory_dir=mem_dir, prompt=prompt, deny=deny_for(p, log),
                  tools=tools_for(p, sid, target, log), org=p.get("_org"), position=p)
    cmd = launch_command(run_cwd, target, sid, name, note_path, write=False, **launch)  # written right before the start
    key = project_key(src, sid)
    mem_src, mem_dst = os.path.join(src, "projects", key, "memory"), os.path.join(target, "projects", key, "memory")
    mem_base = os.path.join(STATE_DIR, "capacity", "memory-base", short(target).strip("~/"), key)
    where = f"{pane}" + (f" -> herdr {place[0]}/{place[1]}" if runtime == "zellij" and place else "")
    log(f"{name}: {short(src)} -> {short(target)} ({account_of(target)}), session {sid}, {where}, pid {s['pid']}")
    log(f"  was: {args[:160]}")
    log(f"  context model {ctx_model}" + (f" -> {model}" if switch else "")
        + f", effort {effort}; transcript {os.path.getsize(transcript) // 1024} KB")
    log(f"  files: {', '.join(session_paths(src, sid))}")
    if mem_dir:  # the folder memory is not merged: the position's directory is read from every account
        seeded = seed_memory([p], only=(p["_org"], name), extra_sessions={sid: (p["_org"], name)}, dry_run=True,
                             log=log)["positions"].get(mem_dir) or []
        log(f"  memory: the position's own {short(mem_dir)}; from the folder: {seeded or 'nothing new'}")
    elif src != target:
        log(f"  memory {key}: {[x for x in merge_memory(mem_src, mem_dst, mem_base, '/nonexistent', dry_run=True) if x[1] != 'same']}")
    log(f"  resume: {cmd}")
    log(f"  folder trust: {trust[0]} ({trust[1]})")
    if run_cwd != s["cwd"]:
        log(f"  start folder: {s['cwd']} -> {run_cwd} (its transcript goes under that folder's project key)")
    if dry_run:
        return {"dry_run": True, "command": cmd}
    if trust[0] == "carried":
        trust = ensure_trust(src, target, run_cwd)
        log(f"  folder trust carried: {trust[1]} from {short(src)}")
    carried_settings = ensure_settings(src, target) if src != target else []
    if carried_settings:
        log(f"  settings carried from {short(src)}: {', '.join(carried_settings)}")
    if runtime == "herdr" or place:
        if ensure_herdr_integration(target):
            carried_settings.append("herdr integration")
            log(f"  herdr's Claude integration installed in {short(target)}")
    os.makedirs(work, mode=0o700, exist_ok=True)
    note = handover_note(name, sid, src, target, account_of(target), cont, _iso(time.time()),
                         (extra_note or "").replace("<name>", name) or None,
                         model=(ctx_model, model) if switch else None, why=why, restarted=restarted, bg=running)
    _write_handover_note(note_path, note)
    held = False  # a Zellij pane whose command is claude itself is "held" after exit; Esc drops it to a shell
    if runtime == "zellij":
        try:
            ppid = subprocess.run(["ps", "-o", "ppid=", "-p", str(s["pid"])], capture_output=True, text=True).stdout.strip()
            held = "zellij" in proc_args(ppid)
        except Exception:
            held = False
    # 1. exit between turns, by the screen ("Background work is running": scheduled tasks, background shells)
    drafts = set_drafts_aside(src, sid, work)
    if drafts:
        log(f"  feedback drafts set aside in {work}/feedback-drafts: {len(drafts)} (their review would open on /exit)")
    _inject(sid, "/exit", f"{what}: exit", log)
    if runtime == "herdr":
        type_exit = lambda: _herdr("agent", "prompt", pane, "/exit")  # noqa: E731
        read_old = lambda: _pane_lines(pane, 60)  # noqa: E731
        key_old = lambda k: _herdr("pane", "send-keys", pane, k.lower())  # noqa: E731
    else:
        def type_exit():
            _zellij(zs, "write-chars", "--pane-id", zp, "/exit")
            time.sleep(0.3)
            _zellij(zs, "send-keys", "--pane-id", zp, "Enter")
        read_old = lambda: _zellij(zs, "dump-screen", "--pane-id", zp, "--ansi").splitlines()[-60:]  # noqa: E731
        key_old = lambda k: _zellij(zs, "send-keys", "--pane-id", zp, k)  # noqa: E731
    try:
        exit_started = datetime.now(timezone.utc).isoformat(timespec="milliseconds")
        exit_session(int(s["pid"]), type_exit, read_old, key_old, allow_shells=allow_shells, log=log)
    except MoveError as e:
        raise MoveError(f"{name}: {e} ({pane}); the hand-over note was not used", stuck=e.stuck)
    # The pane could have handed off during the move. Check its final transcript before copying or resuming.
    _check_pane_session(name, sid, {d: live_sessions(d) for d in config_dirs()}, exited=True)
    # 2. the pane to resume in
    if runtime == "herdr" or (runtime == "zellij" and not place):
        new_pane = pane
    else:
        c, follow = place_command(place[0], place[1], run_cwd, _herdr("workspace", "list")["workspaces"],
                                  _herdr("tab", "list")["tabs"], _herdr("pane", "list")["panes"])
        new_pane = first_pane_id(_herdr(*c))
        if not new_pane:
            raise MoveError(f"{name}: herdr {' '.join(c[:2])} returned no pane; the session files are untouched")
        if follow:
            tab_id = _herdr("pane", "get", new_pane)
            tab_id = (tab_id.get("pane") or tab_id).get("tab_id") if isinstance(tab_id, dict) else None
            if tab_id:
                _herdr("tab", "rename", tab_id, follow[1])
        log(f"  new herdr pane {new_pane} in {place[0]}/{place[1]}")
    if runtime == "zellij" and not place:
        if held:
            time.sleep(1)
            _zellij(zs, "send-keys", "--pane-id", zp, "Esc")
        shell_ready = lambda: (time.sleep(2) or True)  # noqa: E731  the pid is gone; the shell redraws its prompt
    else:
        shell_ready = lambda: not any(  # noqa: E731
            "claude" in " ".join(fp.get("argv") or [])
            for fp in (_herdr("pane", "process-info", "--pane", new_pane)["process_info"].get("foreground_processes") or []))
    if not _wait(shell_ready, 15):
        raise MoveError(f"{name}: pane {new_pane} is not at its shell prompt; the session files are untouched")
    # 3. carry files and memory (after exit, so the transcript is final)
    files, mem, conflicts = [], [], []
    if src != target:
        files = copy_session(src, target, sid, os.path.join(work, "backup"))
        mark_copied([os.path.join(target, rel) for kind, rel in files if kind == "copy"])
        if not mem_dir:
            mem = merge_memory(mem_src, mem_dst, mem_base, os.path.join(work, "conflicts"))
        log(f"  carried {len([f for f in files if f[0] == 'copy'])} path(s); memory: "
            f"{', '.join(f'{f}:{a}' for f, a in mem if a != 'same') or 'unchanged'}")
    # one copy of the session on the target, under the key it resumes by: its start folder's, else the key it ran
    # under (taken from the transcript, never computed: of_review, PR 330)
    rekeyed = rekey_session(target, sid, folder_key(run_cwd) if folder_key(run_cwd) != key else key,
                            os.path.join(work, "backup")) if key else []
    mark_copied(rekeyed)
    try:  # the old process has exited: a failed reading costs the note's list, never the move
        final = find_transcript(target, sid)
        stopped = stopped_tasks(final, exit_started) if final else []
    except (OSError, ValueError) as e:
        stopped = []
        log(f"  scheduled tasks the exit stopped: not read ({e})")
    if stopped:
        _write_handover_note(note_path, note, stopped, log)
    if run_cwd != s["cwd"]:
        log(f"  start folder: {s['cwd']} -> {run_cwd}")
    if mem_dir:  # what the session wrote to its folder before it ran on its own directory
        mem = seed_memory([p], only=(p["_org"], name), extra_sessions={sid: (p["_org"], name)},
                          log=log)["positions"].get(mem_dir) or []
        log(f"  memory: {short(mem_dir)}, from the folder: {', '.join(f'{f}:{a}' for f, a in mem) or 'nothing new'}")
        conflicts = [f for f, act in mem if act == "conflict"]
        if conflicts:
            log(f"  MEMORY CONFLICTS to merge by hand: {', '.join(conflicts)} (source copies in {work}/conflicts)")
    # 4. resume, the note declared right before (start_session)
    if runtime == "zellij" and not place:
        def run():
            _zellij(zs, "write-chars", "--pane-id", zp, CLEAR_INPUT)  # as _run_in_pane: nothing typed before survives
            time.sleep(0.3)
            _zellij(zs, "write-chars", "--pane-id", zp, cmd)
            time.sleep(0.3)
            _zellij(zs, "send-keys", "--pane-id", zp, "Enter")
        read = lambda: _zellij(zs, "dump-screen", "--pane-id", zp, "--ansi").splitlines()[-60:]  # noqa: E731
        key = lambda k: _zellij(zs, "send-keys", "--pane-id", zp, k)  # noqa: E731
    else:
        run = lambda: _run_in_pane(new_pane, cmd)  # noqa: E731
        read = lambda: _pane_lines(new_pane)  # noqa: E731
        key = lambda k: _herdr("pane", "send-keys", new_pane, k.lower())  # noqa: E731
    cmd = launch_command(run_cwd, target, sid, name, note_path, **launch)  # the settings file, now (of_review, PR 516)
    record_launch(sid, name, p.get("_org"), "of capacity move", log)
    new = start_session(sid, name, run_cwd, target, prompt, run, read, key, f"{what}: hand-over note", log=log)
    log(f"  resumed: pid {new['pid']}, session {new['session']}, pane {new_pane}")
    if src != target:
        try:
            gone = set_source_aside(src, sid, os.path.join(work, "backup", "source"))
            if gone:
                log(f"  the old account's copy ({len(gone)} path(s)) is in the move's backup until it is pruned")
        except OSError as e:
            log(f"  the old account's copy stays where it was: {e}")
    if bypass and (runtime != "zellij" or place):  # a herdr pane: the footer can be read and keyed
        check_bypass_after_start(new_pane, log)
    # 5. record and rebind
    diff_path = None
    if registry_file:
        wp = None
        if runtime == "zellij" and place:
            wp = f"herdr local, workspace {place[0]}, tab {place[1]}, pane {new_pane}"
        _, diff_path = propose_registry(registry_file, name, short(target), wp, work)
        if diff_path:
            log(f"  registry: proposed diff {diff_path} (for the organization's structure keeper; not applied)")
    ws = {"config_dir": target, "account": account_of(target), "runtime": "zellij" if new_pane == pane and runtime == "zellij"
          else "herdr", "pane": new_pane, "cwd": run_cwd}
    prev = {"config_dir": src, "account": account_of(src), "runtime": runtime, "pane": pane, "cwd": s["cwd"]}
    of_events.emit("holder_changed", {"position": name, "previous_session": sid, "new_session": new["session"],
                                      "evidence": "of capacity move" + (" --model" if switch else "")
                                                  + (" --restart" if restarted else ""),
                                      "workplace": ws, "previous_workplace": prev,
                                      "model": model, "effort": effort, "files": [r for _, r in files],
                                      **({"previous_model": ctx_model} if switch else {}),
                                      **({"reason": why} if why else {}),  # any move's reason (PR 269 review)
                                      "memory": mem, "registry_diff": diff_path,
                                      "trust": {"state": trust[0], "path": trust[1],
                                                **({"from": src} if trust[0] == "carried" else {})},
                                      "settings_carried": carried_settings},
                   position=name, session=new["session"])
    hold_after_move(new["session"])
    if ws["runtime"] == "herdr":
        try:
            log(f"  herdr name: {rename_agent(new_pane, name, new['session'])}")
        except MoveError as e:
            log(f"  herdr name: not set ({e}); `of apply` sets it")
    if of_bin:
        run_of_apply(of_bin, log)
    return {"position": name, "pane": new_pane, "session": new["session"], "pid": new["pid"], "work": work,
            "conflicts": conflicts, "registry_diff": diff_path}


def run_of_apply(of_bin, log=lambda _: None, timeout=120):
    """`of apply` after a move, a resume or a restore, so the labels and workspaces follow the new holder. By then the
    session is already on its new account: a slow or failed apply never fails that move, and never ends the balancer's
    run (2026-11-20: `of apply` passed 120 s seven times in one relief wave, and each timeout ended the run with the next
    moves undone until the next tick). The next `of apply` sets what this one did not."""
    try:
        subprocess.run([sys.executable, of_bin, "apply"], capture_output=True, text=True, timeout=timeout)
    except (subprocess.TimeoutExpired, OSError) as e:
        log(f"  of apply: {type(e).__name__} ({e}); the next `of apply` sets the labels")


def resume_note(name, sid, target, account, ts, last_ts, extra=None):
    out = [f"# Account move, finished late: {name}, now on {account}", "",
           f"`of_capacity` resumed this session (`{sid}`) on `{short(target)}` ({account}) at {ts}. An earlier move "
           f"did not finish its resume, so the session had no live holder after its last record ({last_ts or 'unknown'}). "
           "Same session, same pane, same name; your context, memory and files are where the move put them.", "",
           "Check that the move kept your context: reply in at most three lines with",
           "1. what you were working on before this message, and", "2. your next step.",
           "Then declare your state with `of status` as usual and carry on (or stay idle if you were waiting). "
           "Anything that arrived for you while you were down (relay messages, answers to your asks) is in "
           "`of inbox` and `of asks`.", "", HOLDER_LAG_NOTE]
    if extra:
        out += ["", "## From your organization", "", extra.strip()]
    return "\n".join(out) + "\n"


def resume(name, sid, target, pane, extra_note=None, log=print, of_bin=None, dry_run=False, position=None):
    """Finish a move whose resume never started (the folder trust dialog, a crash): start session `sid` from
    config dir `target` in herdr pane `pane` with a declared note, then name the agent and record the holder.

    Nothing is typed into a pane undeclared (of_platform, 2026-11-07): runners_keeper's relaunch note at 12:41Z
    on 2026-11-06 was typed by hand and recorded as the owner's words. A claude process sitting on the folder
    trust dialog in that pane is closed with "No, exit" first (grants nothing); any other claude process there
    is refused. The folder must already be trusted in `target`: the owner decides, never the tool.
    A closed session whose freshest transcript lies on another account is carried to `target` first, as a move carries
    it, and that account's copy goes to the backup once the session runs (2026-11-23, a user organization's structure
    keeper: three closed sessions on spent accounts had no command that put them on an account with room)."""
    target = os.path.abspath(os.path.expanduser(target))
    sessions = {d: live_sessions(d) for d in dict.fromkeys([*config_dirs(), target])}
    _check_pane_session(name, sid, sessions)
    holder = ((position or {}).get("holder") or {}).get("session")
    if holder and holder != sid:
        _check_pane_session(name, holder, sessions)
    for d, xs in sessions.items():
        if any(x["session"] == sid for x in xs):
            raise MoveError(f"{name}: session {sid[:8]} is live in {short(d)}; use `of capacity move`")
    transcript = find_transcript(target, sid)
    copies = [(t, d) for d in sessions if os.path.realpath(d) != os.path.realpath(target)
              for t in [find_transcript(d, sid)] if t]
    newest = max(copies, key=lambda x: (_mtime(x[0]), x[0])) if copies else None
    src = None
    if newest and (not transcript or _mtime(newest[0]) > _mtime(transcript)):
        if transcript and not _continues(newest[0], transcript):  # another history, not a later part of this one
            raise MoveError(f"{name}: session {sid[:8]} has a newer copy on {short(newest[1])} that does not continue "
                            f"the one on {short(target)}: {newest[0]} (newer) and {transcript}. Neither is taken; set "
                            f"aside the one that is not the session's history, then resume again")
        transcript, src = newest
    if not transcript:
        raise MoveError(f"{name}: no transcript of session {sid} in any config dir")
    ran_in = last_field(transcript, "cwd")
    cwd = started_folder(transcript, ran_in, position)
    if not cwd or not os.path.isdir(cwd):
        raise MoveError(f"{name}: no working directory for session {sid[:8]}: it last ran in {ran_in}, and neither the "
                        f"registry nor its transcript names a start folder it did not choose, outside the folders "
                        f"sessions write" + (f" ({cwd} does not exist here)" if cwd else ""))
    if cwd != ran_in:
        log(f"  it last ran in {ran_in}; it resumes in {cwd}, the folder it started in")
        extra_note = (f"Your working folder is {cwd}, the folder this session started in; it last ran in {ran_in}. "
                      f"A session resumes in its start folder, never in a folder it moved to: enter your worktree "
                      f"again if you worked in one." + ("\n\n" + extra_note if extra_note else ""))
    if not trusted_key(target, cwd):
        raise MoveError(f"{name}: folder {cwd} is not trusted in {short(target)}; the owner decides (of ask)",
                        untrusted=cwd)
    ready_position_folder(name, cwd, (position or {}).get("_org"), log, dry_run=dry_run)

    def claude_fg():
        info = _herdr("pane", "process-info", "--pane", pane)["process_info"]
        return [fp for fp in info.get("foreground_processes") or [] if "claude" in " ".join(fp.get("argv") or [])]
    stale = False
    if claude_fg():
        if not any(TRUST_DIALOG.search(ANSI.sub("", x)) for x in _pane_lines(pane)):
            raise MoveError(f"{name}: a claude process runs in {pane}; resume needs the pane at its shell")
        stale = True
    model = last_model(transcript)
    effort = (last_effort(sid, model) or effort_of(target, model)) if model else None
    bypass = ran_in_bypass(transcript)  # not its last mode: a session that slipped to auto goes back to bypass
    stamp = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
    work = os.path.join(STATE_DIR, "capacity", "moves", f"{name}-{stamp}-resume")
    note_path = os.path.join(work, "note.md")
    org = (position or {}).get("_org")
    import of_memory
    mem_dir = of_memory.directory(position) if position and load_policy().get("position_memory") else None
    launch = dict(model=model, effort=effort, bypass=bypass, resumed=True, memory_dir=mem_dir,
                  deny=deny_for(position, log), tools=tools_for(position, sid, target, log), org=org,
                  position=position)
    cmd = launch_command(cwd, target, sid, name, note_path, write=False, **launch)  # written right before the start
    log(f"{name}: resume session {sid} on {short(target)} ({account_of(target)}) in herdr pane {pane}")
    log(f"  context model {model}, effort {effort}, permission mode {'bypass' if bypass else 'default'}")
    proj = os.path.basename(os.path.dirname(transcript))
    mem_src, mem_dst = os.path.join(src or target, "projects", proj, "memory"), os.path.join(target, "projects", proj, "memory")
    mem_base = os.path.join(STATE_DIR, "capacity", "memory-base", short(target).strip("~/"), proj)
    if src:
        log(f"  carried first from {short(src)} ({account_of(src)}): {', '.join(session_paths(src, sid))}")
        if not mem_dir:
            log(f"  memory {proj}: "
                f"{[x for x in merge_memory(mem_src, mem_dst, mem_base, '/nonexistent', dry_run=True) if x[1] != 'same']}")
    if stale:
        log("  a stale folder trust dialog holds the pane: closed with \"No, exit\" first (grants nothing)")
    log(f"  resume: {cmd}")
    if dry_run:
        return {"dry_run": True, "command": cmd}
    if stale:
        _herdr("pane", "send-keys", pane, "esc")
        if not _wait(lambda: not claude_fg(), 15):
            raise MoveError(f"{name}: the claude process in {pane} did not exit after \"No, exit\"; read the pane")
    backup = os.path.join(work, "backup")
    files, mem = [], []
    if src:  # the session is closed, so its transcript is final; carried as a move carries it
        files = copy_session(src, target, sid, backup)
        mark_copied([os.path.join(target, rel) for kind, rel in files if kind == "copy"])
        if not mem_dir:
            mem = merge_memory(mem_src, mem_dst, mem_base, os.path.join(work, "conflicts"))
        log(f"  carried {len([f for f in files if f[0] == 'copy'])} path(s); memory: "
            f"{', '.join(f'{f}:{a}' for f, a in mem if a != 'same') or 'unchanged'}")
    # Claude Code finds a session by its folder's key: one copy, under its start folder's (none moves when it is there)
    mark_copied(rekey_session(target, sid, folder_key(cwd), backup))
    if ensure_herdr_integration(target):
        log(f"  herdr's Claude integration installed in {short(target)}")
    if mem_dir:
        mem = seed_memory([position], only=(org, name), extra_sessions={sid: (org, name)}, log=log)["positions"]
        log(f"  memory: {short(mem_dir)}, from the folder: "
            f"{', '.join(f'{f}:{a}' for f, a in mem.get(mem_dir) or []) or 'nothing new'}")
    os.makedirs(work, mode=0o700, exist_ok=True)
    with open(note_path, "w") as fh:
        fh.write(resume_note(name, sid, target, account_of(target), _iso(time.time()),
                             last_field(transcript, "timestamp"), extra_note))
    cmd = launch_command(cwd, target, sid, name, note_path, **launch)  # the settings file, now (of_review, PR 516)
    record_launch(sid, (position or {}).get("name") or name, org, "of capacity resume", log)
    new = start_session(sid, name, cwd, target, launch_prompt(note_path, resumed=True),
                        lambda: _run_in_pane(pane, cmd), lambda: _pane_lines(pane),
                        lambda k: _herdr("pane", "send-keys", pane, k.lower()), "account move: resume note", log=log)
    log(f"  resumed: pid {new['pid']}, session {new['session']}, pane {pane}")
    if src:
        try:
            gone = set_source_aside(src, sid, os.path.join(backup, "source"))
            if gone:
                log(f"  the old account's copy ({len(gone)} path(s)) is in the backup until it is pruned")
        except OSError as e:
            log(f"  the old account's copy stays where it was: {e}")
    if bypass:
        check_bypass_after_start(pane, log)
    ws = {"config_dir": target, "account": account_of(target), "runtime": "herdr", "pane": pane}
    carried = {"previous_workplace": {"config_dir": src, "account": account_of(src)},
               "files": [r for _, r in files], "memory": mem} if src else {}
    of_events.emit("holder_changed", {"position": name, "previous_session": sid, "new_session": new["session"],
                                      "evidence": "of capacity resume", "workplace": ws, "model": model,
                                      "effort": effort, "trust": {"state": "trusted", "path": trusted_key(target, cwd)},
                                      **carried},
                   position=name, session=new["session"])
    try:
        log(f"  herdr name: {rename_agent(pane, name, new['session'])}")
    except MoveError as e:
        log(f"  herdr name: not set ({e}); `of apply` sets it")
    if of_bin:
        run_of_apply(of_bin, log)
    return {"position": name, "pane": pane, "session": new["session"], "pid": new["pid"], "work": work}


# ------------------------------------------------------------ reboot: the Mac restarts (founder, 2026-11-10)
#
# A restart of the Mac (the founder's OS update) stops every agent session and clears /private/tmp, where the
# sessions keep their scratchpads and their background tasks' output (30 GB, 227,000 files on 2026-11-10). The
# platform's services come back by launchd at login; the sessions do not. `prepare`, run just before the restart,
# records each live session's account, pane, model and flags and what it had running, and keeps /private/tmp by hard
# links (the same volume: no copy, no space, and a file still written to in place stays current). `restore`, run
# after it, puts the files back and resumes every session on its account with a declared note, in its own pane when
# herdr brought the pane back and in a new pane of the same workspace and tab otherwise, production first.

REBOOT_DIR = os.path.join(STATE_DIR, "capacity", "reboot")
REBOOT_PAUSE_MAX_H = 2
_ARG_MODEL = _re.compile(r"(?:^|\s)--model[ =](\S+)")
_ARG_EFFORT = _re.compile(r"(?:^|\s)--effort[ =](\S+)")
_ARG_MEMORY = _re.compile(r'"autoMemoryDirectory"\s*:\s*"([^"]+)"')
_ARG_SETTINGS = _re.compile(r"(?:^|\s)--settings[ =]([^\s{'\"]\S*)")


def settings_text(args):
    """The JSON of a `--settings <file>` on a running harness's command line (of spawn and moves write one file,
    of_spawn.settings_file); "" when it names none or the file is gone."""
    m = _ARG_SETTINGS.search(args or "")
    try:
        with open(os.path.expanduser(m.group(1))) as fh:
            return fh.read(1 << 20)
    except (AttributeError, OSError, UnicodeDecodeError):
        return ""


def agent_tmp_root(uid=None, platform=None):
    """Claude Code's agent tmp root for a user: /private/tmp/claude-<uid> on macOS (where /tmp is a link to it),
    /tmp/claude-<uid> elsewhere (Linux), so a carry from the laptop to a Linux host maps one to the other."""
    plat = platform or sys.platform
    return f"{'/private/tmp' if plat == 'darwin' else '/tmp'}/claude-{os.getuid() if uid is None else uid}"


def flags_from_args(args):
    """(model, effort, bypass, memory dir) from a running harness's command line; None where it names none."""
    args = args or ""
    m, e = _ARG_MODEL.search(args), _ARG_EFFORT.search(args)
    mem = _ARG_MEMORY.search(args) or _ARG_MEMORY.search(settings_text(args))
    return m.group(1) if m else None, e.group(1) if e else None, BYPASS_FLAG in args, mem.group(1) if mem else None


def reboot_plan(positions, sessions, panes, workspaces, tabs, info, hold=()):
    """Pure: one entry per live session, production (`hold`) first, then by organization and name.
    sessions: {config dir: live_sessions(dir)}; panes, workspaces, tabs: herdr's lists; info: {session: {"args",
    "continuation", "running", "model", "effort", "bypass"}} read from the process and its transcript."""
    by_sid = {((p.get("holder") or {}).get("session") or "").strip(): p for p in positions}
    ws_label = {w.get("workspace_id"): w.get("label") for w in workspaces}
    tab_label = {t.get("tab_id"): t.get("label") for t in tabs}
    pane_of = {(a.get("agent_session") or {}).get("value"): a for a in panes if a.get("agent_session")}
    out = []
    for d, ss in sessions.items():
        for s in ss:
            sid, x = s["session"], info.get(s["session"]) or {}
            p, a, cont = by_sid.get(sid), pane_of.get(sid) or {}, x.get("continuation") or {}
            model, effort, bypass, mem = flags_from_args(x.get("args"))
            out.append({"name": p["name"] if p else (s.get("name") or sid[:8]), "position": p["name"] if p else None,
                        "org": p.get("_org") if p else None, "session": sid, "config_dir": d,
                        "status": s.get("status"), "cwd": s.get("cwd"), "pane": a.get("pane_id"),
                        "workspace": ws_label.get(a.get("workspace_id")), "tab": tab_label.get(a.get("tab_id")),
                        "model": model or x.get("model"), "effort": effort or x.get("effort"),
                        "bypass": bypass or bool(x.get("bypass")), "memory_dir": mem,
                        "crons": cont.get("session_crons") or [],
                        "tasks": [t for t in cont.get("background_tasks") or [] if t.get("status") == "running"],
                        "running": x.get("running") or [], "hold": bool(p) and p["name"] in hold})
    return sorted(out, key=lambda e: (not e["hold"], e["position"] is None, e["org"] or "", e["name"]))


TASK_OUTPUT_MAX = 64 * 1024 * 1024


def keep_tree(src, dst):
    """Hard-link every regular file under `src` into `dst`, same layout; symlinks are recreated, sockets and the
    like skipped. Returns {"files", "bytes", "failed"}."""
    import stat
    n = size = failed = 0
    for root, dirs, files in os.walk(src):
        rel = os.path.relpath(root, src)
        tdir = dst if rel == "." else os.path.join(dst, rel)
        os.makedirs(tdir, mode=0o700, exist_ok=True)
        for f in files + [x for x in dirs if os.path.islink(os.path.join(root, x))]:
            sp, tp = os.path.join(root, f), os.path.join(tdir, f)
            try:
                st = os.lstat(sp)
                if stat.S_ISLNK(st.st_mode):
                    os.symlink(os.readlink(sp), tp)
                elif stat.S_ISREG(st.st_mode) and os.path.basename(root) == "tasks":
                    # a background task's output: Claude Code kills the task when its file gains a second link
                    # (2026-11-10, the first prepare killed its own shell), so these are copied
                    if st.st_size > TASK_OUTPUT_MAX:
                        continue
                    shutil.copy2(sp, tp)
                    size += st.st_size
                elif stat.S_ISREG(st.st_mode):
                    os.link(sp, tp)
                    size += st.st_size
                else:
                    continue
                n += 1
            except FileExistsError:
                n += 1
            except OSError:
                failed += 1
    return {"files": n, "bytes": size, "failed": failed}


def put_back_tree(src, dst):
    """Move every file kept under `src` back under `dst` where nothing is there now, then remove `src` (the rest
    were second names of files that survived). Returns {"restored", "there"}."""
    restored = there = 0
    for root, dirs, files in os.walk(src):
        rel = os.path.relpath(root, src)
        tdir = dst if rel == "." else os.path.join(dst, rel)
        os.makedirs(tdir, mode=0o700, exist_ok=True)
        links = [x for x in dirs if os.path.islink(os.path.join(root, x))]
        dirs[:] = [x for x in dirs if x not in links]
        for f in files + links:
            sp, tp = os.path.join(root, f), os.path.join(tdir, f)
            if os.path.lexists(tp):
                there += 1
                continue
            os.rename(sp, tp)
            restored += 1
    shutil.rmtree(src, ignore_errors=True)
    return {"restored": restored, "there": there}


HERDR_CONFIG = os.path.expanduser("~/.config/herdr/config.toml")
_HERDR_RESUME = _re.compile(r"(?m)^[ \t]*resume_agents_on_restore[ \t]*=[ \t]*(true|false)[ \t]*$")
_HERDR_SESSION = _re.compile(r"(?m)^\[session\][ \t]*$")


def herdr_resume_setting(text, on):
    """Pure: herdr's config text with `[session] resume_agents_on_restore` set to `on`, and the value it had (None:
    unset, herdr's default, which is on). After the restart of 2026-11-10 herdr resumed 38 agents itself as a bare
    `claude --resume <id>`: no account, so ~/.claude at 100% of its week and its stale transcript copies, and no
    bypass, model or effort."""
    m = _HERDR_RESUME.search(text)
    line = f"resume_agents_on_restore = {'true' if on else 'false'}"
    if m:
        return text[:m.start()] + line + text[m.end():], m.group(1) == "true"
    h = _HERDR_SESSION.search(text)
    if h:
        return text[:h.end()] + "\n" + line + text[h.end():], None
    note = ("# of capacity reboot turns this off while a restart is prepared: herdr's own resume starts agents with no\n"
            "# account or flags (2026-11-10); `restore` starts them as they ran.\n")
    return text.rstrip("\n") + ("\n\n" if text.strip() else "") + note + "[session]\n" + line + "\n", None


def set_herdr_resume(on, path=None, log=print):
    """Set herdr's agent resume on restart; returns the earlier value (None: unset). herdr reads it at start."""
    path = path or HERDR_CONFIG
    try:
        with open(path) as fh:
            text = fh.read()
    except OSError:
        text = ""
    new, prev = herdr_resume_setting(text, on)
    if new != text:
        with open(path, "w") as fh:
            fh.write(new)
        try:
            _herdr("server", "reload-config")
        except Exception as err:
            log(f"herdr reload-config: {err}")
    return prev


def reboot_note(e, account, ts, prepared_at, tmp_kept):
    lines = [f"# The Mac restarted: {e['name']}", "",
             f"The founder restarted the Mac (an OS update), and every agent session stopped with it. `of_capacity` "
             f"resumed this session (`{e['session']}`) on `{short(e['config_dir'])}` ({account}) at {ts}, on the "
             "same account and under the same name; your context, memory and files are carried.", ""]
    if e.get("status") == "busy":
        lines += [f"A turn of yours was running when the restart was prepared ({prepared_at}); the restart cut it "
                  "off. Check what it left half done before you go on.", ""]
    crons, tasks, running = e.get("crons") or [], e.get("tasks") or [], e.get("running") or []
    if crons or tasks or running:
        lines.append(SCHEDULED_TASKS_NOTE + " Monitors and background shells died with the old process. "
                     "Your last record of them:")
        lines += [f"- cron/wake-up: {json.dumps(c, ensure_ascii=False)[:2000]}" for c in crons]
        lines += [f"- background {t.get('type')}: {t.get('description') or ''} ({(t.get('command') or '')[:160]!r})"
                  for t in tasks]
        lines += [f"- process (from `ps` before the restart): `{c}`" for c in running]
        lines += ["Re-create the ones you still need that are not there. A time that has passed meanwhile needs a "
                  "fresh look, not a blind re-arm.", ""]
    else:
        lines += ["The restart plan lists no crons, monitors or background tasks.", ""]
    if tmp_kept:
        lines += [f"The files under {agent_tmp_root()} (your scratchpad, your background tasks' output) were kept "
                  f"and put back; whatever was written there after {prepared_at} as a new file is lost.", ""]
    lines += ["Check that the restart kept your context: reply in at most three lines with",
              "1. what you were working on before the restart, and", "2. your next step.",
              "Then declare your state with `of status` as usual and carry on (or stay idle if you were waiting). "
              "Anything that arrived for you while you were down (relay messages, answers to your asks) is in "
              "`of inbox` and `of asks`.", "", HOLDER_LAG_NOTE]
    return "\n".join(lines) + "\n"


def carry_note(e, account, ts, plan):
    """The note for a session carried to another machine (of_carry; plan kind "carry")."""
    lines = [f"# Carried to another machine: {e['name']}", "",
             f"`of_capacity` carried this session (`{e['session']}`) from {plan.get('machine') or 'another machine'} "
             f"(home `{plan.get('home')}`) to this one (home `{plan.get('target_home') or os.path.expanduser('~')}`), "
             f"and resumed it on `{short(e['config_dir'])}` ({account}) at {ts}, under the same name, model and mode. "
             "Your transcript, memory and scratch files came with it.", "",
             f"Paths in your earlier messages name the old home, `{plan.get('home')}`: the same files are now under "
             f"`{plan.get('target_home') or os.path.expanduser('~')}`. Use the new paths from here on.", ""]
    crons, tasks, running = e.get("crons") or [], e.get("tasks") or [], e.get("running") or []
    if crons or tasks or running:
        lines.append("Crons, monitors and background tasks did not come with it. Your last record of them:")
        lines += [f"- cron/wake-up: {json.dumps(c, ensure_ascii=False)[:2000]}" for c in crons]
        lines += [f"- background {t.get('type')}: {t.get('description') or ''} ({(t.get('command') or '')[:160]!r})"
                  for t in tasks]
        lines += [f"- process (from `ps` before the carry): `{c}`" for c in running]
        lines += ["Run CronList first. Re-create the ones you still need that are missing on this machine. "
                  "A time that has passed meanwhile needs a fresh look, not a blind re-arm.", ""]
    lines += ["Check that the carry kept your context: reply in at most three lines with",
              "1. what you were working on before this message, and", "2. your next step.",
              "Then declare your state with `of status` as usual and carry on (or stay idle if you were waiting). "
              "Anything that arrived for you meanwhile is in `of inbox` and `of asks`.", "", HOLDER_LAG_NOTE]
    return "\n".join(lines) + "\n"


def _reboot_current():
    return os.path.join(REBOOT_DIR, "current")


def load_reboot_plan(path=None):
    try:
        with open(path or os.path.join(_reboot_current(), "plan.json")) as fh:
            return json.load(fh)
    except (OSError, ValueError):
        return None


def _last_boot_epoch():
    """Read the last boot time in seconds since the epoch, if the OS reports it."""
    try:
        if sys.platform == "darwin":
            output = subprocess.check_output(["/usr/sbin/sysctl", "-n", "kern.boottime"], text=True,
                                             stderr=subprocess.DEVNULL, timeout=5)
            match = _re.search(r"\bsec\s*=\s*(\d+)", output)
            return int(match[1]) if match else None
        if sys.platform.startswith("linux"):
            with open("/proc/stat") as fh:
                for line in fh:
                    key, _, value = line.partition(" ")
                    if key == "btime":
                        return int(value)
    except (OSError, ValueError, subprocess.SubprocessError):
        pass
    return None


def _reboot_pauses_balance(now, log):
    """True while a prepared restart should hold balancing: a move would resume from a stale transcript copy. Only for
    REBOOT_PAUSE_MAX_H after `reboot prepare`, unless the machine has booted since (then until restore): on 2026-11-19
    a precautionary prepare at 20:53Z, with the Mac on battery, held every rescue for six hours after power came back,
    and 18 sessions stood on a spent account while another had room. An unknown boot time never makes it endless."""
    plan = load_reboot_plan()
    if not plan:
        return False
    prepared_at = plan.get("prepared_at")
    try:
        prepared = calendar.timegm(time.strptime(prepared_at, "%Y-%m-%dT%H:%M:%SZ"))
    except (TypeError, ValueError):
        log(f"balance: cannot read the restart preparation time {prepared_at!r}, balancing resumes")
        return False
    # On 2026-11-19 power returned before the Mac restarted. The plan blocked rescue for six hours.
    if now - prepared >= REBOOT_PAUSE_MAX_H * 3600:
        boot = _last_boot_epoch()
        if boot is None:
            log(f"balance: boot time is unknown, keeping restart plan prepared at {prepared_at} for restore "
                "(`of capacity reboot cancel` retires it), balancing resumes")
            return False
        if boot < prepared:
            reboot_cancel(log=log, expect_prepared_at=prepared_at)
            log(f"balance: pause for stale restart plan prepared at {prepared_at} expired after {REBOOT_PAUSE_MAX_H} h, "
                "balancing resumes")
            return False
    log(f"balance: paused, a restart of the Mac was prepared at {prepared_at} (`of capacity reboot restore` ends it)")
    return True


def reboot_cancel(dry_run=False, log=print, expect_prepared_at=None):
    """`of capacity reboot cancel`: retire a prepared restart that will not happen, to reboot/cancelled-<time>/, with
    nothing restored: `reboot restore` would put back the /private/tmp files sessions deleted since the prepare."""
    plan = load_reboot_plan()
    if not plan:
        log("no restart prepared")
        return
    prepared_at = plan.get("prepared_at")
    if expect_prepared_at is not None and prepared_at != expect_prepared_at:
        log(f"restart plan changed (expected {expect_prepared_at}, found {prepared_at}), keeping it")
        return
    sessions = len(plan.get("entries") or [])
    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S.%fZ")
    retired = os.path.join(REBOOT_DIR, f"cancelled-{stamp}")
    description = f"restart plan prepared at {prepared_at} ({sessions} session(s))"
    if plan.get("herdr_resume_before") is not False and "herdr_resume_before" in plan:
        if dry_run:
            log("herdr: would turn resume_agents_on_restore back on")
        else:
            try:
                set_herdr_resume(True, log=log)
            except OSError as err:
                log(f"herdr: could not restore the resume setting ({err}). "
                    "Set `[session] resume_agents_on_restore = true` in ~/.config/herdr/config.toml by hand.")
            else:
                log("herdr: resume_agents_on_restore back on")
    if dry_run:
        log(f"would retire {description} to {short(retired)}")
        return
    try:
        os.rename(_reboot_current(), retired)
    except FileNotFoundError:
        log("no restart prepared")
        return
    log(f"retired {description} to {short(retired)}")
    # the kept /private/tmp is hard links: free while the sessions keep their files, but it holds every file they
    # delete or replace afterwards (2026-11-20: a plan cancelled in the night held 5.8 GiB of such files by evening).
    # A cancelled plan is never restored, so its copy goes; plan.json stays as the record.
    kept = os.path.join(retired, "tmp")
    if os.path.isdir(kept) and not os.path.islink(kept):
        shutil.rmtree(kept, ignore_errors=True)
        log(f"removed its kept {agent_tmp_root()} links")
    of_events.emit("capacity_reboot_cancelled", {"prepared_at": prepared_at, "sessions": sessions}, position=actor())


def live_entries(positions, hold=(), log=print):
    """The reboot plan's entries for every live session on this machine: its account, pane, model and flags, and
    what it had running (reboot_plan). Read-only for the sessions; `reboot prepare` and `carry prepare` use it."""
    sessions = {d: live_sessions(d) for d in config_dirs()}
    try:
        panes, workspaces, tabs = (_herdr("pane", "list")["panes"], _herdr("workspace", "list")["workspaces"],
                                   _herdr("tab", "list")["tabs"])
    except MoveError as err:
        log(f"herdr: {err}; panes are not recorded, restore opens new ones")
        panes, workspaces, tabs = [], [], []
    info = {}
    for d, ss in sessions.items():
        for s in ss:
            tr = find_transcript(d, s["session"])
            model = last_model(tr) if tr else None
            info[s["session"]] = {"args": proc_args(s["pid"]), "continuation": _continuation(s["session"]),
                                  "running": background_processes(s["pid"]), "model": model,
                                  "effort": effort_of(d, model) if model else None,
                                  "bypass": ran_in_bypass(tr) if tr else False}
    return reboot_plan(positions, sessions, panes, workspaces, tabs, info, hold)


def reboot_prepare(positions, hold=(), dry_run=False, log=print, tmp_root=None, out_dir=None):
    """Record every live session and keep /private/tmp by hard links. Read-only for the sessions; run it again
    right before the restart (a later run replaces the earlier one)."""
    tmp_root = tmp_root or agent_tmp_root()
    out_dir = out_dir or _reboot_current()
    if os.path.realpath(out_dir).startswith(os.path.realpath(tmp_root) + os.sep):
        raise MoveError(f"{out_dir} is inside {tmp_root}, which the restart clears")
    entries = live_entries(positions, hold, log=log)
    plan = {"prepared_at": _iso(time.time()), "tmp_root": tmp_root, "entries": entries}
    for e in entries:
        extra = len(e["crons"]) + max(len(e["tasks"]), len(e["running"]))
        log(f"{e['name']:28} {short(e['config_dir']):26} {e['status'] or '?':6} pane {e['pane'] or '-':8} "
            f"{e['model'] or '?'}{' hold' if e['hold'] else ''}{f', {extra} to re-arm' if extra else ''}")
    if dry_run:
        log(f"{len(entries)} session(s); dry run: nothing written, {tmp_root} not kept")
        return plan
    earlier = load_reboot_plan(os.path.join(out_dir, "plan.json")) or {}
    if os.path.isdir(out_dir):
        shutil.rmtree(out_dir)
    os.makedirs(out_dir, mode=0o700)
    prev = set_herdr_resume(False, log=log)
    plan["herdr_resume_before"] = earlier["herdr_resume_before"] if "herdr_resume_before" in earlier else prev
    log("herdr: resume_agents_on_restore = false until `restore` (herdr would start the agents with no account or "
        "flags)")
    if os.path.isdir(tmp_root):
        t0 = time.time()
        plan["tmp_kept"] = keep_tree(tmp_root, os.path.join(out_dir, "tmp"))
        k = plan["tmp_kept"]
        failed = f", {k['failed']} failed" if k["failed"] else ""
        log(f"{tmp_root}: {k['files']} file(s), {k['bytes'] / 1e9:.1f} GB kept by hard links in "
            f"{time.time() - t0:.0f}s{failed}")
    with open(os.path.join(out_dir, "plan.json"), "w") as fh:
        json.dump(plan, fh, indent=1, ensure_ascii=False)
    of_events.emit("capacity_reboot_prepared", {"sessions": len(entries), "tmp_kept": plan.get("tmp_kept")},
                   position=actor())
    log(f"{len(entries)} session(s) recorded in {short(out_dir)}; restart, log in, start herdr, then run "
        "`of capacity reboot restore` in a herdr pane")
    return plan


_ASK_MARK = _re.compile(r"\s*❓\d+$")  # the open-ask count herdr labels carry
_SHELLS = {"zsh", "bash", "sh", "fish", "login", "tcsh", "dash"}


def _shell_only(pane):
    """Nothing but a shell runs in the pane's foreground (a pane herdr brought back, or a fresh one)."""
    info = _herdr("pane", "process-info", "--pane", pane)["process_info"]
    return all(os.path.basename(((fp.get("argv") or ["?"])[0])).lstrip("-") in _SHELLS
               for fp in info.get("foreground_processes") or [])


def free_pane(panes, workspaces, tabs, ws_label, tab_label, cwd, claimed=(), own=None):
    """Pure: a pane herdr brought back with other ids: no agent, in the same workspace and tab (labels without the
    ask count), in the session's folder, not taken this run and not the pane `restore` runs in."""
    wsl = {w.get("workspace_id"): _ASK_MARK.sub("", w.get("label") or "") for w in workspaces}
    tbl = {t.get("tab_id"): _ASK_MARK.sub("", t.get("label") or "") for t in tabs}
    return next((x["pane_id"] for x in panes if x.get("pane_id") not in claimed and x.get("pane_id") != own
                 and not x.get("agent") and x.get("cwd") == cwd and wsl.get(x.get("workspace_id")) == ws_label
                 and tbl.get(x.get("tab_id")) == tab_label), None)


def _restore_one(e, p, plan, ts, log=print, dry_run=False, home=None, claimed=None, transcript_sources=None):
    name, sid, target = e["name"], e["session"], e["config_dir"]
    transcript = find_transcript(target, sid)
    if not transcript:
        raise MoveError(f"no transcript of session {sid} in {short(target)}")
    # a carry knows the copy it brought: a newer copy stands for it only when it continues it (holds its last record).
    # Freshness alone is a proxy: a session that resumed from an older copy and wrote to it would win a second restore,
    # and the carried copy would go to the move's backup, deleted after 6 hours (of_review on PR 538)
    brought = next((t for t in (transcript_sources or {}) if os.path.basename(t) == f"{sid}.jsonl"
                    and os.path.dirname(os.path.dirname(t)) == os.path.join(target, "projects")), None)
    if brought and os.path.exists(brought) and transcript != brought and not _continues(transcript, brought):
        raise MoveError(f"{name}: session {sid[:8]} has a copy on {short(target)} newer than the carried one that does "
                        f"not continue it: {transcript} (newer) and {brought} (carried). Neither is taken; set aside "
                        f"the one that is not the session's history, then restore again")
    # the folder the process started in (its transcript's folder), not the transcript's last cwd: platform_owner
    # started in ~/acme and works in ~/acme/org, which its account does not trust (2026-11-10)
    ran = e.get("cwd") if e.get("cwd") and os.path.isdir(e["cwd"]) else last_field(transcript, "cwd")
    cwd = started_folder(transcript, ran, p)  # never a folder the session chose (started_folder)
    if not cwd:
        raise MoveError(f"no working directory for session {sid[:8]}: it ran in {ran}, and neither the registry nor its "
                        f"transcript names a start folder it did not choose, outside the folders sessions write")
    # start_in (capacity.yaml): a restore is a restart, so a listed position resumes in its start folder, the one of
    # spawn would start it in. On another machine that is the work folder its orgs.yaml names, not the live checkout
    # the home rewrite lands in (of_agent-server, hand-over 56a0e7dc, 2026-11-22). Its trust is the owner's decision
    # on this account or on the default one, carried as a move carries it; with neither, it resumes where it ran.
    # Looked up before the old folder is checked: that one may not exist on this machine (of_review on PR 524).
    run_cwd = resume_folder(name, cwd, target, target, log=log, p=p)
    if not os.path.isdir(run_cwd):
        raise MoveError(f"no working directory for session {sid[:8]}: {run_cwd} does not exist here")
    if run_cwd == cwd and not trusted_key(target, cwd):
        raise MoveError(f"folder {cwd} is not trusted in {short(target)}; the owner decides (of ask)", untrusted=cwd)
    ready_position_folder(name, run_cwd, (p or {}).get("_org"), log, dry_run=dry_run)
    try:  # a start folder no account trusts: it resumes where it ran, and the note and the summary say so
        wanted = start_folder(name, cwd, p=p)
    except MoveError:
        wanted = cwd
    untrusted_start = wanted if wanted != cwd and run_cwd == cwd else None
    claimed = claimed if claimed is not None else set()
    own = os.environ.get("HERDR_PANE_ID")
    panes = _herdr("pane", "list")["panes"]
    workspaces, tabs = _herdr("workspace", "list")["workspaces"], _herdr("tab", "list")["tabs"]
    pane = e.get("pane") if any(x.get("pane_id") == e.get("pane") for x in panes) else None
    if pane and (pane in claimed or pane == own or not _shell_only(pane)):
        pane = None  # something else runs there now: a new pane beside it
    saved = (_ASK_MARK.sub("", e.get("workspace") or ""), _ASK_MARK.sub("", e.get("tab") or ""))
    if not pane and all(saved):
        pane = free_pane(panes, workspaces, tabs, saved[0], saved[1], e.get("cwd"), claimed, own)
        if pane and not _shell_only(pane):
            pane = None
    model = e.get("model") or last_model(transcript)
    effort = e.get("effort") or (effort_of(target, model) if model else None)
    bypass = bool(e.get("bypass")) or ran_in_bypass(transcript)
    import of_memory
    mem = e.get("memory_dir") or (of_memory.directory(p) if p and load_policy().get("position_memory") else None)
    work = os.path.join(STATE_DIR, "capacity", "moves", f"{name}-{time.strftime('%Y%m%dT%H%M%SZ', time.gmtime())}-"
                        f"{'carry' if plan.get('kind') == 'carry' else 'reboot'}")
    note_path = os.path.join(work, "note.md")
    carried = plan.get("kind") == "carry"
    prompt = (f"of_capacity carried this session to another machine. Read {note_path} and follow it." if carried else
              f"The Mac restarted, and of_capacity resumed this session. Read {note_path} and follow it.")
    launch = dict(model=model, effort=effort, bypass=bypass, resumed=True, memory_dir=mem, prompt=prompt,
                  deny=deny_for(p, log), tools=tools_for(p, sid, target, log), org=(p or {}).get("_org"), position=p)
    cmd = launch_command(run_cwd, target, sid, name, note_path, write=False, **launch)  # written right before the start
    if home:  # its own workspace; the tab it had there, if it was there (not on the desk)
        ws_label, tab_label = home[0], saved[1] if saved[0] == home[0] and saved[1] else home[1]
    else:
        ws_label, tab_label = saved[0] or "reboot", saved[1] or name
    where = f"pane {pane}" if pane else f"a new pane in {ws_label} / {tab_label}"
    log(f"{name}: resume {sid} on {short(target)} in {where}; {model}, effort {effort}, "
        f"{'bypass' if bypass else 'default'} mode{', own memory' if mem else ''}"
        + (f"; start folder {cwd} -> {run_cwd}" if run_cwd != cwd else ""))
    if pane:
        claimed.add(pane)
    if dry_run:
        log(f"  {cmd}")
        return {"dry_run": True, "command": cmd}
    if not pane:
        cmd_place, follow = place_command(ws_label, tab_label, run_cwd, workspaces, tabs, panes)
        pane = first_pane_id(_herdr(*cmd_place))
        if not pane:
            raise MoveError(f"herdr {' '.join(cmd_place[:2])} returned no pane")
        if follow:
            tab = next((x.get("tab_id") for x in _herdr("pane", "list")["panes"] if x.get("pane_id") == pane), None)
            if tab:
                _herdr("tab", "rename", tab, follow[1])
        time.sleep(1)
    claimed.add(pane)
    if ensure_herdr_integration(target):
        log(f"  herdr's Claude integration installed in {short(target)}")
    if mem and p and load_policy().get("position_memory"):
        seed_memory([p], only=(p.get("_org"), p["name"]), extra_sessions={sid: (p.get("_org"), p["name"])}, log=log)
    os.makedirs(work, mode=0o700, exist_ok=True)
    note = (carry_note(e, account_of(target), ts, plan) if carried else
            reboot_note(e, account_of(target), ts, plan.get("prepared_at"), bool(plan.get("tmp_kept"))))
    source = (transcript_sources or {}).get(transcript, transcript)
    try:
        stopped = stopped_tasks(source, plan["prepared_at"]) if plan.get("prepared_at") else []
    except (OSError, ValueError) as err:
        stopped = []
        log(f"  {name}: scheduled tasks stopped since the plan: not read ({err})")
    if run_cwd != cwd:
        note += (f"\n## Your working folder changed\n\nYour working folder changed from {cwd} to {run_cwd} (your "
                 f"position's start folder). Relative paths, git and the folder's agent rules now refer to the new "
                 f"folder; files you left in the old one are still there.\n")
    elif untrusted_start:
        note += (f"\n## Not in your start folder\n\nYour position's start folder is {untrusted_start}, but no account "
                 f"here trusts it yet, so you resumed in {cwd}. Make no commits there; tell your structure keeper, and "
                 f"once the owner trusts the folder, `of capacity move <you> --restart` takes you there.\n")
    _write_handover_note(note_path, note, stopped, log)
    trust = ("trusted", trusted_key(target, cwd))
    if run_cwd != cwd:  # the trust carried, as a move does
        trust = ensure_trust(target, target, run_cwd)
        log(f"  start folder {run_cwd}: {trust[0]} ({trust[1]})")
    # the freshest copy under the key of the folder it starts in, the others set aside, whether the folder changed or
    # not: `claude --resume` finds a session by that key, and an older copy left there wins (2026-11-22, of_lab carried
    # back from the agent host resumed from the laptop's copy of its 17:12Z close, without its turns on the host)
    if rekey_session(target, sid, folder_key(run_cwd), os.path.join(work, "backup")):
        log(f"  transcript: the freshest copy, under the project of {run_cwd}")
    cmd = launch_command(run_cwd, target, sid, name, note_path, **launch)  # the settings file, now (of_review, PR 516)
    record_launch(sid, e.get("position") or (p or {}).get("name") or name, (p or {}).get("_org"),
                  "of capacity carry restore" if carried else "of capacity reboot restore", log)
    new = start_session(sid, name, run_cwd, target, prompt, lambda: _run_in_pane(pane, cmd),
                        lambda: _pane_lines(pane), lambda k: _herdr("pane", "send-keys", pane, k.lower()),
                        "carry: resume note" if carried else "reboot: resume note", log=log)
    if bypass:
        check_bypass_after_start(pane, log)
    of_events.emit("holder_changed", {"position": e.get("position") or name, "previous_session": sid,
                                      "new_session": new["session"],
                                      "evidence": "of capacity carry restore" if carried else "of capacity reboot restore",
                                      "workplace": {"config_dir": target, "account": account_of(target),
                                                    "runtime": "herdr", "pane": pane, "cwd": run_cwd},
                                      "previous_workplace": {"config_dir": target, "account": account_of(target),
                                                             "runtime": "herdr", "pane": e.get("pane"), "cwd": cwd},
                                      "model": model, "effort": effort,
                                      # ensure_trust carries only from the default account when source and target
                                      # are one (of_review on PR 524: a trust written for the owner shows as such)
                                      "trust": {"state": trust[0], "path": trust[1],
                                                **({"from": os.path.expanduser("~/.claude")}
                                                   if trust[0] == "carried" else {})}},
                   position=e.get("position") or name, session=new["session"])
    try:
        rename_agent(pane, name, new["session"])
    except MoveError as err:
        log(f"  herdr name: not set ({err}); `of apply` sets it")
    log(f"  resumed: pid {new['pid']}, pane {pane}")
    return {"pane": pane, "session": new["session"], "work": work, "cwd": run_cwd,
            **({"untrusted_start": untrusted_start} if untrusted_start else {})}


def stray_holder(e, live_dir, args, started_ms, prepared):
    """Pure: why a live copy of a recorded session is not the one the plan recorded, or None when it is. A copy
    started after `prepare` on another account or without bypass is herdr's own resume (2026-11-10: 38 sessions on
    ~/.claude, from stale transcripts, in auto mode); one started before it is a move the plan does not know."""
    if os.path.realpath(live_dir) != os.path.realpath(e["config_dir"]):
        why = f"instead of {short(e['config_dir'])}"
    elif e.get("bypass") and BYPASS_FLAG not in (args or ""):
        why = "without bypass"
    else:
        return None
    if started_ms and started_ms / 1000 < prepared:
        return f"before the restart was prepared ({why})"
    return f"since {_iso(started_ms / 1000) if started_ms else 'the restart'} ({why})"


def reboot_restore(positions, only=None, dry_run=False, log=print, of_bin=None, plan_path=None, place_of=None,
                   transcript_sources=None):
    """Put /private/tmp back and resume recorded conversations that are down, following any handoffs.
    A session that fails is reported and the rest go on; run it again to retry the failed ones.
    place_of(position) -> (workspace label, tab label): where a position's new pane goes when herdr did not bring
    its pane back (its unit's workspace and its system's tab, as `of spawn` places it); `of apply` tidies after."""
    plan = load_reboot_plan(plan_path)
    if not plan:
        raise MoveError(f"no prepared restart in {short(_reboot_current())}: run `of capacity reboot prepare` first")
    keep = os.path.join(os.path.dirname(plan_path) if plan_path else _reboot_current(), "tmp")
    if os.path.isdir(keep) and not dry_run:
        r = put_back_tree(keep, plan.get("tmp_root") or agent_tmp_root())
        log(f"{plan.get('tmp_root')}: {r['restored']} file(s) put back, {r['there']} were still there")
    by_name = {p["name"]: p for p in positions}
    dirs = config_dirs()
    live = {x["session"]: (d, x) for d in dirs for x in live_sessions(d)}
    entries = [e for e in plan["entries"] if not only or e["name"] in only or (e.get("position") or "") in only]
    carry = plan.get("kind") == "carry"
    by_session = {e["session"]: e for e in (entries if carry else plan["entries"])}
    # Carry's selection also excludes entries that failed its account and organization checks.
    excluded = {e["session"] for e in plan["entries"]} - by_session.keys() if carry else set()
    handoffs, places = {}, {}
    for e in entries:
        if followed := continuation(dirs, e["session"]):
            handoffs[e["session"]] = followed
            successor, _, resolved = followed
            if resolved and (successor not in places or (e.get("pane") and not places[successor].get("pane"))):
                places[successor] = e  # The successor may appear earlier in the plan.
    prepared = calendar.timegm(time.strptime(plan["prepared_at"][:19], "%Y-%m-%dT%H:%M:%S"))
    ts, done, claimed, handled = _iso(time.time()), [], set(), set()
    for e in entries:
        if followed := handoffs.get(e["session"]):
            successor, evidence, resolved = followed
            detail = f"session {e['session'][:8]} continued in {successor[:8]} ({evidence[0]})"
            if not resolved:
                reason = f"{detail}; continuation unresolved at {successor}"
                log(f"{e['name']}: NOT resumed: {reason}")
                done.append((e["name"], "failed", reason))
                continue
            if successor in excluded:
                reason = f"{detail}; successor is outside the selected carry entries"
                log(f"{e['name']}: NOT resumed: {reason}")
                done.append((e["name"], "failed", reason))
                continue
            log(f"{e['name']}: {detail}; {successor[:8]} is resumed instead")
            done.append((e["name"], "continued", successor))
            e = by_session.get(successor) or dict(e, session=successor)
        if source := places.get(e["session"]):
            if e["session"] in handled:
                continue
            handled.add(e["session"])
            if not e.get("pane"):
                e = dict(e, **{k: source[k] for k in ("pane", "workspace", "tab") if source.get(k)})
            if not e.get("position") and source.get("position"):
                e = dict(e, position=source["position"])   # the daemon's own entry names no position: it is the pane's
        if e["session"] in live and carry:  # A carry leaves the original running, which may be the one already here.
            d, _ = live[e["session"]]
            log(f"{e['name']}: session {e['session'][:8]} already runs here on {short(d)}; left alone")
            done.append((e["name"], "running", None))
            continue
        if e["session"] in live:
            d, x = live[e["session"]]
            why = stray_holder(e, d, proc_args(x["pid"]), x.get("started"), prepared)
            if why is None:
                log(f"{e['name']}: already running")
                done.append((e["name"], "running", None))
                continue
            if why.startswith("before"):
                log(f"{e['name']}: runs on {short(d)} {why}; left alone (the plan is older than it)")
                done.append((e["name"], "running", None))
                continue
            log(f"{e['name']}: runs on {short(d)} {why}: stopped, to resume as it ran")
            if not dry_run:
                try:
                    os.kill(int(x["pid"]), 15)
                except OSError:
                    pass
                if not _wait(lambda: not _alive(int(x["pid"])), 30, step=1):
                    log(f"{e['name']}: NOT resumed: pid {x['pid']} did not exit")
                    done.append((e["name"], "failed", f"pid {x['pid']} did not exit"))
                    continue
                time.sleep(1)
        try:
            p = by_name.get(e.get("position") or "")
            r = _restore_one(e, p, plan, ts, log=log, dry_run=dry_run, home=place_of(p) if p and place_of else None,
                             claimed=claimed, transcript_sources=transcript_sources)
            done.append((e["name"], "dry run" if dry_run else "resumed", r))
        except MoveError as err:
            log(f"{e['name']}: NOT resumed: {err}")
            done.append((e["name"], "failed", str(err)))
    if of_bin and not dry_run:
        run_of_apply(of_bin, log, timeout=180)
    failed = [n for n, s, _ in done if s == "failed"]
    if not dry_run:
        of_events.emit("capacity_carry_restored" if carry else "capacity_reboot_restored",
                       {"resumed": sum(1 for _, s, _ in done if s == "resumed"), "failed": failed}, position=actor())
        if not failed and not only and plan_path is None:  # a restart's own plan; a carry bundle stays as it is
            if plan.get("herdr_resume_before") is not False and "herdr_resume_before" in plan:
                set_herdr_resume(True, log=log)
                log("herdr: resume_agents_on_restore back on")
            os.replace(_reboot_current(), os.path.join(REBOOT_DIR, f"done-{time.strftime('%Y%m%dT%H%M%SZ', time.gmtime())}"))
    log(f"{sum(1 for _, s, _ in done if s == 'resumed')} resumed, {sum(1 for _, s, _ in done if s == 'running')} "
        f"already running, {sum(1 for _, s, _ in done if s == 'continued')} continued, "
        f"{len(failed)} failed{': ' + ', '.join(failed) if failed else ''}")
    away = [f"{n} ({r['cwd']}, start folder {r['untrusted_start']})" for n, st, r in done
            if st == "resumed" and isinstance(r, dict) and r.get("untrusted_start")]
    if away:  # of_review on PR 524: the live checkout, the hand-over's incident, said only in the log above
        log(f"NOT in their start folder, which no account here trusts: {', '.join(away)}")
    return done


# ------------------------------------------------------------ credentials (broker step 2: inventory)
#
# docs/capacity.md "Credential broker". The inventory holds names, accounts, dates and fingerprints, never a
# value. A login is a config dir signed in by /login. A token (setup-token, API key, Codex auth file) enters by
# `of capacity creds --adopt`: its owner pipes it in on stdin, or gives the fingerprint, and only the first 12
# hex digits of its SHA-256 are kept.

CRED_KINDS = ("setup_token", "api_key", "codex_auth")


def fingerprint(value):
    import hashlib
    return hashlib.sha256(value.strip().encode()).hexdigest()[:12]


def login_rows(dirs=None):
    """One row per config dir: account, plan and rate tier, from the config's oauthAccount (no secrets)."""
    out = []
    for d in dirs if dirs is not None else config_dirs():
        try:
            with open(account_file(d)) as fh:
                oa = json.load(fh).get("oauthAccount") or {}
        except Exception:
            oa = {}
        out.append({"kind": "login", "name": short(d), "account": oa.get("emailAddress"),
                    "plan": oa.get("planDisplayName") or oa.get("organizationType"),
                    "tier": oa.get("organizationRateLimitTier"), "fingerprint": None, "expires_at": None})
    return out


def token_rows(events):
    """Tokens from of.credential_adopted / _minted / _retired events (oldest first), the last word per fingerprint."""
    rows = {}
    for name, p in events:
        fp = p.get("fingerprint")
        if not fp:
            continue
        if name == "of.credential_retired":
            rows.pop(fp, None)
            continue
        rows[fp] = {"kind": p.get("kind"), "name": p.get("name"), "account": p.get("account"), "plan": None,
                    "tier": None, "fingerprint": fp, "expires_at": p.get("expires_at"),
                    "consumer": p.get("consumer"), "since": p.get("at")}
    return list(rows.values())


def creds(conn=None):
    import of_store
    conn = conn or of_store.connect()
    ev = [(n, json.loads(pl or "{}")) for n, pl in conn.execute(
        "SELECT name, payload FROM event WHERE name IN ('of.credential_adopted', 'of.credential_minted', "
        "'of.credential_retired') ORDER BY ts")]
    return login_rows() + token_rows(ev)


def adopt(name, kind, account, expires_at=None, value=None, fp=None, consumer=None):
    """Record a token that exists outside the broker, by fingerprint. `value` (from stdin) is hashed and dropped."""
    if kind not in CRED_KINDS:
        raise MoveError(f"kind must be one of {', '.join(CRED_KINDS)}")
    if bool(value) == bool(fp):
        raise MoveError("give the token on stdin (--from-stdin) or its --fingerprint, not both")
    fp = fingerprint(value) if value else fp.lower()[:12]
    if not _re.fullmatch(r"[0-9a-f]{12}", fp):
        raise MoveError("a fingerprint is the first 12 hex digits of the token's SHA-256")
    payload = {"name": name, "kind": kind, "account": account, "fingerprint": fp, "expires_at": expires_at,
               "consumer": consumer, "at": _iso(time.time())}
    of_events.emit("credential_adopted", payload, position=actor(),
                   session=os.environ.get("CLAUDE_CODE_SESSION_ID"))
    return payload


def store_secret(name, kind, account, consumer=None, read=None, interactive=None, put=None):
    """The founder pastes a value he created elsewhere (a Console API key) into a hidden prompt, in his own terminal;
    it goes straight to the vault by the service account, and only its fingerprint is recorded. Refuses to run from
    automation or an agent's pane, like vault_setup."""
    interactive = sys.stdin.isatty() if interactive is None else interactive
    if os.environ.get("OF_AUTOMATION") or os.environ.get("HERDR_PANE_ID") or not interactive:
        raise MoveError("run this yourself in a normal terminal tab: you paste the value into a hidden prompt")
    if kind not in CRED_KINDS:
        raise MoveError(f"kind must be one of {', '.join(CRED_KINDS)}")
    if read is None:
        import getpass
        read = lambda: getpass.getpass(f"Paste the {kind} for {name} (hidden), then Enter: ")  # noqa: E731
    value = (read() or "").strip()
    if len(value) < 20:
        raise MoveError("nothing usable was pasted; nothing stored")
    fp = fingerprint(value)
    item = (put or vault_put)(f"{kind} {name}", value, {"account": account, "kind": kind, "fingerprint": fp,
                                                         "consumer": consumer})
    rec = {"name": name, "kind": kind, "account": account, "fingerprint": fp, "vault_item": item, "consumer": consumer,
           "at": _iso(time.time())}
    of_events.emit("credential_adopted", rec, position=actor())
    return rec


def format_creds(rows):
    out = [f"{'kind':<12} {'name':<26} {'account':<38} {'plan':<7} {'fingerprint':<13} {'expires':<11} consumer"]
    for r in rows:
        out.append(f"{r['kind']:<12} {(r.get('name') or '-')[:26]:<26} {(r.get('account') or '?')[:38]:<38} "
                   f"{(r.get('plan') or '-')[:7]:<7} {(r.get('fingerprint') or '-'):<13} "
                   f"{(r.get('expires_at') or '-')[:10]:<11} {r.get('consumer') or '-'}")
    return "\n".join(out)


# ------------------------------------------------------------ broker step 3: the vault, by the service account only
#
# docs/capacity.md "Store". `op` runs only with OP_SERVICE_ACCOUNT_TOKEN from the mode-600 file, so it never
# reaches the founder's 1Password app (AGENTS.md). A value goes in and out on stdin/stdout, never on a command
# line. This committed module is the only reader of that file (RFC 0003 §1a: only committed scripts read it).

VAULT = "OF Capacity"
SA_TOKEN_FILE = os.path.expanduser("~/.config/of/capacity/op-sa.token")


def _op_env(path=None):
    path = path or SA_TOKEN_FILE
    if not os.path.isfile(path):
        raise MoveError(f"no service-account token at {path}: the founder's one-line vault task is not done yet")
    if os.stat(path).st_mode & 0o077:
        raise MoveError(f"{path} is readable by others: it must be mode 600")
    with open(path) as fh:
        tok = fh.read().strip()
    env = {k: v for k, v in os.environ.items() if not k.startswith(("OP_", "HERDR_"))}
    env.update(OP_SERVICE_ACCOUNT_TOKEN=tok, OP_BIOMETRIC_UNLOCK_ENABLED="false", SSH_AUTH_SOCK="", OF_AUTOMATION="1")
    return env


def op(*args, stdin=None, run=subprocess.run, token_file=None):
    out = run(["op", *args], input=stdin, capture_output=True, text=True, env=_op_env(token_file), timeout=60)
    if out.returncode != 0:
        raise MoveError(f"op {' '.join(args[:2])}: {(out.stderr or '').strip()[:200]}")
    return out.stdout


OP_ACCOUNT = None  # bin/of passes it on; the account is capacity.yaml `op_account` (vault_account)


def vault_account(policy=None):
    """The 1Password account (its sign-in address) that holds the vault: capacity.yaml `op_account`, the owner's
    business account, never his personal one."""
    return str((policy if policy is not None else load_policy()).get("op_account") or "").strip() or None


def vault_setup(op_account=None, run=subprocess.run, interactive=None):
    """The founder's one act for the vault, run by him in his own terminal: create "OF Capacity" and the service
    account of-capacity (read and write on that vault only), its token written straight to the mode-600 file.
    It uses his own `op` session (Touch ID), so it refuses to run from automation or an agent's pane."""
    interactive = sys.stdin.isatty() if interactive is None else interactive
    if os.environ.get("OF_AUTOMATION") or os.environ.get("HERDR_PANE_ID") or not interactive:
        raise MoveError("run this yourself in a normal terminal tab: it uses your own 1Password (Touch ID)")
    folder = os.path.dirname(SA_TOKEN_FILE)
    os.makedirs(folder, mode=0o700, exist_ok=True)
    os.chmod(folder, 0o700)
    if os.path.exists(SA_TOKEN_FILE):
        raise MoveError(f"{SA_TOKEN_FILE} exists already: the vault is set up (check: of capacity vault)")
    op_account = op_account or vault_account()
    if not op_account:
        raise MoveError("name the 1Password account that holds the vault: capacity.yaml op_account "
                        "(its sign-in address, for example acme.1password.com)")
    have = run(["op", "vault", "get", VAULT, "--account", op_account], capture_output=True, text=True)
    if have.returncode != 0:
        made = run(["op", "vault", "create", VAULT, "--account", op_account], capture_output=True, text=True)
        if made.returncode != 0:
            raise MoveError(f"op vault create: {(made.stderr or '').strip()[:200]}")
    sa = run(["op", "service-account", "create", "of-capacity", "--account", op_account,
              "--vault", f"{VAULT}:read_items,write_items", "--raw"], capture_output=True, text=True)
    if sa.returncode != 0 or not sa.stdout.strip():
        raise MoveError(f"op service-account create: {(sa.stderr or '').strip()[:200]}")
    with open(os.open(SA_TOKEN_FILE, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as fh:
        fh.write(sa.stdout.strip() + "\n")
    return SA_TOKEN_FILE


def vault_check(run=subprocess.run, token_file=None):
    """The service account sees exactly one vault, OF Capacity."""
    who = json.loads(op("whoami", "--format", "json", run=run, token_file=token_file) or "{}")
    vaults = [v.get("name") for v in json.loads(op("vault", "list", "--format", "json", run=run,
                                                    token_file=token_file) or "[]")]
    sa = str(who.get("user_type") or who.get("type") or "").upper() == "SERVICE_ACCOUNT"
    return {"service_account": sa, "vaults": vaults, "ok": sa and vaults == [VAULT]}


def vault_put(title, value, fields, run=subprocess.run, token_file=None):
    """Create one item: the value as a concealed field (on stdin), the rest as text. Returns the item id."""
    item = {"title": title, "category": "API_CREDENTIAL",
            "fields": [{"id": "credential", "label": "credential", "type": "CONCEALED", "value": value}]
            + [{"label": k, "type": "STRING", "value": str(v)} for k, v in fields.items() if v is not None]}
    out = op("item", "create", "--vault", VAULT, "--format", "json", "-", stdin=json.dumps(item), run=run,
             token_file=token_file)
    return json.loads(out).get("id")


def vault_read(item_id, run=subprocess.run, token_file=None):
    """A value, for the broker to pipe into an owner's install script; never printed."""
    return op("read", f"op://{VAULT}/{item_id}/credential", run=run, token_file=token_file).strip()


# ------------------------------------------------------------ broker step 4: minting a setup-token
#
# The founder's one act is the browser's Authorize. `claude setup-token` runs under a pseudo-terminal; its token is
# taken from the output and never shown. A setup-token cannot say whose it is, and the browser may be signed in to
# another account, so a probe with the token alone (an empty config dir) must show the same window resets as the
# account's own probe. Only then is it stored.

TOKEN_RE = _re.compile(r"sk-ant-oat01-[A-Za-z0-9_\-]{20,}")
SETUP_TOKEN_TIMEOUT_S = 600


def capture_token(text):
    """The setup-token in a terminal transcript (ANSI and line wraps removed), or None."""
    plain = ANSI.sub("", text or "").replace("\r", "")
    joined = _re.sub(r"\n(?=[A-Za-z0-9_\-])", "", plain)  # a long token may wrap at the terminal's width
    m = TOKEN_RE.search(joined) or TOKEN_RE.search(plain)
    return m.group(0) if m else None


def same_account(mine, theirs):
    """Two probe readings are one account when every window both report resets at the same time."""
    a, b = (mine or {}).get("windows") or {}, (theirs or {}).get("windows") or {}
    common = [w for w in ("seven_day", "five_hour")
              if (a.get(w) or {}).get("resets_at") and (b.get(w) or {}).get("resets_at")]
    return bool(common) and all(a[w]["resets_at"] == b[w]["resets_at"] for w in common)


def _setup_token_pty(d, log=print, timeout=SETUP_TOKEN_TIMEOUT_S):
    """Run `claude setup-token` for config dir `d` under a pseudo-terminal; return the token, never printing it."""
    import pty
    import select
    master, slave = pty.openpty()
    cwd = of_events.model_cwd()  # outside OF's state folder, as the probes (of_platform, message 01a20515-b293)
    proc = subprocess.Popen([claude_bin(), "setup-token"], stdin=slave, stdout=slave, stderr=slave, env=probe_env(d),
                            cwd=cwd, close_fds=True)
    os.close(slave)
    buf, end, said, last = "", time.time() + timeout, False, time.time()
    try:
        while time.time() < end:
            r, _, _ = select.select([master], [], [], 0.5)
            if r:
                try:
                    chunk = os.read(master, 4096).decode("utf-8", "replace")
                except OSError:
                    break
                buf, last = buf + chunk, time.time()
                if not said and "http" in buf:
                    log(f"  {short(d)}: the browser is open; check that the page shows {account_of(d)}, then Authorize")
                    said = True
            elif proc.poll() is not None:
                break
            if capture_token(buf) and time.time() - last > 1.5:
                break  # the token is complete once the output has been quiet for 1.5 s (it may come in chunks)
        return capture_token(buf)
    finally:
        if proc.poll() is None:
            proc.terminate()
        os.close(master)


def token_probe(token, runner=subprocess.run):
    """A probe that can only authenticate by `token`: an empty config dir, CLAUDE_CODE_OAUTH_TOKEN set."""
    import tempfile
    with tempfile.TemporaryDirectory(dir=of_events.model_cwd()) as empty:  # outside the state folder (as probe)
        env = probe_env(empty)
        env["CLAUDE_CODE_OAUTH_TOKEN"] = token
        env.pop("ANTHROPIC_API_KEY", None)
        out = runner(probe_command(), cwd=empty, env=env, capture_output=True, text=True, timeout=PROBE_TIMEOUT_S)
        return parse_probe(out.stdout.splitlines(), out.stderr, out.returncode)


def mint(d, log=print, spawn=None, probe_fn=None, token_probe_fn=None, put=None, now=None):
    """Mint, check and store one setup-token for config dir `d`; returns its record (no value)."""
    d = os.path.expanduser(d)
    now = now or time.time()
    account = account_of(d)
    if not account:
        raise MoveError(f"{short(d)} is not signed in")
    token = (spawn or _setup_token_pty)(d, log)
    if not token:
        raise MoveError(f"{short(d)}: no token came back (was Authorize clicked?)")
    fp = fingerprint(token)
    mine, theirs = (probe_fn or probe)(d), (token_probe_fn or token_probe)(token)
    if not same_account(mine, theirs):
        raise MoveError(f"{short(d)}: the new token (fingerprint {fp}) is not {account}'s: its windows differ, so the "
                        f"browser was signed in to another account. Nothing stored. Revoke it at "
                        f"claude.ai/settings/claude-code (minted {_iso(now)[:16]}) and sign the browser in as {account}")
    expires = time.strftime("%Y-%m-%d", time.gmtime(now + 365 * 86400))
    item = (put or vault_put)(f"setup-token {account} {_iso(now)[:10]}", token,
                              {"account": account, "kind": "setup_token", "fingerprint": fp, "expires_at": expires})
    rec = {"name": f"setup-token {account}", "kind": "setup_token", "account": account, "fingerprint": fp,
           "expires_at": expires, "vault_item": item, "at": _iso(now)}
    of_events.emit("credential_minted", rec, position=actor())
    log(f"  {short(d)}: minted and stored, fingerprint {fp}, expires {expires}")
    return rec


def due_accounts(rows, now=None, days=7):
    """Logins with no setup-token, or with one that expires within `days`."""
    now = now or time.time()
    soon = time.strftime("%Y-%m-%d", time.gmtime(now + days * 86400))
    have = {r["account"] for r in rows if r["kind"] == "setup_token" and (r.get("expires_at") or "9999") > soon}
    return [r for r in rows if r["kind"] == "login" and r.get("account") and r["account"] not in have]


# ------------------------------------------------------------ loops: babysitting (RFC 0005 §8 step 5)
#
# docs/capacity.md "Loops". Babysitting = a response whose tool calls are all runner commands or monitor
# handling, or any response in a turn woken by a monitor or background-task notification. Its cost is mostly the
# doer's context re-read on every wake-up, so the lever is a small-context babysitter, not a model switch.

MODEL_PRICES = {  # $ per million tokens at list: input, output, cache write 5 min, cache write 1 h, cache read
    "claude-opus-5-5": (4, 20, 5, 8, .20), "claude-fable-5-1": (10, 50, 12.5, 20, .25),
    "claude-sonnet-5-5": (2, 10, 2.5, 4, .20), "claude-haiku-5-5": (.10, .50, .125, .20, .01),
    "claude-opus-4-8": (5, 25, 6.25, 10, .50)}
RUNNER_BASE = r"\bkubectl\b"  # an organization adds its own wrappers and names: capacity.yaml `runner_commands`


def runner_cmd(policy=None):
    """Runner commands: kubectl, plus capacity.yaml `runner_commands` (regex fragments, for example kx\\.sh or
    -n <namespace>\\b)."""
    extra = [str(x) for x in ((policy if policy is not None else load_policy()).get("runner_commands") or [])]
    return _re.compile("|".join([RUNNER_BASE] + extra))


MONITOR_TOOLS = {"Monitor", "TaskStop", "TaskOutput", "BashOutput", "KillShell"}
BABYSITTER_CONTEXT = 30_000  # tokens a small babysitter re-reads per response
BABYSIT_MODEL = "claude-sonnet-5-5"


def model_usd(model, u, prices=None):
    p = (prices or MODEL_PRICES).get(model)
    if not p:
        return 0.0
    cc = u.get("cache_creation") or {}
    w1 = cc.get("ephemeral_1h_input_tokens", 0) if cc else u.get("cache_creation_input_tokens", 0)
    w5 = cc.get("ephemeral_5m_input_tokens", 0)
    return (u.get("input_tokens", 0) * p[0] + u.get("output_tokens", 0) * p[1] + w5 * p[2] + w1 * p[3]
            + u.get("cache_read_input_tokens", 0) * p[4]) / 1e6


def babysit_measure(paths, since, until, babysit_model=BABYSIT_MODEL, policy=None):
    """Spend and babysitting share of one session's transcripts (main and subagents) in [since, until)."""
    msgs = {}
    runner = runner_cmd(policy)
    for path in paths:
        turn = "prompt"
        try:
            fh = open(path, errors="replace")
        except OSError:
            continue
        with fh:
            for ln in fh:
                try:
                    r = json.loads(ln)
                except ValueError:
                    continue
                m = r.get("message") or {}
                if r.get("type") == "user":
                    c = m.get("content")
                    if isinstance(c, str):
                        txt, result = c, False
                    else:
                        c = c if isinstance(c, list) else []
                        txt = " ".join(x.get("text", "") for x in c if isinstance(x, dict) and x.get("type") == "text")
                        result = any(isinstance(x, dict) and x.get("type") == "tool_result" for x in c)
                    if not result and txt.strip():
                        turn = "monitor" if "<task-notification>" in txt else "prompt"
                    continue
                ts = r.get("timestamp") or ""
                if r.get("type") != "assistant" or not m.get("id") or not (since <= ts[:len(since)] and ts < until):
                    continue
                e = msgs.setdefault(m["id"], {"model": m.get("model"), "usage": m.get("usage") or {}, "tools": [],
                                              "turn": turn, "seen": set()})
                for x in m.get("content") or []:
                    if isinstance(x, dict) and x.get("type") == "tool_use":
                        n = x.get("name")
                        cmd = (x.get("input") or {}).get("command", "") if n == "Bash" else ""
                        key = x.get("id") or (n, cmd)
                        if key in e["seen"]:
                            continue  # the same block written twice
                        e["seen"].add(key)
                        e["tools"].append("runner" if n == "Bash" and runner.search(cmd or "")
                                          else "monitor" if n in MONITOR_TOOLS else n)
    out = {"responses": len(msgs), "usd": 0.0, "babysit_usd": 0.0, "monitor_turn_usd": 0.0, "runner_only_usd": 0.0,
           "runner_commands": 0, "monitor_calls": 0, "by_model": {}, "babysit_by_model": {},
           "same_context_estimate_usd": 0.0, "small_context_estimate_usd": 0.0}
    sp = MODEL_PRICES[babysit_model]
    for mid, e in msgs.items():
        u, c = e["usage"], model_usd(e["model"], e["usage"])
        out["usd"] += c
        out["by_model"][e["model"]] = out["by_model"].get(e["model"], 0.0) + c
        out["runner_commands"] += e["tools"].count("runner")
        out["monitor_calls"] += e["tools"].count("monitor")
        runner_only = bool(e["tools"]) and all(t in ("runner", "monitor") for t in e["tools"])
        if runner_only:
            out["runner_only_usd"] += c
        if e["turn"] == "monitor":
            out["monitor_turn_usd"] += c
        if runner_only or e["turn"] == "monitor":
            out["babysit_usd"] += c
            out["babysit_by_model"][e["model"]] = out["babysit_by_model"].get(e["model"], 0.0) + c
            out["same_context_estimate_usd"] += model_usd(babysit_model, u)
            out["small_context_estimate_usd"] += (u.get("input_tokens", 0) * sp[0] + u.get("output_tokens", 0) * sp[1]
                                                  + BABYSITTER_CONTEXT * sp[4]) / 1e6
    for k in ("by_model", "babysit_by_model"):
        out[k] = {m: round(v, 6) for m, v in out[k].items()}
    return out


LOOP_COST_SETTLE_S = 3600  # a session's records reach the store at its Stop: cost a run an hour after it ends
LOOP_COST_WINDOW_S = 14 * 86400  # runs ended in the last two weeks; an older one was costed by an earlier tick


def loop_costs(conn, now, emit=None):
    """For each of.loop_run without an of.loop_cost (RFC 0005 §5 "cost per cycle"): the recording session's spend
    from the run's start (started_at, else queued_at) to its end, each response once by message.id, subagents
    included, at list price. No start: usd None (unknown, never zero). Returns the number of costs written."""
    import of_loop
    emit = emit or (lambda k, p: of_events.emit(k, p, position=actor()))
    # a window, not the whole log (the founder, 2026-11-14, through of_conductor msg 01a1d68e-8ef9): a run is costed
    # an hour after it ends, so its cost is never older than the run, and one window bounds both reads
    since = _iso(now - LOOP_COST_WINDOW_S)
    done = {json.loads(p or "{}").get("run") for (p,) in conn.execute(
        "SELECT payload FROM event WHERE name = 'of.loop_cost' AND ts >= ?", (since,))}
    n = 0
    for eid, ts, sid, pl in conn.execute("SELECT event_id, ts, session_id, payload FROM event WHERE name = 'of.loop_run' "
                                         "AND ts >= ? ORDER BY ts", (since,)).fetchall():
        p = json.loads(pl or "{}")
        if of_loop.is_locate(p):  # `of loop locate` on an earlier run, not a run (PR 199, of_review)
            continue
        run = p.get("run") or eid
        end = p.get("ended_at") or ts
        if run in done or not sid or now - (_ts(end) or now) < LOOP_COST_SETTLE_S:
            continue
        start = p.get("started_at") or p.get("queued_at")
        rec = {"work": p.get("work"), "run": run, "rung": p.get("rung"), "hypothesis": p.get("hypothesis"),
               "session": sid, "from": start, "to": end, "usd": None, "fresh_tokens": None, "responses": None,
               "by_model": {}}
        if start:
            by, usd, fresh, k = {}, 0.0, 0, 0
            for model, i, o, w5, w1, w, cr in conn.execute(
                    "SELECT max(model), max(input_tokens), max(output_tokens), max(cache_write_5m_tokens), "
                    "max(cache_write_1h_tokens), max(cache_write_tokens), max(cache_read_tokens) FROM transcript_own "
                    "WHERE session_id = ? AND type = 'assistant' AND timestamp >= ? AND timestamp < ? "
                    "AND message_id IS NOT NULL GROUP BY message_id", (sid, start, end)):
                w1 = w1 or (0 if w5 else (w or 0))
                c = model_usd(model, {"input_tokens": i or 0, "output_tokens": o or 0, "cache_read_input_tokens": cr or 0,
                                      "cache_creation": {"ephemeral_5m_input_tokens": w5 or 0,
                                                         "ephemeral_1h_input_tokens": w1}})
                usd, fresh, k = usd + c, fresh + (i or 0) + (o or 0) + (w5 or 0) + w1, k + 1
                by[model] = round(by.get(model, 0.0) + c, 6)
            rec.update(usd=round(usd, 6), fresh_tokens=fresh, responses=k, by_model=by)
        emit("loop_cost", rec)
        done.add(run)
        n += 1
    return n


def session_paths_for(sid):
    """The fullest copy of a session's transcript (it may exist on several accounts) and its subagents."""
    hits = [p for d in config_dirs() for p in glob.glob(os.path.join(d, "projects", "*", f"{sid}*.jsonl"))]
    if not hits:
        return []
    main = max(hits, key=os.path.getsize)
    return [main] + glob.glob(os.path.join(main[:-6], "subagents", "*.jsonl"))


# ------------------------------------------------------------ plan, watch

THROUGHPUT_ORDER = {"raise": 0, "sustain": 1, "coordinate": 2, "measure": 3, "expense": 4}


def exhausted(row):
    return bool(row.get("logged_in")) and (row.get("status") == "rejected" or any(
        (w.get("utilization") or 0) >= 100 for w in (row.get("windows") or {}).values()))


def plan(rows, positions, sessions=None):
    """For every account past a threshold with positions on it: the target with the most headroom and
    the order to move them in. Production (throughput `raise`, then `sustain`) first, then parked, then
    finished positions; busy holders after the rest (they move between turns). Returns [{from, to, position, status, command}]."""
    by_name = {p["name"]: p for p in positions}
    out = []
    for r in rows:
        if not r.get("positions") or not (over_threshold(r) or exhausted(r)):
            continue
        t = best_target(rows, exclude=r["config_dir"])
        busy = {x.get("session") for x in (sessions or {}).get(r["config_dir"], []) if x.get("status") == "busy"}

        pol = load_policy()

        def key(n):
            p = by_name.get(n) or {}
            sess = ((p.get("holder") or {}).get("session") or "").strip()
            return (sess in busy, {"parked": 1, "finished": 2}.get(p.get("status"), 0),
                    priority_tier(p, pol), THROUGHPUT_ORDER.get(p.get("throughput"), 5), n)
        docs = tool_docs()
        all_docs = tool_docs_all() if r["positions"] else {}
        for n in sorted(r["positions"], key=key):
            p = by_name.get(n) or {}
            sess = ((p.get("holder") or {}).get("session") or "").strip()
            tp, unsigned = t, []
            used = {x for x in tools_used(find_transcript(r["config_dir"], sess) or "") if x.startswith("plugin:")} \
                - held_back(n, all_docs) if sess else set()

            def gone(d, n=n, used=used):  # plugins it used and bound tools not signed in there (docs/tools.md §5)
                return (sorted(x.split("#", 1)[0] for x in lacking(needs_with_labels(used, granted_labels(n, docs)),
                                                                      account_tools(None, with_labels(plugins_ready(d), d))))
                        if used else []) + \
                    [i for i, _ in (missing_signins(n, d, docs) if docs else [])]
            if t and gone(t["config_dir"]):
                unsigned = gone(t["config_dir"])
                tp = best_target(rows, exclude=r["config_dir"], ok=lambda d, gone=gone: not gone(d))
            out.append({"from": r["config_dir"], "to": tp["config_dir"] if tp else None, "position": n,
                        "org": p.get("_org"), "throughput": p.get("throughput"), "status": p.get("status"),
                        "busy": sess in busy, **({"not_signed_in": {t["config_dir"]: unsigned}} if unsigned else {}),
                        "command": f"of capacity move {n} --to {short(tp['config_dir'])}" if tp else None})
    return out


def proposals(rows, proposed, now=None, policy=None):
    """Accounts past a threshold, with positions on them, not yet proposed for this window and reset.
    `proposed` is the set of keys already asked; returns [(key, row, reason, target)]. A 5-hour window that reopens
    within relief_wait_min is not asked about: it reopens on its own, and the balancer waits it out (2026-11-07:
    two such asks reached the founder and were stale within minutes)."""
    now = now or time.time()
    wait_s = (policy or load_policy()).get("relief_wait_min", 90) * 60
    out = []
    for r in rows:
        why = over_threshold(r)
        if not why or not r.get("positions"):
            continue
        w = why.split()[0]
        resets_at = ((r.get("windows") or {}).get(w) or {}).get("resets_at")
        reset = _ts(resets_at or "")
        if w == "five_hour" and reset and reset - now <= wait_s:
            continue
        k = of_events.stable_id("capacity_threshold", r.get("account") or r["config_dir"], w, resets_at)
        if k in proposed or f"{r['config_dir']}|{w}|{resets_at}" in proposed:  # older local cache
            continue
        out.append((k, r, why, best_target(rows, exclude=r["config_dir"])))
    return out


def ask_text(row, why, target):
    w = why.split()[0]
    reset = _local(((row.get("windows") or {}).get(w) or {}).get("resets_at"), True)
    names = row.get("positions") or []
    by_org = row.get("by_org") or {}
    who = "; ".join(f"{o}: {len(ns)}" for o, ns in sorted(by_org.items())) if by_org else ", ".join(names)
    from of_locale import tr
    t = (tr("Most headroom: {dir} ({account}, {free}% free).", dir=short(target["config_dir"]),
            account=target.get("account"), free=headroom(target))
         if target else tr("No other logged-in account has headroom."))
    parts = why.split()
    window = {"five_hour": tr("5-hour window|spent of"), "seven_day": tr("week|spent of")}.get(w, w)
    return tr("Move the positions off the account {dir} ({account}) to another one? It has spent {used} of its "
              "{window} (threshold {limit}), reset {reset}; when the limit runs out, its positions stop in the middle "
              "of their work. Positions on it: {n} ({who}). {target} A move happens between turns, in the same pane, "
              "with its context; the order: `of capacity plan`.",
              dir=short(row["config_dir"]), account=row.get("account"), used=parts[1] if len(parts) > 1 else "?",
              window=window, limit=parts[-1], reset=reset, n=len(names), who=who, target=t)


def stuck_task(position, err):
    """The owner's task when a failed move could not put a pane back (MoveError.stuck)."""
    from of_locale import tr
    pane = _re.search(r"\((w[^)]*|zellij [^)]*)\)", str(err))
    where = pane.group(1) if pane else tr("its pane")
    return tr("Close the exit dialog in the pane of {position} ({where})\n"
              "The balancer of_capacity was moving {position} to another account, its exit did not finish, and it "
              "could not close Claude Code's dialog \"Background work is running\". While the dialog is open the "
              "position stands still, and messages typed into its pane are lost.\n"
              "1. `of go {position}`.\n"
              "2. In the dialog press Esc or choose \"3. Stay\". Do not choose \"Move to background and exit\": the "
              "session would go to the background without a pane.\n"
              "3. Tell of_capacity it is done; it checks the pane and finishes the move later.",
              position=position, where=where)


def watch(positions, ask, log=print, policy=None, **kw):
    """The `of pulse` hook: read capacity (probing at most every PROBE_EVERY_MIN minutes) and ask the
    owner once per account, window and reset when a position's account passes a threshold, with the balancer off
    (the owner moves them by hand). With it on (`auto`), never. While another account has room, relief moves the
    positions (2026-11-14: the founder answered three such asks with "is it everywhere?" and "no longer
    relevant?"). With none, the pool question asks the one decision left, money (2026-11-20: two cards asked him to
    move sessions to an account with 0% free). A contour whose capacity.yaml says
    `account_cards: false` reads capacity and files none: with every account shared by two contours, an account's
    card comes from one balancer only (of_architect, message 01a1f0ab-c6bc, docs/contours.md)."""
    rows = status(positions, **kw)
    if (policy or load_policy()).get("account_cards") is False:
        return []
    auto = (policy or load_policy()).get("auto")
    cache = load_cache()
    done = set(cache.get("_proposed") or [])
    asked = []
    for k, r, why, t in proposals(rows, done, now=kw.get("now"), policy=policy):
        if auto:
            # With the balancer on there is nothing per account to decide. Where another account has room, relief
            # moves the positions. Where none has, the pool question (pool_numbers, once per 5-hour window) asks the
            # one thing left, money. 2026-11-20: two cards asked the founder to move sessions "to the account with
            # the most headroom: 0% free" (OF-183, OF-184), beside the pool question.
            continue
        if k in done:
            continue
        try:
            if of_events._conn().execute("SELECT 1 FROM event WHERE event_id = ?", (k,)).fetchone():
                continue
        except (OSError, sqlite3.Error) as e:
            log(f"capacity: threshold card lookup failed ({e}), filing with its fixed ID")
        ask(ask_text(r, why, t), event_id=k)
        done.add(k)
        asked.append(k)
        log(f"capacity: asked the owner about {short(r['config_dir'])} ({why})")
    if asked:
        cache = load_cache()
        cache["_proposed"] = sorted(done)
        save_cache(cache)
    return asked


# ------------------------------------------------------------------ close
#
# A closure is confirmed only by the processes (of_architect, 2026-11-06): no live session file, no
# entry in `claude agents --json` of any config dir, no process whose arguments name the session.
# A registry entry saying "closed" is a decision, not a fact.

LIMIT_DIALOG = "Stop and wait for limit to reset"
AUTO_CONTINUE = _re.compile(r"[Cc]ontinuing automatically at")  # "Usage limit reached · continuing automatically at …"


def without_auto_continue(lines):
    """The screen without the limit wait's notice ("continuing automatically at …, Esc to cancel"). A real move
    presses Esc on it first; a dry run does not, and its "Esc to cancel" read as a dialog (2026-11-09: of_platform
    stalled on mail's 5-hour window, `move --dry-run` said "no input box visible")."""
    return [x for x in lines if not AUTO_CONTINUE.search(ANSI.sub("", x))]


def has_limit_dialog(lines):
    """True when the live dialog at the bottom of the pane contains the stop-and-wait option.
    On 2026-11-24 a move mistook dialog options quoted in the pane's history for a live limit dialog."""
    block = live_dialog(lines)
    return block is not None and any(LIMIT_DIALOG in line for line in block)


def live_dialog(lines):
    """The lines of the dialog drawn at the bottom of the screen, from its "What do you want to do?" to its footer
    ("Enter to confirm · Esc to cancel"), which must end the screen's non-blank lines; None when there is none. A
    copy printed higher up in the pane is not the live dialog (of_server on PR 318). A narrow pane wraps the dialog
    (2026-11-20: a keeper's limit dialog went unread and its rescue refused "blocked"): the footer may span up to
    three lines, and each option comes back as one line with its wrapped continuation joined to it."""
    plain = [ANSI.sub("", x).rstrip() for x in lines]
    tail = []
    for footer_at in reversed(range(len(plain))):
        if not plain[footer_at]:
            continue
        tail.insert(0, plain[footer_at].strip())
        footer = " ".join(tail)
        if "Enter to confirm" in footer:
            # Text below an already visible confirmation must complete the footer.
            if "Enter to confirm" in " ".join(tail[:-1]) and not footer.endswith("Enter to confirm · Esc to cancel"):
                return None
            break
        if len(tail) == 3:
            return None
    else:
        return None

    # the title within 24 lines above the footer (16 before wrapping was read; a narrow pane doubles a dialog's height)
    for title_at in reversed(range(max(0, footer_at - 24), footer_at)):
        if "What do you want to do?" in plain[title_at]:
            break
    else:
        return None
    block = [plain[title_at]]
    option_at = None
    for line in plain[title_at + 1:footer_at]:
        if _re.match(r"^\s*(?:❯\s*)?\d+\.", line):
            option_at = len(block)
        elif line and option_at is not None:
            block[option_at] += " " + line.lstrip()
            continue
        block.append(line)
    if any("Enter to confirm" in line for line in block[1:]):
        return None  # the dialog already ended above the candidate footer
    block.append(plain[footer_at] if len(tail) == 1 else footer)
    return block


def limit_cursor(lines):
    """True when the harness's limit dialog is open at the bottom of the screen with its only cursor on "Stop and
    wait for limit to reset"."""
    block = live_dialog(lines)
    if not block or not any(LIMIT_DIALOG in x for x in block):
        return False
    cursors = [x for x in block if OPTION.match(x)]
    return len(cursors) == 1 and LIMIT_DIALOG in cursors[0]


WAKE_TEXT = ("of_capacity: your account accepts work again (probed at {at}), after its usage limit stopped you. "
             "Continue the work you were doing when the limit stopped you.")
WAKE_AGAIN_S = 1800  # a session woken once is not woken again within this


def wake_history(cache, sessions):
    """Keep a wake with its live holder on the account where it was tried."""
    records = cache.get("_woken") or {}
    out = {}
    for d, xs in sessions.items():
        for x in xs:
            sid = x["session"]
            rec = records.get(sid)
            if isinstance(rec, (int, float)):  # older caches recorded only the time
                rec = {"at": rec, "dir": d, "result": None}
            if rec and rec["dir"] == d:
                out[sid] = rec
    return out


def stranded_wakes(woken, stopped, accepting, now):
    """Explain a rescue only when the same stop survived a wake and another account can take it."""
    if len(accepting) < 2:
        return {}
    out = {}
    for sid, wake in (woken or {}).items():
        if wake["dir"] not in accepting or sid not in stopped or stopped[sid] > wake["at"]:
            continue
        result = wake["result"]
        if result in (None, "delivered") and now - wake["at"] < WAKE_AGAIN_S:
            continue
        out[sid] = f"woken on its account at {_iso(wake['at'])}, still stopped ({result or 'result not recorded'})"
    return out


def session_stops(sessions, stopped=None):
    """Read the stops between turns so a newer stop can overrule an older probe."""
    stopped = stopped or (lambda d, sid: limit_stop(find_transcript(d, sid) or ""))
    return {x["session"]: t for d, xs in sessions.items() for x in xs
            if x.get("status") in ("idle", "shell", "waiting") and (t := stopped(d, x["session"]))}


def wake_stopped(rows, sessions, positions, now=None, log=print, dry_run=False, agent=None, read=None, keys=None,
                 deliver=None, stopped=None, sleep=time.sleep):
    """Wake the sessions stopped on a usage limit whose own account accepts work again: choose the limit dialog's
    "Stop and wait" (never usage credits), or cancel a limit wait, then type a declared prompt to go on. A session in
    the limit dialog never goes on by itself (2026-11-17: the founder's free resets reopened two accounts at about
    22:05Z, and 27 sessions on them sat in the dialog, waiting for 23.11). Only when the account's probe is later than
    the stop, once per WAKE_AGAIN_S, and only the live holder of an agent position: never a person's own session or a
    position a person holds (of_review on PR 318). The balancer's own position is woken too, except from inside its
    own session or pane. A wake that did not take (deferred, refused, an error) is recorded with its result, and the
    rescue then moves that session to another account that accepts work (stranded_wakes; 2026-11-18: a dialog
    deferred one wake three times, and two positions stood from 20:14Z to 21:40Z while another account had a fresh
    week). rows: status(); sessions: {dir: live_sessions(dir)}. Returns [(name, result)]."""
    agents = {sid: p for p in positions or []
              for sid in [((p.get("holder") or {}).get("session") or "").strip()]
              if sid and ((p.get("holder") or {}).get("runtime") or "claude-code") in ("claude-code", "claude")
              and not resting(p)}  # a parked position's stopped session stays stopped
    now = now or time.time()
    agent, read = agent or _agent_by_session, read or _pane_lines
    keys = keys or (lambda pane, k: _herdr("pane", "send-keys", pane, k))
    stops = session_stops(sessions, stopped)
    if deliver is None:
        import of_relay_client
        deliver = lambda pane, text, sid: of_relay_client.herdr_deliver(pane, text, sid, actor(), wait_s=8)  # noqa: E731
    accepting = accepting_accounts(rows, sessions, stops, now)
    ok = {r["config_dir"]: r for r in rows if r["config_dir"] in accepting and not exhausted(r)}
    cache = load_cache()
    woken = wake_history(cache, sessions)
    rescue = stranded_wakes(woken, stops, accepting, now)
    caller = os.environ.get("CLAUDE_CODE_SESSION_ID")
    out = []
    for d, xs in sessions.items():
        r = ok.get(d)
        probed = _ts((r or {}).get("observed_at") or "")
        if not r or probed is None:
            continue
        for x in xs:
            sid = x.get("session")
            p = agents.get(sid)
            if not p or sid == caller or sid in rescue:
                continue
            name = p["name"]
            t = stops.get(sid)
            if not t or t >= probed:  # the stop is newer than what says the account accepts work
                continue
            if sid in woken and now - woken[sid]["at"] < WAKE_AGAIN_S:
                continue
            try:
                a = agent(sid)
                if not a or a["pane_id"] == os.environ.get("HERDR_PANE_ID"):
                    continue
                pane = a["pane_id"]
                lines = read(pane)
                step = None
                if has_limit_dialog(lines):
                    if not limit_cursor(lines):
                        log(f"balance: {name}: the limit dialog's cursor is not on {LIMIT_DIALOG!r} in {pane}; left")
                        continue
                    step = "enter"
                elif any(AUTO_CONTINUE.search(ANSI.sub("", ln)) for ln in lines[-12:]):
                    step = "esc"
                if dry_run:
                    out.append((name, f"would wake ({step or 'type'})"))
                    continue
                if step == "enter" and not limit_cursor(read(pane)):  # read again right before the key
                    log(f"balance: {name}: the limit dialog changed in {pane}; left")
                    continue
                if step:
                    keys(pane, step)
                    sleep(2)
                res = deliver(pane, WAKE_TEXT.format(at=r["observed_at"][11:16] + "Z"), sid)
            except Exception as e:
                res = ("exception", str(e) or type(e).__name__)
            status, detail = res
            result = "delivered"
            if status is not True:
                result = "refused" if status is False else status
                if detail:
                    result = f"{result}: {detail}"
            woken[sid] = {"at": now, "dir": d, "result": result}
            out.append((name, res))
            log(f"balance: wake of {name} on {short(d)}: {res}")
    if not dry_run and woken != (cache.get("_woken") or {}):
        cache = load_cache()
        cache["_woken"] = woken
        save_cache(cache)
    return out


def agents_json(d):
    env = probe_env(d)
    try:
        out = subprocess.run([claude_bin(), "agents", "--json"], env=env, capture_output=True, text=True, timeout=60)
        return json.loads(out.stdout or "[]")
    except Exception:
        return []


def daemon_up(d):
    """Background sessions run under the config dir's daemon; its log's last line says when it stopped.
    With the daemon down, a `claude agents` record of a background session is a leftover, not a process."""
    try:
        with open(os.path.join(d, "daemon.log"), "rb") as fh:
            fh.seek(max(0, os.path.getsize(fh.name) - 4000))
            last = [x for x in fh.read().decode("utf-8", "replace").splitlines() if x.strip()][-1]
        return "shutting down" not in last
    except Exception:
        return False


def session_traces(sid, dirs=None):
    """Everything that shows the session still running: [(where, pid or job id, detail)]."""
    out = []
    for d in dirs if dirs is not None else config_dirs():
        for s in live_sessions(d):
            if s["session"] == sid:
                out.append((short(d), s["pid"], f"session file, {s['status']}"))
        for a in agents_json(d):
            if a.get("sessionId") == sid and a.get("pid") is None and daemon_up(d):
                out.append((short(d), a.get("id"), f"background agent, {a.get('state') or a.get('status')}"))
    try:
        ps = subprocess.run(["ps", "-axo", "pid=,ppid=,args="], capture_output=True, text=True, timeout=10).stdout
        rows = {}
        for ln in ps.splitlines():
            parts = ln.split(None, 2)
            if len(parts) == 3 and parts[0].isdigit() and parts[1].isdigit():
                rows[int(parts[0])] = (int(parts[1]), parts[2])
        mine, pid = set(), os.getpid()  # this check and the shells that started it name the session too
        while pid and pid not in mine:
            mine.add(pid)
            pid = rows.get(pid, (0, ""))[0]
        for pid, (_, args) in rows.items():
            if pid not in mine and sid in args and "claude" in args and "of capacity" not in args:
                out.append(("ps", pid, args[:80]))
    except Exception:
        pass
    seen, uniq = set(), []
    for t in out:
        if t[1] not in seen:
            seen.add(t[1])
            uniq.append(t)
    return uniq


def close(sid, position, reason, dry_run=False, log=print):
    """Close one live session between turns, with no resume, and confirm it by the processes."""
    found = None
    for d in config_dirs():
        for s in live_sessions(d):
            if s["session"] == sid:
                found = (d, s)
        for a in agents_json(d):
            if a.get("sessionId") == sid and a.get("pid") is None and not found and daemon_up(d):
                found = (d, {"pid": None, "job": a.get("id"), "status": a.get("state"), "kind": "background"})
    if not found:
        traces = session_traces(sid)
        if traces:
            raise MoveError(f"{position}: {sid[:8]} has traces but no session record: {traces}")
        stale = [short(d) for d in config_dirs() if any(a.get("sessionId") == sid for a in agents_json(d))]
        note = f"; a leftover background record in {', '.join(stale)} (its daemon is down)" if stale else ""
        log(f"{position}: {sid[:8]} is not running anywhere (checked session files, claude agents, ps){note}")
        if not dry_run:
            of_events.emit("holder_changed", {"position": position, "previous_session": sid, "new_session": None,
                                              "evidence": f"closure: {reason}; no process found",
                                              "verified": {"checked": ["session files", "claude agents --json", "ps"],
                                                           "leftover_record": stale}},
                           position=position, session=sid)
        return {"position": position, "session": sid, "closed": True, "already": True}
    d, s = found
    if s.get("status") == "busy":
        raise MoveError(f"{position}: busy; close it between turns")
    if s.get("kind") == "background":
        log(f"{position}: background agent {s['job']} on {short(d)} ({s['status']}): claude stop")
        if dry_run:
            return {"dry_run": True}
        subprocess.run([claude_bin(), "stop", s["job"]], env=probe_env(d), capture_output=True, text=True, timeout=60)
    else:
        env = proc_env(s["pid"])
        a = _agent_by_session(sid)
        if a:
            lines = lambda: _pane_lines(a["pane_id"])  # noqa: E731
            keys = lambda k: _herdr("pane", "send-keys", a["pane_id"], k.lower())  # noqa: E731
            chars = lambda t: _herdr("agent", "prompt", a["pane_id"], t)  # noqa: E731
            where = a["pane_id"]
        elif env.get("ZELLIJ_PANE_ID"):
            zs, zp = env["ZELLIJ_SESSION_NAME"], env["ZELLIJ_PANE_ID"]
            lines = lambda: _zellij(zs, "dump-screen", "--pane-id", zp, "--ansi").splitlines()[-60:]  # noqa: E731
            keys = lambda k: _zellij(zs, "send-keys", "--pane-id", zp, k)  # noqa: E731

            def chars(t):
                _zellij(zs, "write-chars", "--pane-id", zp, t)
                time.sleep(0.3)
                _zellij(zs, "send-keys", "--pane-id", zp, "Enter")
            where = f"zellij {zs}:{zp}"
        else:
            raise MoveError(f"{position}: pid {s['pid']} is in no herdr or Zellij pane; stop it by hand")
        screen = lines()
        log(f"{position}: {short(d)} pid {s['pid']} in {where} ({s['status']})")
        if dry_run:
            log(f"  limit dialog: {has_limit_dialog(screen)}; draft: {input_draft(screen)!r}")
            return {"dry_run": True}
        if has_limit_dialog(screen):
            if not limit_cursor(screen):  # Enter only with the cursor read on "Stop and wait", as a move does
                raise MoveError(f"{position}: the limit dialog's cursor is not on {LIMIT_DIALOG!r} in {where}; "
                                "left as it is")
            keys("Enter")  # option 1: stop and wait (never the paid one)
            time.sleep(2)
            screen = lines()
        draft = input_draft(screen)
        if draft is None or draft:
            raise MoveError(f"{position}: input box in {where}: {'not visible' if draft is None else repr(draft[:80])}")
        _inject(sid, "/exit", f"closure: {reason}", log)
        try:  # a closure ends the session, its scheduled tasks with it: "Exit and stop tasks", never background
            exit_session(int(s["pid"]), lambda: chars("/exit"), lines, keys, allow_shells=True, log=log)
        except MoveError as e:
            raise MoveError(f"{position}: {e} ({where})", stuck=e.stuck)
        if where.startswith("zellij"):
            time.sleep(1)
            keys("Esc")  # a held pane drops to a shell
    traces = _wait(lambda: not session_traces(sid), 30, step=2)
    left = session_traces(sid)
    if left:
        raise MoveError(f"{position}: still running after the closure: {left}")
    of_events.emit("holder_changed", {"position": position, "previous_session": sid, "new_session": None,
                                      "evidence": f"closure: {reason}",
                                      "verified": {"pid": s.get("pid"), "job": s.get("job"), "config_dir": d,
                                                   "checked": ["session files", "claude agents --json", "ps"]}},
                   position=position, session=sid)
    log(f"  closed and verified: no session file, no agent entry, no process for {sid[:8]}")
    return {"position": position, "session": sid, "pid": s.get("pid"), "job": s.get("job"), "closed": True}


# ---------------------------------------------------------------- balance
#
# Use the capacity that expires first (founder, 2026-11-06): budget left in a window at its reset is
# lost, so load goes to the account whose weekly budget resets soonest, filling its 5-hour window up
# to `fill_to` by the window's reset, never past it. An account about to stall (5-hour window at
# `relief_at`, or its week used up) sheds idle sessions to the account with the most headroom.
# Only idle holders move (between turns, no background shells), the biggest burners first, and
# the positions in `hold` (production) only by relief, never by fill (founder, ask 44a3b1f9).

PRICES = {"in": 4, "out": 20, "cw5": 5, "cw1h": 8, "cr": 0.2}  # $/MTok at list, Opus 5.5 (measured 2026-10)
POLICY = {"auto": False, "fill_to": 85, "relief_at": 95, "week_max": 97, "min_rate": 5.0, "max_moves": 2,
          "hold": [],  # production positions, named in capacity.yaml `hold`
          "stay": [],  # positions moved only off an account that refuses work (rescue), named in `stay`
          "position_memory": False}
# of_capacity is not held (2026-11-08): the balancer runs as its own process, so relief moves of_capacity's session
# between turns like any other; held, it sat on its own limit screen from 11:42Z to 14:34Z with nobody to move it.


def _matches(p, rule):
    """A position matches a priority rule: every key given (org, unit, throughput, name) holds; lists mean any."""
    have = {"org": p.get("_org"), "unit": p.get("_unit"), "throughput": p.get("throughput"), "name": p.get("name")}
    for k, want in (rule or {}).items():
        if have.get(k) not in (want if isinstance(want, list) else [want]):
            return False
    return True


def priority_tier(p, policy):
    """0: first to model capacity, 1: the rest, 2: last. capacity.yaml `priority: {first: [rules], last: [rules]}`
    (founder, 2026-11-07, ask 4576f634: the Acme money side first, throughput raise or measure; the
    platform unit, in keep mode, last). With no rule every position is equal."""
    pr = (policy or {}).get("priority") or {}
    if any(_matches(p, r) for r in pr.get("first") or []):
        return 0
    if any(_matches(p, r) for r in pr.get("last") or []):
        return 2
    return 1


def load_policy():
    p = dict(POLICY)
    try:
        import yaml
        with open(of_events.config_path("capacity.yaml")) as fh:
            p.update(yaml.safe_load(fh) or {})
    except Exception:
        pass
    return p


def write_defaults(settings, path=None, now=None):
    """Merge a package's settings into capacity.yaml (bench/capacity/package.yaml `settings`, for of init's step):
    a key the person already set is kept as it is, a missing one is appended under a dated comment; the file's own
    lines and comments stay. Returns (written, kept): the keys of each. A capacity.yaml that is not a YAML mapping
    raises ValueError and is left alone."""
    import yaml
    path = path or of_events.config_path("capacity.yaml")
    try:
        with open(path) as fh:
            text = fh.read()
    except FileNotFoundError:
        text = ""
    current = yaml.safe_load(text) if text.strip() else {}
    if not isinstance(current, dict):
        raise ValueError(f"{path} is not a YAML mapping; nothing written")
    written = [k for k in settings if k not in current]
    kept = [k for k in settings if k in current]
    if written:
        stamp = _iso(now or time.time())[:10]
        add = (f"# bench/capacity defaults, written by of init {stamp}; a key set above is never overwritten\n"
               + yaml.safe_dump({k: settings[k] for k in written}, sort_keys=False, default_flow_style=False))
        os.makedirs(os.path.dirname(path), exist_ok=True)
        tmp = path + ".tmp"
        with open(tmp, "w") as fh:
            fh.write(text + ("" if not text or text.endswith("\n") else "\n") + add)
        os.replace(tmp, path)
    return written, kept


def capacity_position(policy=None):
    """'<org>:<name>' of the position that serves this machine's accounts: capacity.yaml `position` (docs/accounts.md
    B4: one per person, in their home organization; of init writes it), or None. With none, the invariant's work
    reaches the owner as a card (owner_card)."""
    p = (policy if policy is not None else load_policy()).get("position")
    return str(p).strip() or None if p else None


def actor(policy=None):
    """The position name the balancer's records and asks carry: the capacity position's, else of_capacity."""
    p = capacity_position(policy)
    return p.split(":", 1)[-1] if p else "of_capacity"


def report_route(p, positions, policy=None):
    """Whom a moved position tells what waits on a missing tool, as the note words it. A position of the capacity
    position's own organization tells it directly; one of another organization tells its structure keeper, who
    relays it, since framework matters come through the structure keeper (AGENTS.md) and a plain `of send` resolves
    inside the sender's own organization (2026-11-15, a user organization's structure keeper, message
    01a1de9c-570e). The keeper itself, or an organization without one, names the capacity position by its org."""
    cap = capacity_position(policy) or ""
    name = actor(policy)
    cap_org = cap.split(":", 1)[0] if ":" in cap else None
    org = p.get("_org")
    if not cap_org or not org or org == cap_org:
        return f"{name} (of send {name})"
    import of_pulse
    keeper = of_pulse.structure_keeper(positions or [], org)
    if keeper and keeper != p.get("name"):
        return f"{keeper} (of send {keeper}), who relays it to {name}"
    return f"{name} (of send {cap_org}:{name})"


def invariant_route(capacity, positions, stopped):
    """A capacity holder on a limit cannot act on its own invariant message."""
    org, _, name = (capacity or "").rpartition(":")
    holder = next((p for p in positions if p["name"] == name and (not org or p.get("_org") == org)), None)
    if not holder or (holder.get("holder") or {}).get("session") not in stopped:
        return capacity, ""
    import of_pulse
    org = holder.get("_org")
    available = [p for p in positions if (p.get("holder") or {}).get("session") not in stopped]
    conductor = org and of_pulse._conductor_of(available, org)
    note = f"{capacity} is stopped on a usage limit."
    if conductor:
        return f"{org}:{conductor}", f"{note} This message goes to you as its organization's conductor."
    return None, f"{note} Its organization has no available conductor, so this notice goes to the owner."


def owner_card(kind, stalls, accepting, spent, numbers, route_note=""):
    """The owner's card for the invariant's work when no capacity position serves the machine: a session stands on
    its limit for two runs ("self"), or the pool is short or spent ("pool", a money question)."""
    from of_locale import tr
    if kind == "self":
        who = ", ".join(sorted({s.get("position") or s["session"] for s in stalls})) or "?"
        if route_note:
            return f"{who} still stand on a usage limit after two balancer runs. {route_note}", None
        return (tr("{who} stand on their usage limit for two balancer runs while {accepting} accept work, and the "
                   "balancer could not move them. No capacity position serves this machine's accounts, so this card "
                   "is the only notice. Ask your conductor to move them, or wait for their accounts to reopen.",
                   who=who, accepting=", ".join(short(a) for a in sorted(accepting)) or "-"), None)
    state = tr("spent|pool") if spent else tr("short|pool")
    return (tr("The Claude accounts on this machine are {state}: sessions had to be moved twice within five hours, or "
               "no account accepts work. Moves of stopped sessions go on by themselves; the choice is money: wait for "
               "the accounts to reopen, or add an account (of account add). Accounts now:\n{numbers}",
               state=state, numbers=numbers or "-"),
            tr("wait for the accounts to reopen") + "|" + tr("add an account"))


def usage_cost(u):
    cc = u.get("cache_creation") or {}
    cw1 = cc.get("ephemeral_1h_input_tokens", 0) if cc else u.get("cache_creation_input_tokens", 0)
    cw5 = cc.get("ephemeral_5m_input_tokens", 0)
    return (u.get("input_tokens", 0) * PRICES["in"] + u.get("output_tokens", 0) * PRICES["out"] + cw1 * PRICES["cw1h"]
            + cw5 * PRICES["cw5"] + u.get("cache_read_input_tokens", 0) * PRICES["cr"]) / 1e6


def _transcripts(d):
    return glob.glob(os.path.join(d, "projects", "*", "*.jsonl")) + \
        glob.glob(os.path.join(d, "projects", "*", "*", "subagents", "*.jsonl"))


def _session_of(path):
    return path.split(os.sep)[-3] if f"{os.sep}subagents{os.sep}" in path else os.path.basename(path)[:-6]


def iter_usage(path, start=0):
    """(message id, epoch, usage) for each API response in a transcript from byte `start`, and the offset of
    the end of the last complete line. Claude Code writes one record per content block of a response, each
    with the same message id and the same usage: a response is counted once, by its message id."""
    out = []
    with open(path, "rb") as fh:
        fh.seek(start)
        data = fh.read()
    end = data.rfind(b"\n") + 1
    for ln in data[:end].decode("utf-8", "replace").splitlines():
        if '"usage"' not in ln:
            continue
        try:
            j = json.loads(ln)
        except ValueError:
            continue
        m = j.get("message")
        if not isinstance(m, dict) or not m.get("usage") or not m.get("id"):
            continue
        out.append((m["id"], _ts(j.get("timestamp") or ""), m["usage"]))
    return out, start + end


SPEND_KEEP_S = 6 * 3600  # covers a 5-hour window and the 2-hour burn rate
SEEK_MIN_BYTES = 4 << 20  # a transcript read from its start past this size is searched for its first countable record
SEEK_STEP_BYTES = 1 << 20
SEEK_MARGIN_S = 1800      # records are written in time order but for a few seconds; the search starts this much earlier


def seek_records(path, size, floor, min_bytes=None, step=None):
    """A line start in `path` before every record of `floor` or later (epoch), found by halving the file on its
    records' timestamps; 0 for a small file. The spend index reads a new transcript from its start: each move copies
    the session's transcript and its cursor starts again, though only what the session writes after the copy counts
    there (2026-11-20: after a wave of 60 moves a balance run spent 16 s of its 30 reading copies of up to 200 MB,
    while sessions waited on a usage limit). The caller still drops each record older than `floor`."""
    min_bytes = SEEK_MIN_BYTES if min_bytes is None else min_bytes
    step = SEEK_STEP_BYTES if step is None else step
    if size < min_bytes or floor <= 0:
        return 0
    floor -= SEEK_MARGIN_S

    def first_ts(fh, at):
        fh.seek(at)
        if at:
            fh.readline()  # the rest of a line cut in the middle
        pos = fh.tell()
        for _ in range(200):
            ln = fh.readline()
            if not ln:
                return None, pos
            m = _TS_FIELD.search(ln)
            if m:
                return _ts(m.group(1).decode("ascii", "replace")), pos
        return None, pos

    lo, hi = 0, size
    with open(path, "rb") as fh:
        while hi - lo > step:
            mid = (lo + hi) // 2
            t, _ = first_ts(fh, mid)
            if t is not None and t < floor:
                lo = mid
            else:
                hi = mid
        if not lo:
            return 0
        _, pos = first_ts(fh, lo)
        return pos


_TS_FIELD = _re.compile(rb'"timestamp":\s*"([0-9T:.+Z-]+)"')
_CONFIG_DIR_RE = _re.compile(r"^(.*/\.claude[^/]*)/projects/")


def _spend_path():
    return os.path.join(STATE_DIR, "capacity", "spend.json")


def spend_index(dirs, now=None, keep_s=SPEND_KEEP_S):
    """Incremental: a byte cursor per transcript, a rolling index of responses {message id: [epoch, session,
    $ at list, config dir]} over the last `keep_s` seconds. Each call reads only what was appended."""
    now = now or time.time()
    try:
        with open(_spend_path()) as fh:
            st = json.load(fh)
    except Exception:
        st = {"files": {}, "msgs": {}}
    files, msgs, copied = st["files"], st["msgs"], st.get("copied") or {}
    born = st.get("born") or {}  # session -> birth of its oldest transcript file (a fork's copy is younger)
    for d in dirs:
        for f in _transcripts(d):
            try:
                info = os.stat(f)
            except OSError:
                continue
            if info.st_mtime < now - keep_s:
                continue
            prev = files.get(f)
            start = prev[1] if prev and prev[0] == info.st_ino and prev[1] <= info.st_size else 0
            if start == info.st_size:
                continue
            since_copy = max([t for pfx, t in copied.items() if f == pfx or f.startswith(pfx + os.sep)] or [0])
            try:
                if start == 0:
                    start = seek_records(f, info.st_size, max(now - keep_s, since_copy))
                recs, end = iter_usage(f, start)
            except OSError:
                continue
            files[f] = [info.st_ino, end]
            sid = _session_of(f)
            b = getattr(info, "st_birthtime", info.st_ctime)
            born[sid] = min(born.get(sid, b), b)
            sub = f"{os.sep}subagents{os.sep}" in f
            for mid, t, u in recs:
                # a move copies a transcript: what it held before the copy was spent on the old account
                if t and t >= now - keep_s and t >= since_copy:
                    prev_ = msgs.get(mid)
                    # a fork (a side question asked in a session) copies the session's records into its own
                    # transcript under its own id: the response belongs to the transcript born first
                    if prev_ and prev_[1] != sid and born.get(prev_[1], b) <= born[sid]:
                        continue
                    msgs[mid] = [t, sid, usage_cost(u), d, sub]
    msgs = {k: v for k, v in msgs.items() if v[0] >= now - keep_s}
    files = {k: v for k, v in files.items() if os.path.exists(k)}
    copied = {k: v for k, v in copied.items() if v >= now - 7 * 86400}
    live_sids = {v[1] for v in msgs.values()}
    born = {k: v for k, v in born.items() if k in live_sids}
    os.makedirs(os.path.dirname(_spend_path()), mode=0o700, exist_ok=True)
    tmp = f"{_spend_path()}.{os.getpid()}.tmp"
    with open(os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w") as fh:
        json.dump({"files": files, "msgs": msgs, "copied": copied, "born": born}, fh)
    os.replace(tmp, _spend_path())
    return msgs


def mark_copied(paths, t=None):
    """Record that these transcript paths (files or session dirs) were copied in at time t: the spend
    index counts their records from t on (the earlier ones belong to the account they were copied from)."""
    t = t or time.time()
    try:
        with open(_spend_path()) as fh:
            st = json.load(fh)
    except Exception:
        st = {"files": {}, "msgs": {}}
    st.setdefault("copied", {}).update({p: t for p in paths})
    m = [_CONFIG_DIR_RE.match(p) for p in paths]
    sessions = {(x.group(1), _session_of(p) if p.endswith(".jsonl") else os.path.basename(p))
                for x, p in zip(m, paths) if x}
    # re-read every transcript of those sessions (main and subagents) under the new rule
    st["files"] = {f: v for f, v in st["files"].items()
                   if not any(f.startswith(d + os.sep) and _session_of(f) == sid for d, sid in sessions)}
    st["msgs"] = {k: v for k, v in st["msgs"].items() if (v[3], v[1]) not in sessions}
    os.makedirs(os.path.dirname(_spend_path()), mode=0o700, exist_ok=True)
    tmp = f"{_spend_path()}.{os.getpid()}.tmp"
    with open(os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w") as fh:
        json.dump(st, fh)
    os.replace(tmp, _spend_path())


def spend_since(d, t0, index=None):
    """{session id: $ at list} spent in config dir `d` since epoch t0 (from the rolling index)."""
    index = index if index is not None else spend_index([d])
    out = {}
    for v in index.values():
        t, sid, cost, dd = v[0], v[1], v[2], v[3]
        if dd == d and t >= t0:
            out[sid] = out.get(sid, 0.0) + cost
    return out


def usage(dirs=None, since=None, until=None, sessions=None):
    """The canonical token count for any period (a full read; not for the 5-minute pulse). Per session:
    input, output, cache_read, cache_write_5m, cache_write_1h, fresh (input + cache writes + output, the
    tokens the provider processes anew), responses, and cost_usd at list. One API response counts once
    (by message id), subagents count to their session."""
    out, seen = {}, set()
    for d in dirs if dirs is not None else config_dirs():
        for f in _transcripts(d):
            sid = _session_of(f)
            if sessions is not None and sid not in sessions:
                continue
            if since and os.path.getmtime(f) < since:
                continue
            try:
                recs, _ = iter_usage(f, 0)
            except OSError:
                continue
            for mid, t, u in recs:
                if mid in seen or (since and (t or 0) < since) or (until and (t or 0) >= until):
                    continue
                seen.add(mid)
                cc = u.get("cache_creation") or {}
                w1 = cc.get("ephemeral_1h_input_tokens", 0) if cc else u.get("cache_creation_input_tokens", 0)
                w5 = cc.get("ephemeral_5m_input_tokens", 0)
                o = out.setdefault(sid, {"input": 0, "output": 0, "cache_read": 0, "cache_write_5m": 0,
                                         "cache_write_1h": 0, "fresh": 0, "responses": 0, "cost_usd": 0.0})
                o["input"] += u.get("input_tokens", 0)
                o["output"] += u.get("output_tokens", 0)
                o["cache_read"] += u.get("cache_read_input_tokens", 0)
                o["cache_write_5m"] += w5
                o["cache_write_1h"] += w1
                o["fresh"] += u.get("input_tokens", 0) + u.get("output_tokens", 0) + w1 + w5
                o["responses"] += 1
                o["cost_usd"] += usage_cost(u)
    return out


def current_index(dirs, now):
    """The spend index: the listener's store view when it is complete, else the transcript cursor."""
    tr = spend_index(dirs, now)
    try:
        import of_store
        idx = store_index(of_store.connect())
        if idx is not None:
            # a session's records reach the store at its next Stop (a subagent's at its parent's): during a
            # long turn, and for config dirs without the OF hooks, take what the store does not have yet from
            # the cursor (by message id, so nothing counts twice; the store wins where both have it)
            idx.update({k: v for k, v in tr.items() if k not in idx})
            return idx
    except Exception:
        pass
    return tr


def burn_rates(dirs, now, index=None):
    """{session: $/h}: the higher of the last 30 minutes and the last 2 hours. A holder idle right now but
    busy all morning will be busy again; the balancer can only move it while it is idle."""
    index = index if index is not None else current_index(dirs, now)
    short_, long_ = {}, {}
    for d in dirs:  # a session that moved within the window spent on both accounts: its rate is the sum
        for k, v in spend_since(d, now - 1800, index).items():
            short_[k] = short_.get(k, 0.0) + v
        for k, v in spend_since(d, now - 7200, index).items():
            long_[k] = long_.get(k, 0.0) + v
    return {k: max(short_.get(k, 0.0) * 2, long_.get(k, 0.0) / 2) for k in set(short_) | set(long_)}


def calibrate_week(row, now, index=None, hist=None, keep_s=SPEND_KEEP_S, min_delta=3):
    """$ at list per 1% of the account's week. The spend index holds only the last `keep_s` (6 h), so the spend
    there is divided by the week's growth over the same hours, from the reading history `hist` ([epoch, util,
    resets_at], oldest first). Only when the week opened inside the index is the whole week used. 2026-11-09:
    dividing 6 hours of spend by the week since it opened put an Ultra at $5 per 1% instead of about $26, so the
    balancer saw weeks about to run out."""
    w = (row.get("windows") or {}).get("seven_day") or {}
    reset, util = _ts(w.get("resets_at") or ""), w.get("utilization")
    if not reset or util is None:
        return None
    opened = reset - 7 * 86400
    if opened >= now - keep_s:
        if util < 5:
            return None
        spent = sum(spend_since(row["config_dir"], opened, index).values())
        return spent / util if spent else None
    base = next(((t, u) for t, u, r in (hist or []) if t >= now - keep_s + 600 and r == w.get("resets_at")
                 and u is not None and util - u >= min_delta), None)
    if not base:
        return None
    spent = sum(spend_since(row["config_dir"], base[0], index).values())
    return spent / (util - base[1]) if spent else None


WEEK_HIST_KEEP_S = SPEND_KEEP_S + 3600


def week_history(cache, d, now):
    """[epoch, util, resets_at] of the account's week, oldest first, from the readings kept in the cache."""
    return [x for x in ((cache.get("_week_hist") or {}).get(d) or []) if x[0] >= now - WEEK_HIST_KEEP_S]


def calibrate(row, now, index=None):
    """$ at list per 1% of the account's 5-hour window, from what it spent since the window opened."""
    w = (row.get("windows") or {}).get("five_hour") or {}
    reset, util = _ts(w.get("resets_at") or ""), w.get("utilization")
    if not reset or not util or util < 3:
        return None
    spent = sum(spend_since(row["config_dir"], reset - 5 * 3600, index).values())
    return spent / util if spent else None


CONNECTOR = _re.compile(r'"name":\s*"mcp__claude_ai_([A-Za-z0-9_]+?)__')
# a plugin's MCP tools are mcp__plugin_<plugin>_<server>__<tool>; plugins are installed per config dir (2026-11-11:
# ~/.claude-c had none, and aws_keeper lost Cloudflare in a move there with OFF-013's token rotation waiting on it)
PLUGIN = _re.compile(r'"name":\s*"mcp__plugin_([a-z0-9-]+)_')


def connectors_used(transcript, tail=4_000_000):
    """claude.ai connectors (account-level, e.g. Slack) the session called recently, from its transcript tail."""
    return {t for t in tools_used(transcript, tail) if not t.startswith("plugin:")}


def tools_used(transcript, tail=4_000_000):
    """The account-bound tools the session called recently, from its transcript tail: claude.ai connectors by name,
    and plugins as "plugin:<name>". A moved session's copied history counts: it used them, so it needs them."""
    try:
        size = os.path.getsize(transcript)
        with open(transcript, "rb") as fh:
            fh.seek(max(0, size - tail))
            data = fh.read().decode("utf-8", "replace")
    except Exception:
        return set()
    return set(CONNECTOR.findall(data)) | {"plugin:" + x for x in PLUGIN.findall(data)}


def plugins_seen(d):
    """The plugins installed and enabled on config dir `d`, as "plugin:<name>" (installed_plugins.json, settings.json
    enabledPlugins). None when unreadable. An installed plugin whose MCP server needs a login (Cloudflare's OAuth is
    kept per config dir) still counts here, since the files cannot tell: plugins_ready() takes those out."""
    d = os.path.expanduser(d)
    try:
        with open(os.path.join(d, "plugins", "installed_plugins.json")) as fh:
            j = json.load(fh)
        installed = set((j.get("plugins") if isinstance(j.get("plugins"), dict) else j) or {})
    except FileNotFoundError:
        installed = set()
    except Exception:
        return None
    try:
        with open(os.path.join(d, "settings.json")) as fh:
            enabled = (json.load(fh) or {}).get("enabledPlugins") or {}
    except FileNotFoundError:
        enabled = {}
    except Exception:
        return None
    return {"plugin:" + k.split("@", 1)[0] for k in installed if enabled.get(k) is not False}


def plugins_ready(d, now=None, run=None):
    """plugins_seen(d) less the plugins whose MCP server `claude mcp list` shows as not connected ("Needs
    authentication", failed): their tools are absent in a session there (2026-11-11: aws_keeper, moved to ~/.claude-d,
    found Cloudflare installed but signed out, only its authenticate tools, with a token deletion waiting on it)."""
    have = plugins_seen(d)
    if have is None:
        return None
    down = plugins_down(d, now, run)
    return have - down if down else have


def account_tools(conn, plug):
    """What an account has, for lacking(): its connectors (None: claude mcp list did not answer) and plugins (None:
    files unreadable), each side marked known only when it was read. None when neither was."""
    if conn is None and plug is None:
        return None
    return (set(plug) | {"plugins:known"} if plug is not None else set()) | \
        (set(conn) | {"connectors:known"} if conn is not None else set())


def lacking(used, have):
    """What of `used` (tools_used) the account lacks, counting only the side that was read (account_tools). A
    plain set of connector names (no markers) is taken as connectors read, plugins unknown."""
    if have is None:
        return set()
    marked = any(h.endswith(":known") for h in have)
    plug_known = "plugins:known" in have
    bound_known = "bound:known" in have  # account-bound tools of the position's profile (docs/tools.md §5)
    conn_known = "connectors:known" in have or not marked
    return {u for u in used if u not in have and (plug_known if u.startswith("plugin:") else
                                                  bound_known if u.startswith("bound:") else conn_known)}


VETO = ("plugin:", "bound:")  # what relief never moves a session without (connectors: the note says)


MCP_LINE = _re.compile(r"^claude\.ai (.+?): \S+ - (.+)$")
MCP_PLUGIN_LINE = _re.compile(r"^plugin:([A-Za-z0-9_-]+):[^:\s]+: (.+)$")
CONNECTORS_MAX_AGE_S = 6 * 3600


def parse_mcp_list(text):
    """The claude.ai connectors `claude mcp list` reports as connected, named as in tool ids (spaces as _)."""
    out = set()
    for line in (text or "").splitlines():
        m = MCP_LINE.match(line.strip())
        if m and "Connected" in m.group(2) and "✘" not in m.group(2):
            out.add(m.group(1).strip().replace(" ", "_"))
    return out


def parse_mcp_servers(text):
    """[(name, url or None, connected)] of every server line of `claude mcp list` ("<name>: <url or command> -
    <state>"); a plugin's server is named "plugin:<plugin>:<server>", a claude.ai connector "claude.ai <Name>"."""
    out = []
    for line in (text or "").splitlines():
        line = line.strip()
        if ": " not in line or " - " not in line:
            continue
        head, state = line.rsplit(" - ", 1)
        name, target = head.split(": ", 1)
        url = target.split()[0] if target.startswith(("http://", "https://")) else None
        out.append((name, url, "Connected" in state and "✘" not in state))
    return out


def parse_mcp_plugins_down(text):
    """The plugins whose MCP server `claude mcp list` reports as not connected, as "plugin:<name>"."""
    out = set()
    for line in (text or "").splitlines():
        m = MCP_PLUGIN_LINE.match(line.strip())
        if m and "Connected" not in m.group(2).rsplit(" - ", 1)[-1]:
            out.add("plugin:" + m.group(1))
    return out


def plugins_down(d, now=None, run=None):
    """Plugins installed on account `d` whose MCP server is not connected there (parse_mcp_plugins_down), from the
    same `claude mcp list` run and cache as connectors_seen; None if unknown."""
    if connectors_seen(d, now, run) is None:
        return None
    c = (load_cache().get("_connectors") or {}).get(os.path.expanduser(d)) or {}
    return set(c["plugins_down"]) if "plugins_down" in c else None


def plugins_changed_at(d):
    """When the files that say which plugins account `d` has last changed (installed_plugins.json, settings.json);
    0 when neither exists. A plugin installed after `claude mcp list` was cached makes the cache stale (2026-11-16:
    the founder installed Cloudflare on an account at 09:41Z, and for the next hours a move there was refused as
    "not signed in" from a list cached before it). A sign-in alone changes neither file; the 6-hour age covers it."""
    t = 0.0
    for f in (os.path.join(d, "plugins", "installed_plugins.json"), os.path.join(d, "settings.json")):
        try:
            t = max(t, os.path.getmtime(f))
        except OSError:
            pass
    return t


def connectors_seen(d, now=None, run=None):
    """claude.ai connectors connected on account `d`, from `claude mcp list` (cached 6 h); None if unknown.
    A connector belongs to the claude.ai account, so a moved session finds only the target's (2026-11-07:
    ~/.claude had Slack, Gmail, Google Drive and Calendar; ~/.claude-e had none of them). A transcript cannot tell:
    a moved session's copied history shows calls made on the old account."""
    now = now or time.time()
    d = os.path.expanduser(d)
    cache = load_cache()
    c = (cache.get("_connectors") or {}).get(d)
    if c and "servers" in c and now - c.get("at", 0) < CONNECTORS_MAX_AGE_S and \
            plugins_changed_at(d) <= c.get("at", 0):
        return set(c.get("names") or [])
    # `claude mcp list` reads the working folder's .mcp.json and starts its servers to check them: never in OF's state
    # folder, which a session's sandbox can write on Linux (of_events.model_cwd; of_platform, message 01a20515-b293)
    probe_dir = of_events.model_cwd()
    try:
        if run:
            text = run(d)
        else:
            out = subprocess.run([claude_bin(), "mcp", "list"], env=probe_env(d), cwd=probe_dir, capture_output=True,
                                 text=True, timeout=120)
            if out.returncode != 0:  # a failed list is no reading: never cache it as an empty known set (PR 338)
                return None
            text = out.stdout
    except Exception:
        return None
    names = parse_mcp_list(text)
    cache = load_cache()
    cache.setdefault("_connectors", {})[d] = {"at": now, "names": sorted(names),
                                              "plugins_down": sorted(parse_mcp_plugins_down(text)),
                                              "servers": [list(x) for x in parse_mcp_servers(text)]}
    save_cache(cache)
    return names


def mcp_servers(d, now=None, run=None):
    """parse_mcp_servers of account `d`, from the same run and cache as connectors_seen; None if unknown."""
    if connectors_seen(d, now, run) is None:
        return None
    c = (load_cache().get("_connectors") or {}).get(os.path.expanduser(d)) or {}
    return [tuple(x) for x in c["servers"]] if "servers" in c else None


# ------------------------------------------------------------ account-bound tools (docs/tools.md §5)
#
# A position's tools are declared in its organization's `tools:` catalogue (of_tools, hand-over 9843194a). Those
# whose sign-in lives in one Claude account (an OAuth plugin, a claude.ai connector) work only where someone signed
# in: fill, relief, plan and a move by hand go only to such an account; rescue prefers one and moves anyway (a
# stopped session cannot work at all). A missing sign-in is the founder's task, one per account.

def api_online():
    """Whether the API answers a TCP connect (of_net.online, cached a minute); True when that cannot be told. A move
    resumes the session on the new account: over a dropped link the resume can leave it dead (2026-11-11)."""
    try:
        import of_net
        return bool(of_net.online())
    except Exception:  # noqa: BLE001
        return True


def tool_docs():
    """{org: registry doc} of the organizations with a `tools:` catalogue; {} when none or unreadable."""
    try:
        import of_tools
        return {o: d for o, d in of_tools.registries().items() if (d or {}).get("tools")}
    except Exception:  # noqa: BLE001 - no catalogue reader: nothing is account-bound
        return {}


def bound_tools(position_name, docs=None):
    """[(org/id, catalogue entry)] of the position's account-bound tools (of_tools.session_config); [] without a
    catalogue."""
    docs = tool_docs() if docs is None else docs
    if not docs or not position_name:
        return []
    try:
        import of_tools
        org, pos, doc = of_tools.find_position(position_name, docs)
        ids = of_tools.session_config(pos, doc, None, installed=[])["account_bound"]
    except Exception:  # noqa: BLE001 - not in a catalogued organization
        return []
    out = [(f"{org}/{i}", doc["tools"][i]) for i in ids if isinstance(doc["tools"].get(i), dict)]
    keyed = set().union(*[entry_keys(e) for _, e in out if e.get("signin")])
    # a plain entry for a plugin the position also holds through a labelled one is served where the label is
    # (of_tools' launcher enables the plugin there for it): it would otherwise veto that very account
    return [(i, e) for i, e in out if e.get("signin") or not entry_keys(e) & keyed]


# ------------------------------------------------------------ labelled sign-ins (docs/capacity.md, "Labelled sign-ins")
#
# 2026-11-16: the founder signed in to Cloudflare with the right to create API tokens on one account (prompt
# 01a1e3bd-8825), for one position only; the accounts' other Cloudflare sign-ins answer at the same url. capacity.yaml
# `signins: {<config dir>: {<plugin id or server url>: <label>}}` marks such a sign-in. It serves only catalogue
# entries with the same `signin: <label>`: of_tools' launcher turns the plugin off there for every other session, and
# placement counts it only for those entries (names agreed with of_tools, message 01a1e3c6-2ed0).

def signin_labels(policy=None):
    """{config dir: {plugin id or server url: label}} of capacity.yaml `signins:`. Unreadable reads as none: placement
    then errs toward a move after which the tool is off (the launcher reads the key itself and fails closed), never
    toward giving it out."""
    pol = load_policy() if policy is None else policy
    out = {}
    for d, m in ((pol or {}).get("signins") or {}).items():
        if isinstance(m, dict):
            out[os.path.realpath(os.path.expanduser(str(d)))] = {str(k).rstrip("/"): str(v) for k, v in m.items() if v}
    return out


def entry_keys(entry):
    """The keys a label may name for catalogue entry `entry`: its plugin id and its url."""
    return {k for k in (str(entry.get("plugin") or ""), str(entry.get("url") or "").rstrip("/")) if k}


def label_on(entry, d, labels=None):
    """The label that account `d`'s sign-in for `entry` carries (by its plugin id or url), or None."""
    m = (signin_labels() if labels is None else labels).get(os.path.realpath(os.path.expanduser(d))) or {}
    return next((m[k] for k in sorted(entry_keys(entry)) if k in m), None)


def labelled_plugins(d, labels=None, now=None, run=None):
    """{"plugin:<name>": label} of the plugins whose sign-in on account `d` carries a label: by plugin id, or by a
    url that `claude mcp list` there shows as a plugin's server."""
    m = (signin_labels() if labels is None else labels).get(os.path.realpath(os.path.expanduser(d))) or {}
    out = {"plugin:" + k.split("@", 1)[0]: v for k, v in m.items() if "://" not in k}
    if any("://" in k for k in m):
        for name, u, _ in mcp_servers(d, now, run) or []:
            if name.startswith("plugin:") and u and u.rstrip("/") in m:
                out.setdefault("plugin:" + name.split(":")[1], m[u.rstrip("/")])
    return out


def label_beside(entry, d, labels=None):
    """The label account `d` carries on a sign-in to the same server as `entry`, by its own id or url or by another
    marketplace's plugin of the same name, or None. A plain entry missing there for that reason is not fixed by
    signing in (capacity.yaml `signins:` decides), so the founder gets no task for it."""
    m = (signin_labels() if labels is None else labels).get(os.path.realpath(os.path.expanduser(d))) or {}
    name = str(entry.get("plugin") or "").split("@", 1)[0]
    keys = entry_keys(entry)
    return next((v for k, v in sorted(m.items())
                 if k in keys or ("://" not in k and name and k.split("@", 1)[0] == name)), None)


def plugin_ids_installed(d):
    """The plugin ids ("<name>@<marketplace>") installed on config dir `d`, read as plugins_seen reads the file: none
    when installed_plugins.json is missing (of_review, PR 325); None when it is unreadable or `d` is no folder. An
    account's `enabledPlugins: false` does not count here: a position's tool profile enables its own entry in the
    session's settings, which take precedence."""
    d = os.path.expanduser(d)
    if not os.path.isdir(d):
        return None
    try:
        with open(os.path.join(d, "plugins", "installed_plugins.json")) as fh:
            j = json.load(fh)
    except FileNotFoundError:
        return set()
    except Exception:  # noqa: BLE001 - broken: unknown, never a veto
        return None
    if not isinstance(j, dict):  # valid JSON of another shape (a list): unreadable, not a crash (Codex review, PR 328)
        return None
    return set((j.get("plugins") if isinstance(j.get("plugins"), dict) else j) or {})


def with_labels(have, d, labels=None, now=None, run=None):
    """Account `d`'s plugins (plugins_ready) with each labelled one renamed "plugin:<name>#<label>", so that only a
    need with the same label (needs_with_labels) finds it there."""
    lab = labelled_plugins(d, labels, now, run) if have else {}
    return {f"{x}#{lab[x]}" if x in lab else x for x in have} if lab else have


def granted_labels(position_name, docs=None):
    """{"plugin:<name>": label} the position's profile grants through catalogue entries with `signin:`."""
    return {"plugin:" + str(e["plugin"]).split("@", 1)[0]: str(e["signin"])
            for _, e in bound_tools(position_name, docs) if e.get("signin") and e.get("plugin")}


def needs_with_labels(used, granted):
    """A session's tools_used with each plugin its profile holds through a labelled entry renamed as with_labels
    renames it on the account that carries that label."""
    return {f"{x}#{granted[x]}" if x in granted else x for x in used} if granted else set(used)


def signed_in(entry, d, now=None, run=None, labels=None):
    """Whether account-bound tool `entry` is connected on account `d` (`claude mcp list`, by its url; a plugin
    without one by plugins_ready); None when unknown, which never vetoes. A labelled sign-in serves only an entry
    with its label, and an entry with `signin:` only a sign-in with that label (signin_labels)."""
    want, there = entry.get("signin"), label_on(entry, d, labels)
    if (want or there) and str(want or "") != str(there or ""):
        return False
    pid = str(entry.get("plugin") or "")
    ids = plugin_ids_installed(d) if "@" in pid else None
    if ids is None and "@" in pid and os.path.isdir(os.path.expanduser(d)):
        # its inventory is unreadable: a server connected at that url may be another marketplace's plugin (unknown),
        # but one not connected, or not listed, is missing whichever plugin it is (of_review, PR 338: an open sign-in
        # task was withdrawn as signed in)
        u = str(entry.get("url") or "").rstrip("/")
        servers = mcp_servers(d, now, run) if u else None
        if servers is None:
            return None
        return None if any(x and x.rstrip("/") == u and ok for _, x, ok in servers) else False
    if ids is not None and pid not in ids:
        # another marketplace's plugin of the same name answers on the same url, signed in as another user: 2026-11-18,
        # a user organization's cloud keeper ran 14 hours where the only Cloudflare plugin was the founder's
        # key-creating one, and its daily token watch failed; the server check had called its own plugin signed in
        return False
    url = str(entry.get("url") or "").rstrip("/")
    if url:
        servers = mcp_servers(d, now, run)
        if servers is None:
            return None
        return any(u and u.rstrip("/") == url and ok for _, u, ok in servers)
    if entry.get("kind") == "plugin" and entry.get("plugin"):
        have = plugins_ready(d, now, run)
        return None if have is None else "plugin:" + str(entry["plugin"]).split("@", 1)[0] in have
    return None


def missing_signins(position_name, d, docs=None, now=None, run=None):
    """[(org/id, entry)] of the position's account-bound tools not signed in on account `d`."""
    return [(i, e) for i, e in bound_tools(position_name, docs) if signed_in(e, d, now, run) is False]


def unconfirmed_signins(position_name, d, docs=None, now=None, run=None):
    """[(org/id, entry)] of the position's account-bound tools not read as signed in on account `d`: signed out, or
    unknown. A sign-in task stays open while any is."""
    return [(i, e) for i, e in bound_tools(position_name, docs) if signed_in(e, d, now, run) is not True]


def signin_task(d, missing, position, moved=False, lang=None):
    """(title, steps) of the founder's task to sign in to account-bound tools on one account, in the owner's
    language (of_locale) unless `lang` is given."""
    from of_locale import tr
    acct = account_of(d) or short(d)
    names = ", ".join(i.split("/", 1)[-1] for i, _ in missing)
    line = ("claude" if is_default(d) else f"CLAUDE_CONFIG_DIR={short(d)} claude")
    kw = dict(position=position, names=names, acct=acct, dir=short(d), line=line)
    why = (tr("of_capacity moved {position} there because no other account had room; until the sign-in exists, these "
              "tools are missing in the session.", lang, **kw) if moved else
           tr("Until it exists, of_capacity does not move {position} there.", lang, **kw))
    return (tr("Sign in to {names} in the account {acct}", lang, **kw),
            tr("The position {position} needs {names}. Their sign-in is kept per Claude account, and the account "
               "{acct} ({dir}) has none. {why}\n"
               "1. In a plain terminal tab, not with \"!\" inside an agent's session: {line}\n"
               "2. Type /mcp, choose {names} and sign in in the browser; then /exit.\n"
               "3. Say done: of_capacity checks that `claude mcp list` shows them Connected.", lang, why=why, **kw))


SIGNIN_TASK_EVERY_S = 24 * 3600


def file_signin_task(d, missing, position, ask=None, of_bin=None, moved=False, now=None, log=print):
    """File the founder's task for `missing` sign-ins on account `d`, once per account and tool a day (the task
    stays open until checked; the pulse reminds him). `ask(text, task=..)` is the balancer's; without it, `of ask`.
    Returns the tools it filed for."""
    now = now or time.time()
    cache = load_cache()
    done = (cache.get("_signin_tasks") or {}).get(d) or {}
    new = [(i, e) for i, e in missing if now - done.get(i, 0) >= SIGNIN_TASK_EVERY_S]
    if not new:
        return []
    title, steps = signin_task(d, missing, position, moved=moved)
    try:
        if ask:
            ask(title, task=steps)
        else:
            subprocess.run([sys.executable, of_bin or os.path.join(os.path.dirname(os.path.realpath(__file__)), "of"),
                            "ask", title, "--task", steps, "--from", actor()], capture_output=True, text=True, timeout=60,
                           check=True)
    except Exception as e:  # noqa: BLE001 - the move's own message still names what is missing
        log(f"  sign-in task for {short(d)} not filed: {type(e).__name__}: {e}")
        return []
    cache = load_cache()
    cache.setdefault("_signin_tasks", {}).setdefault(d, {}).update({i: now for i, _ in new})
    # kept so that reconcile_signin_tasks withdraws it once nobody needs it
    cache.setdefault("_signin_open", []).append({"dir": d, "position": position, "tools": [i for i, _ in missing],
                                                 "title": title, "at": now, "moved": bool(moved)})
    save_cache(cache)
    log(f"  founder's task: sign in to {', '.join(i for i, _ in new)} on {short(d)}")
    return [i for i, _ in new]


def reconcile_signin_tasks(sessions, now=None, log=print, dry_run=False, asks=None, missing=None):
    """Withdraw the sign-in tasks of_capacity filed that nobody needs any more: its tools are signed in there now, or
    the position is gone from that account (a task filed when a move put it there without them) or from every
    account (a task filed for a move refused for want of them, where it never ran: of_review on PR 277). 2026-11-17: two tasks still named an account that both positions
    had left one and two days before (of_architect, from of_conductor's sweep of the founder's tasks,
    msg 01a1e8df-76f1). sessions: {config dir: live_sessions(dir)}; asks: the asks view's rows (of_asks);
    missing(position, dir): [(org/id, entry)] not signed in. Returns [(ask id, reason)] withdrawn."""
    now = now or time.time()
    recs = load_cache().get("_signin_open") or []
    if not recs:
        return []
    if asks is None:
        import of_asks
        asks = of_asks.current_asks()["asks"]
    me = actor()
    open_ = {a.get("text"): a for a in asks
             if a.get("state") == "open" and a.get("kind") == "task" and a.get("position") == me}
    keep, out, gone = [], [], []
    for r in recs:
        a = open_.get(r.get("title"))
        if not a:  # done, withdrawn or answered: nothing left to follow
            continue
        d, pos, tools = r.get("dir"), r.get("position"), set(r.get("tools") or [])
        where = d if r.get("moved", True) else None  # None: any account
        on = any(x.get("name") == pos for k, xs in sessions.items() if where in (None, k) for x in xs)
        # withdrawn as signed in only when every tool reads signed in: an unknown (a failed claude mcp list, an
        # unreadable inventory) keeps the task (of_review, PR 338)
        left = [i for i, _ in (missing or unconfirmed_signins)(pos, d, now=now) if i in tools] if on else []
        if on and left:
            keep.append(r)
            continue
        why = (f"{', '.join(sorted(i.split('/', 1)[-1] for i in tools))} signed in on {short(d)}" if on else
               f"{pos} no longer runs on {short(d)}" if where else f"{pos} no longer runs on any account")
        out.append((a["event_id"], why))
        gone.append(r)
        log(f"balance: {'would withdraw' if dry_run else 'withdrew'} the founder's sign-in task "
            f"{a['event_id'][:13]}: {why}")
        if not dry_run:
            of_events.emit("ask_withdrawn", {"ask_id": a["event_id"], "reason": why, "by": me},
                           position=a.get("position"), session=a.get("session_id"))
    if not dry_run:
        cache = load_cache()
        cache["_signin_open"] = keep
        for r in gone:  # a new need on that account files a new task at once, not a day later
            for i in r.get("tools") or []:
                ((cache.get("_signin_tasks") or {}).get(r.get("dir")) or {}).pop(i, None)
        save_cache(cache)
    return out


def add_bound(needs, seen, positions, dirs, docs=None, now=None, run=None):
    """Add the position's account-bound tools to what each session needs ("bound:<org>/<id>"), and to each account
    what is signed in there, with "bound:known" where `claude mcp list` was read. In place; nothing without a
    catalogue."""
    docs = tool_docs() if docs is None else docs
    if not docs:
        return
    entries = {}
    for p in positions:
        sid = ((p.get("holder") or {}).get("session") or "").strip()
        if sid in needs:
            b = bound_tools(p.get("name"), docs)
            needs[sid] = needs_with_labels(needs[sid], granted_labels(p.get("name"), docs)) | {"bound:" + i for i, _ in b}
            entries.update(b)
    for d in dirs:
        if not entries or mcp_servers(d, now, run) is None:
            continue
        have = {"bound:" + i for i, e in entries.items() if signed_in(e, d, now, run)} | {"bound:known"}
        seen[d] = (set(seen.get(d) or ()) | have) if seen.get(d) is not None else have


MOVE_ALLOWED_H = 2  # how long a holder's yes to a move over its background work holds (allow_move)


def allow_move(hours=MOVE_ALLOWED_H, reason=None, session=None, now=None):
    """The holder's yes that fill, relief and restore may move its session although background work runs under it
    (background_work): `of capacity allow-move`, run in that session, records `of.capacity_move_allowed` for it,
    good for `hours` (at most a day). Returns the epoch it holds until."""
    sid = session or os.environ.get("CLAUDE_CODE_SESSION_ID")
    if not sid:
        raise MoveError("run it in the session whose background work may stop (no CLAUDE_CODE_SESSION_ID here)")
    now = now or time.time()
    until = now + max(0.1, min(float(hours), 24.0)) * 3600
    of_events.emit("capacity_move_allowed", {"session": sid, "until": _iso(until), "reason": reason or ""},
                   session=sid)
    return until


def moves_allowed(now=None, conn=None):
    """{session: epoch until} of the holders' yeses (allow_move) recorded in the last day."""
    now = now or time.time()
    try:
        if conn is None:
            import of_store
            conn = of_store.connect()
        rows = conn.execute("SELECT payload FROM event WHERE name = 'of.capacity_move_allowed' AND ts >= ?",
                            (_iso(now - 86400),)).fetchall()
    except Exception:  # noqa: BLE001 - no store: no yes, the work stays protected
        return {}
    out = {}
    for (payload,) in rows:
        try:
            d = json.loads(payload)
            out[d["session"]] = max(out.get(d["session"], 0), _ts(d["until"]) or 0)
        except (ValueError, KeyError, TypeError):
            continue
    return out


def background_work(sessions, allowed=None, now=None, procs=None):
    """{session: [commands]} of the live sessions with background work running under them (background_processes:
    its shells and monitors; or the harness's own "shell" status), which a move's exit would stop, less those whose
    holder said yes for now (allow_move). Fill, relief and restore leave these; rescue does not, since a session
    stopped on its limit cannot work at all. 2026-11-22: a relief move took a user organization's keeper off an
    account about to stall while two production windows were open; their restore, close and watchdog died with the
    old process, and the note listing them was right but nobody had agreed."""
    procs = procs or background_processes
    now = now or time.time()
    out = {}
    for xs in sessions.values():
        for x in xs:
            sid = x.get("session")
            if not sid or x.get("status") not in ("idle", "shell", "waiting") or (allowed or {}).get(sid, 0) > now:
                continue
            cmds = procs(x["pid"]) if x.get("pid") else []
            if cmds or x.get("status") == "shell":
                out[sid] = cmds or ["(background shells: the session's own status)"]
    return out


BG_TOLD_S = 6 * 3600  # one notice per session in this time when a planned move waits on its background work


def tell_background_waits(would, holding, positions, sender, of_bin, cache, now, log=print, send=None):
    """Tell each holder whose session a fill, relief or restore move would have taken, but its background work
    holds (background_work), why it stays and how to say yes: one `of send` per session in BG_TOLD_S, its time kept
    in `cache["_bg_told"]` (pruned past that). Returns the positions told."""
    told = {k: v for k, v in (cache.get("_bg_told") or {}).items() if now - v < BG_TOLD_S}
    by_sid = {((p.get("holder") or {}).get("session") or "").strip(): p for p in positions}
    out = []
    for m in would:
        sid = m.get("session")
        if sid not in holding or str(m.get("reason") or "").startswith("rescue") or sid in told:
            continue
        p = by_sid.get(sid) or {}
        to = f"{p['_org']}:{p['name']}" if p.get("_org") else m["position"]
        cmds = holding[sid]
        shown = "; ".join(c.splitlines()[0][:80] for c in cmds[:3]) + (f"; and {len(cmds) - 3} more" if len(cmds) > 3
                                                                        else "")
        text = (f"of_capacity: the balancer would move your session from {short(m['from'])} to {short(m['to'])} "
                f"({m.get('reason')}), and does not: {len(cmds)} background process(es) run under it, which a move's "
                f"exit stops ({shown}). It waits until they end. If they may stop now, run `of capacity allow-move` "
                f"(a yes for {MOVE_ALLOWED_H} h); the move's note then lists each one first, to re-attach. If your "
                "account stops you on its limit first, a rescue moves you anyway and they stop then.")
        try:
            if send:
                send(to, text)
            else:
                subprocess.run([sys.executable, of_bin, "send", to, "--from", sender, text], capture_output=True,
                               text=True, timeout=60, env=dict(os.environ, OF_AUTOMATION="1", SSH_AUTH_SOCK=""))
        except (OSError, subprocess.SubprocessError) as e:
            log(f"balance: {m['position']}: the notice of its background work was not sent ({e})")
            continue
        told[sid] = now
        out.append(m["position"])
    cache["_bg_told"] = told
    return out


def held_back(position_name, docs=None):
    """{"plugin:<name>"} of the plugins the position's organization keeps out of every session it starts, whatever the
    account holds (`tools_excluded`, of_tools.excluded_plugins): no account gives them, so none is a need that a move,
    a restore or a veto can serve. 2026-11-21: a user organization held both Cloudflare plugins back from 11-19, and a
    restore still moved its cloud keeper off an account for "cloudflare missing", on calls from before the hold."""
    docs = tool_docs_all() if docs is None else docs
    if not docs or not position_name:
        return set()
    try:
        import of_tools
        _, _, doc = of_tools.find_position(position_name, docs)
        return {"plugin:" + str(x).split("@", 1)[0] for x in of_tools.excluded_plugins(doc)}
    except Exception:  # noqa: BLE001 - not in a listed organization: nothing held back
        return set()


def drop_held_back(needs, positions, docs=None):
    """Take each session's held-back plugins (held_back) out of what it needs. In place."""
    docs = tool_docs_all() if docs is None else docs
    if not docs:
        return
    for p in positions:
        sid = ((p.get("holder") or {}).get("session") or "").strip()
        if sid in needs:
            gone = held_back(p.get("name"), docs)
            if gone:
                needs[sid] = {x for x in needs[sid] if x.split("#", 1)[0] not in gone}


def tools_for(p, sid, target, log=print):
    """(argv, settings keys) of the position's tool profile for a session on `target` (of_tools.launch_parts:
    --mcp-config and allowedMcpServers / enabledPlugins), as of spawn passes them; ([], {}) without a catalogue."""
    if not p or not p.get("name"):
        return [], {}
    try:
        import of_tools
        return of_tools.launch_parts(p["name"], sid, target)
    except Exception as e:  # noqa: BLE001 - a position outside any catalogue, or a broken one (of tools check)
        if type(e).__name__ != "ToolsError":
            log(f"tools: no profile for {p['name']} ({type(e).__name__}: {e}); the account's own tools apply")
        return [], {}


TIER_SCALE = {"default_claude_ai": 1, "default_claude_max_5x": 5, "default_claude_max_20x": 20}  # Pro, Max 5x, Max 20x
RESUME_USD_PER_MTOK = 8.0  # a moved session's first turn writes its whole context to the new account's 1-hour cache
RESUME_SHARE_MAX = 0.10    # of the target's 5-hour window
RESUME_WEEK_PCT = 1.0      # or, with no 5-hour measure, percent of its week (about $20-30 on Max 20x, $1.2 on Pro)
WEEK_IN_WINDOWS = 3.7      # a week holds about 3.7 full 5-hour windows (docs/capacity.md, Balancing: 1% of a week was
                           # about 3.7% of a 5-hour window)


def rate_tier(d):
    try:
        with open(account_file(d)) as fh:
            return (json.load(fh).get("oauthAccount") or {}).get("organizationRateLimitTier")
    except Exception:
        return None


def tier_of(d, policy=None):
    """The account's plan tier: capacity.yaml `tiers:` for config dir D, which overrides a profile not yet refreshed
    after a plan change, else the profile's own (rate_tier)."""
    pol = load_policy() if policy is None else policy
    tiers = pol.get("tiers") or {}
    if isinstance(tiers, dict):
        tiers = {os.path.expanduser(k): v for k, v in tiers.items() if isinstance(k, str)}
        return tiers.get(d) or rate_tier(d)
    return rate_tier(d)


def _apply_policy_tiers(rows, policy):
    """Each row's tier from the policy balance() was given, when it names one: status() set it from the file's policy,
    and a `tiers:` override passed in would otherwise be lost (of_review, PR 385)."""
    for r in rows:
        r["tier"] = tier_of(r["config_dir"], policy) or r.get("tier")


def context_tokens(transcript):
    """The session's context at its last main-thread response: what a resume writes to the new account's cache."""
    try:
        size = os.path.getsize(transcript)
        with open(transcript, "rb") as fh:
            fh.seek(max(0, size - 3_000_000))
            lines = fh.read().decode("utf-8", "replace").splitlines()
    except Exception:
        return 0
    for ln in reversed(lines):
        if '"usage"' not in ln or '"assistant"' not in ln:
            continue
        try:
            j = json.loads(ln)
        except ValueError:
            continue
        if j.get("isSidechain"):
            continue
        u = (j.get("message") or {}).get("usage") or {}
        return u.get("cache_read_input_tokens", 0) + u.get("cache_creation_input_tokens", 0) + u.get("input_tokens", 0)
    return 0


TIER_RANK = {"default_claude_max_20x": 3, "default_claude_max_5x": 2, "default_claude_ai": 1}
# $ per 1% of the week by plan, for ordering only, when an account's own week is not measured yet (2026-11-09:
# ~/.claude-d $25, ~/.claude-b $29, ~/.claude-c on Max 5x $19; Pro about 1/20 of an Ultra)
TIER_WEEK_USD = {"default_claude_max_20x": 26.0, "default_claude_max_5x": 19.0, "default_claude_ai": 1.3}
# 2026-11-19, after relief moved a Fable session to Pro: "Fable now runs on usage credits. Fable was included
# in Pro as a promotion until November 16, and now requires usage credits."
CREDITS_ONLY = {"claude-fable": ("default_claude_ai",)}


def model_fits(model, tier):
    """False when the session's model runs on that plan only with usage credits (CREDITS_ONLY), which are never used:
    the session would stand on Claude Code's dialog there. An unknown model or tier fits: no evidence, no veto."""
    if not isinstance(model, str):
        return True
    return not any(model.startswith(family) and tier in tiers for family, tiers in CREDITS_ONLY.items())


def blocked_until(r, now):
    """0 when the account accepts work by its last probe, else when it will again: the latest reset among the
    windows that stop it (inf when it is rejected and no window says until when). A window whose reset has passed
    stops nothing."""
    if not r.get("logged_in"):
        return float("inf")
    until = 0.0
    for w in (r.get("windows") or {}).values():
        if not isinstance(w, dict):
            continue
        u = w.get("utilization")
        if w.get("status") == "rejected" or (u is not None and u >= 100):
            until = max(until, _ts(w.get("resets_at") or "") or float("inf"))
    if r.get("status") == "rejected" and not until:
        until = float("inf")
    return until if until > now else 0.0


RESTING = ("parked", "finished")  # a position's registry status under which its session is no balancer's work


def resting(p):
    """Whether position `p` is parked or finished: its session is not moved (fill, relief, restore, rescue) nor woken.
    2026-11-18: on the founder's OF-31 answer a user organization parked 27 positions to 11-23 whose sessions stayed
    live; a move or a wake would only spend a resume on them."""
    return str((p or {}).get("status") or "").split("#")[0].strip() in RESTING


def recent_remote_moves(now, conn=None):
    """Count arrivals by account because config paths belong to the sending machine."""
    conn = conn or of_events._conn()
    since = of_events.now_iso(now - 15 * 60)
    # The seconds prefix uses the (name, ts) index. The time comparison accepts timestamps with or without fractions.
    return dict(conn.execute(
        "SELECT json_extract(payload, '$.workplace.account') AS account, count(*) FROM event "
        "WHERE name = 'of.holder_changed' AND ts >= ? AND julianday(ts) BETWEEN julianday(?) AND julianday(?) "
        "AND host_id <> ? AND account <> '' "
        "AND account IS NOT json_extract(payload, '$.previous_workplace.account') "
        "GROUP BY account", (since[:19], since, of_events.now_iso(now), of_events.machine_id())))


RESCUE_MOVES = 40  # a stopped session waits for nothing: one run moves them all (each move about 0.3-1.6 min; 2026-11-20:
                   # with 6 a run, 12 stops at once left the second half a whole 5-minute run more)


def rescue_plan(rows, sessions, positions, stopped, policy, now, skip=(), wcalib=None, tools=None, remote_moves=None,
                woken=None, models=None):
    """Pure. The invariant (founder, 2026-11-10): no session stands on a usage limit while another account accepts
    work. `stopped`: {session: epoch of its limit stop}, read from its transcript (limit_stop), an observation. A
    stopped holder between turns whose account refuses work, or whose wake there did not take, goes elsewhere.
    Predicted room, burn rates, calibrations and resume costs never veto this; they size relief and fill. An account
    with a session stopped after its last probe is taken as stopped (the probe lags up to 30 minutes).
    Targets: accounts that accept work and are not about to stop (5-hour under relief_at, week under week_max), else
    any that accepts; the most capacity left first: observed free percent times the account's measured $ per 1%
    of its week (else its plan's, TIER_WEEK_USD), so a fresh Pro does not outrank an Ultra with a third of its week
    left; each move counts rescue_step points against its target, so a batch spreads. Production (`hold`) first, then priority tiers, then the oldest
    stop. A holder between turns on an account the probe saw refuse work for rescue_ahead_min (60) or longer yet
    goes too, after every stopped one: it would stop on its next turn. tools: ({session: tools_used}, {dir: what
    it has}); among accounts not about to stop, one with every plugin the session used comes first, else any (its
    note says what is missing: a stopped session without a plugin can still work). `skip`: sessions whose move failed lately.
    Returns moves, at most rescue_moves; the rest go next run."""
    pos_by_session = {((p.get("holder") or {}).get("session") or "").strip(): p for p in positions}
    acct = {r["config_dir"]: r for r in rows}
    step = policy.get("rescue_step", 2)

    def cur(r, w):  # utilization now: a window whose reset has passed is empty
        x = (r.get("windows") or {}).get(w) or {}
        return (x.get("utilization") or 0) if (_ts(x.get("resets_at") or "") or float("inf")) > now else 0

    accepting = accepting_accounts(rows, sessions, stopped, now)
    stranded = stranded_wakes(woken, stopped, accepting, now)
    targets = [acct[d] for d in accepting]
    if not targets:
        return []
    taken = {r["config_dir"]: (remote_moves or {}).get(r.get("account"), 0) for r in targets}

    needs, seen = tools or ({}, {})
    models = models or {}

    def key(r, sid=None):
        ok = cur(r, "five_hour") < policy["relief_at"] and cur(r, "seven_day") < policy["week_max"]
        miss = any(x.startswith(VETO) for x in lacking(needs.get(sid) or (), seen.get(r["config_dir"])))
        room = 100 - max(cur(r, "five_hour"), cur(r, "seven_day")) - step * taken[r["config_dir"]]
        usd = (wcalib or {}).get(r["config_dir"]) or TIER_WEEK_USD.get(r.get("tier"), 1.0)
        # an account about to stop comes last even with the plugin: 2026-11-15, two sessions using Cloudflare went
        # onto one at 99% of its week, stopped there within two minutes and were rescued again without it
        return (not ok, miss, -room * usd, -TIER_RANK.get(r.get("tier"), 0), r["config_dir"])
    ahead = policy.get("rescue_ahead_min", 60) * 60
    cands = []
    for d in acct:
        # the probe saw this account refuse work for rescue_ahead_min or longer yet: a holder between turns there
        # stops on its next turn (2026-11-11: storefront-hosts_keeper sat on spent ~/.claude-d with a check due at 06:48Z), so it
        # goes too, after the stopped ones. Within the hour a window reopens before most idle holders get work, and
        # each move costs a resume
        until = blocked_until(acct[d], now)
        # a probe with no reading (logged_in None: a timeout, a dropped link) is no evidence the account refuses work:
        # only its stopped sessions go (2026-11-11: the founder's Mac on a mobile hotspot, of_platform's check)
        doomed = bool(until) and until - now >= ahead and acct[d].get("logged_in") is not None
        for s in sessions.get(d, []):
            if d in accepting and s["session"] not in stranded:
                continue
            p = pos_by_session.get(s["session"])
            is_stopped = s["session"] in stopped
            if not (is_stopped or doomed) or not p or s.get("status") not in ("idle", "shell", "waiting") \
                    or s["session"] in skip or resting(p):
                continue
            cands.append((not is_stopped, p["name"] not in policy["hold"], priority_tier(p, policy),
                          stopped.get(s["session"], until), p["name"], s["session"], d))
    moves = []
    for later, _, _, since, name, sid, d in sorted(cands):
        if len(moves) >= policy.get("rescue_moves", RESCUE_MOVES):
            break
        t = min((r for r in targets if r["config_dir"] != d and model_fits(models.get(sid), r.get("tier"))),
                key=lambda r: key(r, sid), default=None)
        if t is None:  # only its own account accepts work, or none that does fits its model: the wake is tried there
            continue
        taken[t["config_dir"]] += 1
        if later:
            why = f"its account does not accept work until {_iso(since) if since != float('inf') else 'an unknown time'}"
        else:
            why = stranded.get(sid) or f"stopped on its account's usage limit since {_iso(since)}"
        moves.append({"position": name, "session": sid, "from": d, "to": t["config_dir"], "rate": 0.0,
                      "reason": f"rescue: {why}; {short(t['config_dir'])} accepts work"})
    return moves


def run_dirs(rows):
    """A balancer run skips a logged-out account (logged_in False) only when it has no live sessions. A probe with no
    reading (logged_in None: a timeout, a dropped link) is no evidence the account is gone; blocked_until takes it as
    refusing work, so its stopped sessions are rescued and nothing is moved onto it. 2026-11-15: an account's week
    ran out and its probes timed out for half an hour; the run left its sessions out, so a dozen stood stopped there
    while another account accepted work. On 2026-11-24 a login expired under live sessions. The run includes that
    account so it can rescue those sessions."""
    return [r["config_dir"] for r in rows if r.get("logged_in") is not False or live_sessions(r["config_dir"])]


def stall_report(rows, sessions, positions, stopped, moves, now, woken=None):
    """Explain each remaining stop that could have been rescued to another account."""
    pos_by_session = {((p.get("holder") or {}).get("session") or "").strip(): p for p in positions}
    moved = {m["session"]: m for m in moves}

    accepting = accepting_accounts(rows, sessions, stopped, now)
    stranded = stranded_wakes(woken, stopped, accepting, now)
    if not accepting:
        return []
    out = []
    for d, xs in sessions.items():
        for s in xs:
            if s["session"] not in stopped or (d in accepting and s["session"] not in stranded):
                continue
            m = moved.get(s["session"])
            if m and m.get("done"):
                continue
            p = pos_by_session.get(s["session"])
            if resting(p):  # parked or finished: rescue leaves it, so it is no stall (of_review, PR 333)
                continue
            why = (f"move failed: {m.get('error')}" if m and m.get("done") is False
                   else "no position in any registry" if not p
                   else f"session status {s.get('status')}" if s.get("status") not in ("idle", "shell", "waiting")
                   else stranded.get(s["session"], "a recent move of it failed, or over this run's rescue_moves"))
            out.append({"session": s["session"], "position": p["name"] if p else None, "account": d,
                        "since": _iso(stopped[s["session"]]), "why": why})
    return out


def accepting_accounts(rows, sessions, stopped, now):
    """Accounts that accept work now: no window of the last probe stops them, and no session on them stopped
    after that probe."""
    out = []
    for r in rows:
        seen = _ts(r.get("observed_at") or "") or 0
        if not blocked_until(r, now) and not any(stopped.get(s["session"], 0) > seen
                                                  for s in sessions.get(r["config_dir"], [])):
            out.append(r["config_dir"])
    return out


def pool_numbers(rows, sessions, rates, wcalib, now):
    """The capacity question's numbers, one line per account: week and 5-hour use, when it reopens if it is stopped,
    its sessions and their spend now."""
    lines = []
    for r in rows:
        if not r.get("logged_in"):
            continue
        w = r.get("windows") or {}
        f, wk = (w.get("five_hour") or {}).get("utilization"), (w.get("seven_day") or {}).get("utilization")
        until = blocked_until(r, now)
        xs = sessions.get(r["config_dir"], [])
        load = sum(rates.get(s["session"], 0.0) for s in xs)
        lines.append(f"- {short(r['config_dir'])} ({r.get('account') or '?'}, {r.get('tier') or 'plan unknown'}): week "
                     f"{wk if wk is not None else '?'}%" + (f", 5 hours {f}%" if f is not None else "")
                     + (f", stopped until {_iso(until)}" if until and until != float('inf') else
                        ", stopped (no reset given)" if until else ", accepts work")
                     + f"; {len(xs)} sessions, ${load:.0f}/h now"
                     + (f"; ${wcalib[r['config_dir']]:.0f} per 1% of its week" if (wcalib or {}).get(r["config_dir"]) else ""))
    return "\n".join(lines)


def invariant_step(state, stalls, accepting, rescued, spent, now, numbers="", window_s=5 * 3600):
    """Pure bookkeeping of the invariant across runs (of_architect's review of the rescue, 2026-11-11). The founder must
    never be the monitor again.
    state: {"stalled": [session ids], "runs": {session: runs stalled}, "rescues": {session: [epochs]},
    "told_pool": epoch}; stalls: stall_report(); accepting: accepting_accounts(); rescued: [(session, position)]
    moved by rescue this run; spent: holders stopped on a limit while no account accepts work.
    Returns (state, actions):
    - ("event", payload) when the stalled set changes, the empty set too (a stall's duration is measurable), with the
      accounts that accepted work then;
    - ("self", text) for a stall that survived two runs (mid-turn, a failed move, over the cap): work for of_capacity;
    - ("pool", text) at most once per 5-hour window when the pool is short (a session rescued twice within one
      5-hour window: the pool is running out, not a move gone wrong) or spent (no account accepts work): work for
      of_capacity, which files the founder's capacity question itself with the numbers (a money decision reaches him
      only as its owner's ask, of_conductor, 2026-11-11, msg 01a1c956). Rescues go on either way."""
    st = {"stalled": list(state.get("stalled") or []), "runs": dict(state.get("runs") or {}),
          "rescues": {k: [x for x in v if now - x < window_s] for k, v in (state.get("rescues") or {}).items()},
          "told_pool": state.get("told_pool") or 0}
    st["rescues"] = {k: v for k, v in st["rescues"].items() if v}
    actions = []
    ids = sorted(s["session"] for s in stalls)
    if ids != sorted(st["stalled"]):
        actions.append(("event", {"stalled": stalls, "accepting": sorted(accepting)}))
    st["stalled"] = ids
    runs = {sid: st["runs"].get(sid, 0) + 1 for sid in ids}
    for s in stalls:
        if runs[s["session"]] == 2:
            actions.append(("self", f"Invariant broken for two balancer runs: {s['position'] or s['session']} stopped on "
                                    f"a usage limit on {short(s['account'])} since {s['since']} ({s['why']}), while "
                                    f"{', '.join(short(a) for a in sorted(accepting))} accept work. Find why and "
                                    "move it, or fix what stops the rescue (docs/capacity.md, \"The invariant\")."))
    st["runs"] = runs
    short_ = []
    for sid, name in rescued:
        if st["rescues"].get(sid):
            short_.append(name or sid)
        st["rescues"].setdefault(sid, []).append(now)
    if (short_ or spent) and now - st["told_pool"] >= window_s:
        what = (f"no account accepts work, and {len(spent)} session(s) stand on a limit" if spent else
                f"{', '.join(short_)} had to be rescued twice within one 5-hour window, so the accounts it moves to "
                "fill as fast as it moves")
        actions.append(("pool",
                        "Capacity question for the founder (of_capacity's balancer, once per 5-hour window): the pool "
                        f"of Claude accounts is {'spent' if spent else 'short'}: {what}. Rescues go on by themselves; "
                        "his call is money: wait for the accounts to reopen, or add capacity. Accounts now:\n"
                        + numbers + "\nOne more Max 20x account holds about $2,600 of list-price work a week "
                        "(measured $25-29 per 1% of a week); its price is his to check. Unless an ask of yours on it "
                        "is open, file it yourself: of ask in the AGENTS.md form, --tags money and a --due."))
        st["told_pool"] = now
    return st, actions


def decide(rows, sessions, positions, rates, calib, policy, now, stopped=None, skip=(), failed=(), connectors=None,
           contexts=None, wcalib=None, remote_moves=None, woken=None, models=None, holding=()):
    """Pure. Rescue first (observed stops, never vetoed by a prediction), then relief, restore (a holder back to its
    tools) and fill (balance_plan) for the rest. `holding`: sessions whose background work runs with no yes from
    their holder (background_work); only rescue takes them."""
    rescue = rescue_plan(rows, sessions, positions, stopped or {}, policy, now, skip=failed, wcalib=wcalib,
                         tools=connectors, remote_moves=remote_moves, woken=woken, models=models)
    incoming = {}
    for m in rescue:
        incoming[m["to"]] = incoming.get(m["to"], 0.0) + (rates or {}).get(m["session"], 0.0)
    rest = balance_plan(rows, sessions, positions, rates, calib, policy, now,
                        skip=set(skip) | {m["session"] for m in rescue} | set(holding), connectors=connectors,
                        contexts=contexts, wcalib=wcalib, stopped=dict(stopped or {}), incoming=incoming,
                        remote_moves=remote_moves, models=models)
    return rescue + rest


def balance_plan(rows, sessions, positions, rates, calib, policy, now, skip=(), connectors=None, contexts=None,
                 wcalib=None, stopped=(), incoming=None, remote_moves=None, models=None):
    """Pure. rows: status rows; sessions: {dir: live sessions}; rates: {session: $/h}; calib: {dir: $ per 1%
    of its 5-hour window}; connectors: ({session: claude.ai connectors it uses}, {dir: connectors seen there}).
    Fill never moves a session onto an account that lacks a connector or plugin it uses; relief does for a
    connector (the move's note says what is missing), never for a plugin (2026-11-11: aws_keeper lost Cloudflare).
    Restore, between them, moves a holder that lacks a plugin or account-bound tool where it runs to an account that
    holds them all; `stopped` sessions ({session: epoch of its limit stop}) are left to rescue and the wake, and
    `incoming` ({dir: $/h}) is what rescue sends each account in the same plan. Returns [{position, session, from, to, rate,
    reason}]: restore makes at most restore_moves, and fill adds only while the plan holds fewer than max_moves."""
    needs, seen = connectors or ({}, {})
    models = models or {}

    def holds_all(sid, d, src=None):
        """Every plugin and account-bound tool the session uses is read present on account `d`, and every connector
        it has where it runs (`src`). lacking() counts a side it could not read as present, which vetoes nothing but
        vouches for no target (of_review, PR 325: a restore onto an account whose tools were never read, its note
        saying they are there). A plugin counts only where `claude mcp list` answered, since only that reads its
        sign-in; a connector only where the connectors were read (Codex review, PR 328: a restore kept Cloudflare and
        lost Slack)."""
        have = seen.get(d)
        if have is None:
            return False
        gone_at_src = lacking(needs.get(sid) or (), seen.get(src)) if src else set()
        for x in needs.get(sid) or ():
            if x.startswith("plugin:"):
                ok = "plugins:known" in have and "connectors:known" in have and x in have
            elif x.startswith("bound:"):
                ok = "bound:known" in have and x in have
            else:
                ok = x in gone_at_src or ("connectors:known" in have and x in have)
            if not ok:
                return False
        return True

    def prior_calib(r, cal=None):
        """An account not yet calibrated: the others' $ per 1% scaled by plan tier (Pro is 1/20 of Max 20x)."""
        cal = calib if cal is None else cal
        mine = TIER_SCALE.get(r.get("tier"))
        known = sorted(cal[x["config_dir"]] / TIER_SCALE[x.get("tier")] for x in rows
                       if cal.get(x["config_dir"]) and TIER_SCALE.get(x.get("tier")))
        return known[len(known) // 2] * mine if known and mine else None

    def lacks(sid, d):  # fill: a missing connector or plugin
        return bool(lacking(needs.get(sid) or (), seen.get(d)))

    def lacks_plugin(sid, d):  # relief: a missing plugin or account-bound tool (connectors as before: the note says)
        return any(x.startswith(VETO) for x in lacking(needs.get(sid) or (), seen.get(d)))
    pos_by_session = {((p.get("holder") or {}).get("session") or "").strip(): p for p in positions}
    acct = {r["config_dir"]: r for r in rows if r.get("logged_in")}

    def win(r, w):
        x = (r.get("windows") or {}).get(w) or {}
        return x.get("utilization"), _ts(x.get("resets_at") or "")

    def stalled(r):
        f, _ = win(r, "five_hour")
        wk, _ = win(r, "seven_day")
        return (f is not None and f >= policy["relief_at"]) or (wk is not None and wk >= policy["week_max"]) \
            or r.get("status") == "rejected" or week_runs_out(r)

    def week_runs_out(r):
        """Its week reaches week_max within relief_ahead_h at the current load, before it resets: relieve it now,
        while its sessions still run (2026-11-08: ~/.claude-e at 95% with 39 sessions, a fresh ~/.claude-d empty)."""
        wk, wk_reset = win(r, "seven_day")
        wcal = (wcalib or {}).get(r["config_dir"])
        load = sum(rates.get(s["session"], 0.0) for s in sessions.get(r["config_dir"], []))
        if wk is None or not wk_reset or not wcal or load <= 0:
            return False
        hours_to_cap = (policy["week_max"] - wk) * wcal / load
        return hours_to_cap < min(policy.get("relief_ahead_h", 6), (wk_reset - now) / 3600)

    def movable(d, relief=False):
        # On an account about to stall, a session with background shells or one already stopped on the limit
        # dialog stands anyway: relief takes it (its shells stop, listed in its note). 2026-11-07: ten Acme
        # sessions stood on ~/.claude at 100% because relief took idle sessions only. Fill takes idle ones only.
        # Positions in `hold` (production) move only by relief, off an account exhausted or about to be, and they go
        # first there: a stalled keeper costs the most (founder, ask 44a3b1f9, 2026-11-08). Fill never takes them.
        # Positions in `stay` move neither by fill nor by relief: only rescue takes them, off an account that refuses
        # work, to the one with the most room (2026-11-16: the founder reaches of_conductor from his phone, signed in
        # to the Claude app on that session's account; a move breaks the link until he signs in again).
        ok = ("idle", "shell", "waiting") if relief else ("idle",)
        out = []
        for s in sessions.get(d, []):
            p = pos_by_session.get(s["session"])
            held = bool(p) and p["name"] in policy["hold"]
            if not p or (held and not relief) or p["name"] in (policy.get("stay") or ()) \
                    or s.get("status") not in ok or s["session"] in skip or resting(p):
                continue
            out.append((rates.get(s["session"], 0.0), p["name"], s["session"]))
        return sorted(out, key=lambda x: (x[1] not in policy["hold"], tier(x[1]), -x[0], x[1]))

    def tier(name):
        return priority_tier(next((p for p in positions if p["name"] == name), {}), policy)

    added = dict(incoming or {})

    def room_of(sink, horizon_h=None):
        """$/h the account can still take: under fill_to of its 5-hour window and within its remaining week, sized
        by its own calibration or, without one, by plan tier from the others'. Also the $ a resume may cost there.
        An account that reports no 5-hour window but has a measured week is sized by its week alone: on 2026-11-10
        three Max 20x accounts had shown no 5-hour window in 225 probes each while carrying $100-115/h, and the
        tier prior scaled from the Max 5x one ($376 a window) said they had no room, so two sessions stood on the
        5x account's limit while the others had a third of their week left. A week just reset, with no measure of
        its own yet, is measured by the others' week scaled by tier; it still needs its own week reading (use and
        reset), which caps the room."""
        d = sink["config_dir"]
        f, f_reset = win(sink, "five_hour")
        load = sum(rates.get(s["session"], 0.0) for s in sessions.get(d, [])) + added.get(d, 0.0)
        cal = calib.get(d) or prior_calib(sink)
        if not cal and f is not None:
            # a 5-hour reading and no 5-hour measure anywhere (no account past 3% of its window): sized from the week's
            # $ per 1%, its own or the others' by tier. 2026-11-20: an account just upgraded to Max 20x read 0%
            # and 0% and took nothing, while another account spent $270/h at 98% of its week
            wk_cal = (wcalib or {}).get(d) or prior_calib(sink, wcalib or {})
            cal = wk_cal / WEEK_IN_WINDOWS if wk_cal else None
        # a week just reset has no measure of its own yet: the others' week, scaled by tier, sizes it (2026-11-12:
        # ~/.claude-g reset to 0% looked to have no room, and fill and relief left it empty). Only with the account's
        # own week reading, use and reset, which caps the room below; without one, unknown is not infinite
        # (of_review, PR 55: a target at 90% of its week with no reset took $408/h)
        wk0, wk0_reset = win(sink, "seven_day")
        week_only = f is None and wk0 is not None and bool(wk0_reset) \
            and bool((wcalib or {}).get(d) or prior_calib(sink, wcalib or {}))
        if f is None or not f_reset:  # no 5-hour window open yet: a whole window ahead, nothing used
            f, f_reset = 0, now + 5 * 3600
        if week_only:
            room = float("inf")
        elif cal:
            hours = max(0.25, (f_reset - now) / 3600)
            room = (policy["fill_to"] - (f + load * hours / cal)) * cal / hours
        else:
            room = 0.0  # unknown capacity is not infinite (2026-11-07: a new Pro account)
        wk, wk_reset = win(sink, "seven_day")
        wcal = (wcalib or {}).get(d) or prior_calib(sink, wcalib or {})
        if wk is not None and wk_reset and wcal:  # what it takes must last until its week resets (or the horizon)
            hours_w = max(1.0, (wk_reset - now) / 3600)
            if horizon_h:
                hours_w = min(hours_w, horizon_h)
            room = min(room, ((policy["week_max"] - 3 - wk) * wcal - load * hours_w) / hours_w)
        # with no 5-hour measure (Max accounts report none), a resume may cost a share of the week instead
        resume_max = cal * 100 * RESUME_SHARE_MAX if cal else (wcal or 0) * RESUME_WEEK_PCT
        return room, resume_max

    def resume_ok(sid, resume_max):
        return (contexts or {}).get(sid, 0) * RESUME_USD_PER_MTOK / 1e6 <= resume_max

    def relief_horizon(r):
        """Hours a relief target must carry what it takes: a day, or only until the source's 5-hour window reopens
        when that window alone stops it (the sessions go back to work there; fill may bring them back)."""
        h = policy.get("relief_horizon_h", 24)
        f, f_reset = win(r, "five_hour")
        wk, _ = win(r, "seven_day")
        if f is not None and f >= policy["relief_at"] and f_reset and (wk is None or wk < policy["week_max"]) \
                and not week_runs_out(r):
            h = min(h, max(1.0, (f_reset - now) / 3600))
        return h

    def waits_out(r):
        """Stalled only by a 5-hour window that reopens soon, with the week fine: waiting beats moving. 2026-11-07:
        relief moved 14 sessions off ~/.claude-e at 97% of a window reopening in under an hour, onto a small Pro account
        that overflowed at once and held them for two hours more."""
        f, f_reset = win(r, "five_hour")
        wk, _ = win(r, "seven_day")
        return (r.get("status") != "rejected" and f is not None and f >= policy["relief_at"] and f_reset
                and f_reset - now <= policy.get("relief_wait_min", 90) * 60
                and (wk is None or wk < policy["week_max"]) and not week_runs_out(r))

    moves = []

    def remote_load(target, rate):
        """Size each arrival like the first local move onto its account, whose rate we can measure."""
        account = target.get("account")
        count = (remote_moves or {}).get(account, 0)
        if count:
            rate = next((m["rate"] for m in moves if acct[m["to"]].get("account") == account), rate)
        return count * rate

    # 1. relief: an account about to stall sheds sessions to accounts that can take them (room, resume cost), unless
    #    the window it hit reopens soon
    for d, r in acct.items():
        if not stalled(r) or waits_out(r):
            continue
        # a target with no reading at all is no target (headroom None; of_review, PR 55: it raised a TypeError here)
        targets = sorted((x for x in acct.values()
                          if not stalled(x) and x["config_dir"] != d and headroom(x) is not None),
                         key=lambda x: -free_capacity(x, (wcalib or {}).get(x["config_dir"])))
        for rate, name, sid in movable(d, relief=True):
            if len(moves) >= policy.get("relief_moves", policy["max_moves"]):
                break
            for t in targets:  # relief: the target must last a day, not its whole week (the source stalls otherwise)
                if not model_fits(models.get(sid), t.get("tier")):
                    continue
                room, resume_max = room_of(t, horizon_h=relief_horizon(r))
                room -= remote_load(t, rate)
                if rate <= room and resume_ok(sid, resume_max) and not lacks_plugin(sid, t["config_dir"]):
                    moves.append({"position": name, "session": sid, "from": d, "to": t["config_dir"], "rate": rate,
                                  "reason": "relief: the account is about to stall"})
                    td = t["config_dir"]
                    added[td] = added.get(td, 0.0) + rate
                    break
    # 1b. restore: a holder without a plugin or account-bound tool it uses where it runs (a rescue moves a session
    #     without one when no account that has it accepts work; fill and relief never move it toward its tools) goes to
    #     an account that holds them all, by fill's tests: not stalled (the week projection included), its rate within
    #     the room, its resume within the cap; the most room first. 2026-11-18: a user organization's cloud keeper ran
    #     14 hours without Cloudflare after a rescue, while the account with it had room from 8 hours after it.
    #     of_review, PR 325: a check by current use alone put a holder on an account relief was shedding
    planned = {m["session"] for m in moves}

    def stopped_after_probe(r):
        seen_at = _ts(r.get("observed_at") or "") or 0
        return any((stopped.get(x["session"]) or 0) > seen_at for x in sessions.get(r["config_dir"], [])) \
            if isinstance(stopped, dict) else False
    restored = 0
    for d in sorted(sessions):  # a source whose own probe failed still has holders to restore (Codex review, PR 328)
        for rate, name, sid in movable(d):
            if restored >= policy.get("restore_moves", 2):
                break
            if sid in planned or sid in stopped:
                continue
            miss = sorted(x for x in lacking(needs.get(sid) or (), seen.get(d)) if x.startswith(VETO))
            if not miss:
                continue
            best = None
            for t in acct.values():
                td = t["config_dir"]
                # a target needs a week reading, as fill's sinks do, accepts work by its windows, and saw no stop after
                # its probe (Codex review, PR 328)
                if td == d or stalled(t) or not win(t, "seven_day")[1] or blocked_until(t, now) \
                        or not model_fits(models.get(sid), t.get("tier")) or stopped_after_probe(t) \
                        or not holds_all(sid, td, d):
                    continue
                room, resume_max = room_of(t)
                room -= remote_load(t, rate)
                if room < max(rate, policy["min_rate"]) or not resume_ok(sid, resume_max):
                    continue
                if best is None or (room, td) > best:
                    best = (room, td)
            if best is None:
                continue
            td = best[1]
            names = ", ".join(sorted({x.split(":", 1)[1].split("#", 1)[0].split("/")[-1] for x in miss}))
            moves.append({"position": name, "session": sid, "from": d, "to": td, "rate": rate,
                          "reason": f"restore: {names} missing on {short(d)}; {short(td)} holds all it uses and has "
                                    f"room"})
            added[td] = added.get(td, 0.0) + rate
            planned.add(sid)
            restored += 1
    # 2. fill: the account whose week resets first takes load until its 5-hour window is projected full; one with no
    #    room left, or none that fits what can move, passes the turn to the next, which still resets before its
    #    sources (2026-11-12: ~/.claude-a, resetting 3 hours before a freshly reset
    #    ~/.claude-g, had no room, and fill moved nothing while ~/.claude ran toward its weekly limit)
    sinks = sorted((r for r in acct.values() if not stalled(r) and win(r, "seven_day")[1]),
                   key=lambda r: win(r, "seven_day")[1])
    for sink in sinks:
        if len(moves) >= policy["max_moves"]:
            break
        d = sink["config_dir"]
        room, resume_max = room_of(sink)
        if room < policy["min_rate"]:
            continue
        week_reset = win(sink, "seven_day")[1]
        sources = [x for x in acct.values() if x["config_dir"] != d and (win(x, "seven_day")[1] or 0) > week_reset]
        cands = sorted((c + (x["config_dir"],) for x in sources for c in movable(x["config_dir"])),
                       key=lambda c: (tier(c[1]), -c[0], c[1]))
        planned = {m["session"] for m in moves}  # relief took it already: one move per session and run (2026-11-11)
        before = len(moves)
        for rate, name, sid, src in cands:
            if sid in planned or len(moves) >= policy["max_moves"] or rate < policy["min_rate"] \
                    or rate + remote_load(sink, rate) > room \
                    or not model_fits(models.get(sid), sink.get("tier")) or lacks(sid, d):
                continue
            if not resume_ok(sid, resume_max):
                continue  # its first turn would eat too much of the sink's 5-hour window
            moves.append({"position": name, "session": sid, "from": src, "to": d, "rate": rate,
                          "reason": f"fill: its week resets first; 5-hour window projected under {policy['fill_to']}%"})
            room -= rate
        if len(moves) > before:
            break  # one sink per run
    return moves


LEFT_DIALOG_S = 2 * 3600  # how long after its /exit of_capacity still answers for an exit dialog in a session's pane


def close_left_exit_dialogs(now=None, log=print, dry_run=False, conn=None, agent_of=None, read=None, key=None):
    """Close with Esc ("Stay": the session stays as it was, its background work runs on) every exit dialog that
    of_capacity's own /exit opened in the last LEFT_DIALOG_S and nobody answered. Returns the panes.

    2026-11-13: a relief move typed /exit while the session was in a turn (a background shell's update); Claude Code
    ran the queued /exit after the move had given up and reported the dialog closed. Two keepers' panes stood on
    "Background work is running" from about 19:56Z and 20:22Z, holding their organization's gated runs, until its
    throughput owner asked at 21:18Z. A dialog a person may have opened is left alone: a session
    a person typed into after the /exit is skipped."""
    now = now or time.time()
    conn = conn or of_events._conn()
    since = _iso(now - LEFT_DIALOG_S)
    exits = {}
    for ts, pl in conn.execute("SELECT ts, payload FROM event WHERE name = 'of.injected_prompt' AND ts >= ?", (since,)):
        try:
            j = json.loads(pl or "{}")
        except ValueError:
            continue
        sid = j.get("target_session")
        if j.get("injector") == "of_capacity" and str(j.get("reason") or "").endswith(": exit") and sid:
            exits[sid] = max(exits.get(sid) or "", ts)
    closed = []
    for sid, ts in sorted(exits.items()):
        typed = False
        for (pl,) in conn.execute("SELECT payload FROM event WHERE name = 'of.human_prompt' AND session_id = ? "
                                  "AND ts > ?", (sid, ts)):
            try:
                typed = typed or json.loads(pl or "{}").get("origin") == "human"
            except ValueError:
                pass
        if typed:
            continue
        a = (agent_of or _agent_by_session)(sid)
        if not a or not a.get("pane_id"):
            continue
        pane = a["pane_id"]
        if _exit_dialog((read or _pane_lines)(pane)) is None:
            continue
        log(f"balance: {pane} (session {sid[:8]}) still shows the exit dialog of_capacity's /exit of {ts} opened: "
            f"{'would close' if dry_run else 'closed'} it with Esc (Stay; its background work runs on)")
        if not dry_run:
            (key or (lambda p, k: _herdr("pane", "send-keys", p, k)))(pane, "esc")
        closed.append(pane)
    return closed


def _movable_positions(positions, dirs, sessions, dry_run, log):
    live = {s["session"] for xs in sessions.values() for s in xs}
    background = {s["session"] for xs in sessions.values() for s in xs if s.get("kind") == "bg"}
    movable = []
    for p in positions:
        name = p["name"]
        sid = ((p.get("holder") or {}).get("session") or "").strip()
        followed = continuation(dirs, sid) if sid else None
        if followed:
            successor, evidence, resolved = followed
            if not resolved:
                log(f"balance: {name}'s session {sid[:8]} has an unresolved continuation at {successor} "
                    f"({evidence[0]}); not moved")
                continue
            log(f"balance: {name}'s session {sid[:8]} continued in {successor[:8]} ({evidence[0]}); "
                "not moved until the registry names it")
            if dry_run or successor not in live:
                continue
            event_id = of_events.stable_id("holder_changed_continued_in", name, sid, successor)
            # SessionStart can record the same handoff before balance sees the transcript.
            try:
                recorded = of_events._conn().execute(
                    "SELECT 1 FROM event WHERE name = 'of.holder_changed' "
                    "AND json_extract(payload, '$.previous_session') = ? "
                    "AND json_extract(payload, '$.new_session') = ? LIMIT 1", (sid, successor)).fetchone()
            except (OSError, sqlite3.Error) as e:
                log(f"balance: {name}: could not check whether the handoff was recorded ({e})")
            else:
                if not recorded:
                    of_events.emit("holder_changed", {"position": name, "previous_session": sid, "new_session": successor,
                                                     "evidence": "continued-in: " + "; ".join(evidence),
                                                     "reason": "continued-in"},
                                   event_id=event_id, position=name, session=successor, org=p.get("_org"))

            def no_proposal(reason):
                log(f"balance: {name}: no registry proposal ({reason}); "
                    f"the structure keeper rebinds holder.session to {successor}")

            if p.get("_root"):
                registry = os.path.join(p["_root"], "registry", "positions.yaml")
                work = os.path.join(STATE_DIR, "capacity", "moves", f"continued-in-{event_id}")
                try:
                    propose_registry(registry, name, out_dir=work, session=successor, previous_session=sid,
                                     on_no_edit=no_proposal)
                except OSError as e:
                    no_proposal(e)
            else:
                no_proposal("no registry path")
        elif sid in background:
            log(f"balance: {name}'s session {sid[:8]} runs in the background daemon (kind bg), outside the pane; "
                "not moved")
        else:
            movable.append(p)
    return movable


def balance(positions, dry_run=False, log=print, policy=None, now=None, ask=None):
    """One balancing run: read capacity (probing at most every 30 min), measure each session's spend over the
    last 30 minutes, plan, and move (between turns, in the same herdr pane). Returns the plan."""
    policy = policy or load_policy()
    now = now or time.time()
    if not dry_run and _reboot_pauses_balance(now, log):
        return []
    import fcntl
    lockf = os.path.join(STATE_DIR, "capacity", "balance.lock")
    of_events.own_dir(os.path.dirname(lockf))
    # opened as the other state files are (of_events.open_own; of_server on PR 545)
    try:
        lock = os.fdopen(_own_fd(lockf), "a")
    except OSError as e:   # never a run without its lock: skipped, and said (of_server on PR 566)
        log(f"balance: skipped: its lock {lockf} cannot be opened ({e})")
        return []
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        log("balance: another run is in progress")
        return []
    if not dry_run:
        clear_replan()  # this run reads every stop so far; the stop watch names the later ones
    rows = status(positions, now=now)
    dirs = run_dirs(rows)
    if not dry_run:
        for row in rows:
            d = row["config_dir"]
            try:
                ensure_statusline(d, log=log)
            except (OSError, ValueError) as e:
                log(f"balance: could not configure statusLine for {d}: {e}")
        try:
            prune_statusline_files(now)
        except OSError as e:
            log(f"balance: status line files not pruned: {e}")
    try:  # agent sessions stay in bypass (founder, 2026-11-08)
        heal_permission_modes(log=log, dirs=dirs, dry_run=dry_run)
    except Exception as e:
        log(f"balance: permission modes not checked: {e}")
    try:  # an exit dialog our own /exit opened after its move gave up (2026-11-13)
        close_left_exit_dialogs(now=now, log=log, dry_run=dry_run)
    except Exception as e:
        log(f"balance: left exit dialogs not checked: {e}")
    sessions = {d: live_sessions(d) for d in dirs}
    movable = _movable_positions(positions, [r["config_dir"] for r in rows], sessions, dry_run, log)
    try:
        prune_move_backups({x.get("name") for xs in sessions.values() for x in xs if x.get("name")}, now=now,
                           log=log, dry_run=dry_run)
    except Exception as e:
        log(f"balance: move backups not pruned: {e}")
    try:
        reconcile_signin_tasks(sessions, now=now, log=log, dry_run=dry_run)
    except Exception as e:
        log(f"balance: sign-in tasks not reconciled: {e}")
    try:  # RFC 0008 §3.1: Muse's training reading follows its settings
        sync_muse_training()
    except Exception as e:
        log(f"balance: Muse's training reading not synced: {e}")
    try:  # sessions stopped on a limit their own account no longer has (a reset, a reopened window)
        wake_stopped(rows, sessions, movable, now=now, log=log, dry_run=dry_run)
    except Exception as e:
        log(f"balance: stopped sessions not woken: {e}")
    index = current_index(dirs, now)
    rates = burn_rates(dirs, now, index)
    calib = {r["config_dir"]: calibrate(r, now, index) for r in rows if r.get("logged_in")}
    cache0 = load_cache()
    wcalib = {r["config_dir"]: calibrate_week(r, now, index, week_history(cache0, r["config_dir"], now))
              for r in rows if r.get("logged_in")}
    cache = load_cache()
    recent = {sid: t for sid, t in (cache.get("_balanced") or {}).items()
              if now - t[0] < t[1] and not rest_lifted(sid, t, sessions, dirs)}
    _apply_policy_tiers(rows, policy)
    needs = {x["session"]: tools_used(find_transcript(d, x["session"]) or "")
             for d, xs in sessions.items() for x in xs if x.get("status") in ("idle", "shell", "waiting")}
    contexts = {x["session"]: context_tokens(find_transcript(d, x["session"]) or "")
                for d, xs in sessions.items() for x in xs if x.get("status") == "idle"}
    models = {x["session"]: last_model(find_transcript(d, x["session"]))
              for d, xs in sessions.items() for x in xs if x.get("status") in ("idle", "shell", "waiting")}
    # connectors from claude mcp list (None: unknown, no veto); plugins from the config dir's files, less those whose
    # server the same list shows signed out
    seen = {d: account_tools(connectors_seen(d), with_labels(plugins_ready(d), d)) for d in dirs}
    drop_held_back(needs, positions)
    add_bound(needs, seen, positions, dirs)
    stopped = session_stops(sessions)
    woken = wake_history(cache, sessions)
    prior_wakes = {sid: wake for sid, wake in woken.items() if wake["at"] < now}
    failed = {sid for sid, t in recent.items() if len(t) > 2 and t[2] == "fail"}
    try:
        remote_moves = recent_remote_moves(now)
    except (OSError, sqlite3.Error) as e:
        log(f"balance: recent moves on other machines unavailable ({e})")
        remote_moves = {}
    holding = background_work(sessions, moves_allowed(now), now)
    plan_ = decide(rows, sessions, movable, rates, calib, policy, now, stopped=stopped, skip=set(recent),
                   failed=failed, connectors=(needs, seen), contexts=contexts, wcalib=wcalib,
                   remote_moves=remote_moves, woken=prior_wakes, models=models, holding=holding)
    if holding:  # the moves its background work held back: their holders are told why, once in a while
        would = decide(rows, sessions, movable, rates, calib, policy, now, stopped=stopped, skip=set(recent),
                       failed=failed, connectors=(needs, seen), contexts=contexts, wcalib=wcalib,
                       remote_moves=remote_moves, woken=prior_wakes, models=models)
        would = [m for m in would if m["session"] in holding and not str(m.get("reason") or "").startswith("rescue")]
        for m in would:
            log(f"balance: {m['position']} not moved ({m['reason']}): {len(holding[m['session']])} background "
                "process(es) run under it, with no yes from it (`of capacity allow-move`)")
        if would and not dry_run:
            cache = load_cache()
            told = tell_background_waits(would, holding, positions, capacity_position(policy) or "of_capacity",
                                         os.path.join(os.path.dirname(os.path.realpath(__file__)), "of"), cache, now,
                                         log=log)
            save_cache(cache)
            if told:
                log(f"balance: told {', '.join(told)} why they stay")
    untrusted = {}
    offline = bool(plan_) and not dry_run and not api_online()
    if offline:
        log("balance: the API does not answer a connect (of_net.online); no moves this run, the plan waits")
    for m in plan_:
        log(f"balance: {m['position']} {short(m['from'])} -> {short(m['to'])} (${m['rate']:.0f}/h; {m['reason']})")
        if dry_run or offline:
            continue
        if not str(m.get("reason") or "").startswith("rescue"):
            late = replan_due(stopped)
            if late:
                log(f"balance: {len(late)} session(s) stopped on a usage limit during this run; it ends here, and the "
                    "next run rescues them first")
                break
            now_s = next((x for x in live_sessions(m["from"]) if x.get("session") == m["session"]), None)
            if now_s and background_work({m["from"]: [now_s]}, moves_allowed(), time.time()):
                log(f"balance: {m['position']} not moved: background work started under it since the plan")
                m["done"], m["error"] = False, "background work started under it since the plan"
                continue
        p = next((x for x in positions if x["name"] == m["position"]), None)
        why = balance_why(m.get("reason"))
        try:  # only idle holders are planned (no background shells); their scheduled tasks are in the note
            r = move(p, m["to"], allow_shells=True, log=lambda s: None, why=why, positions=positions,
                     of_bin=os.path.join(os.path.dirname(os.path.realpath(__file__)), "of"),
                     allow_unsigned=str(m.get("reason") or "").startswith("rescue"), ask=ask)
            m["done"] = True
            recent[m["session"]] = (now, policy.get("cooldown_h", 2) * 3600)  # no ping-pong
            of_events.emit("capacity_balanced", dict(m, pane=r.get("pane")), position=m["position"],
                           session=m["session"])
        except MoveError as e:
            m["done"], m["error"], m["stuck"] = False, str(e), bool(e.stuck)
            recent[m["session"]] = (now, failed_hold_s(e), "fail", e.untrusted or None)
            of_events.emit("capacity_balanced", dict(m), position=m["position"], session=m["session"])
            log(f"balance: {m['position']} not moved: {e}")
            if e.untrusted:
                untrusted.setdefault(e.untrusted, []).append(m["position"])
            if e.stuck:  # a pane left in a dialog loses every message typed into it (aws_keeper, 2026-11-07)
                if ask:
                    ask(None, task=stuck_task(m["position"], e), due="+30m")
                log("balance: stopped this run; a pane is stuck")
                break
    stalls = stall_report(rows, sessions, positions, stopped, plan_, now, woken=woken)
    accepting = accepting_accounts(rows, sessions, stopped, now)
    if stalls:  # the invariant is checked, not assumed (2026-11-10: the founder was the one who noticed)
        log(f"balance: {len(stalls)} session(s) still stopped on a usage limit while another account accepts work: "
            + "; ".join(f"{s['position'] or s['session'][:8]} ({s['why']})" for s in stalls))
    if not dry_run:
        where = {x["session"]: d for d, xs in sessions.items() for x in xs}
        spent = [sid for sid in stopped if where.get(sid) not in accepting] if not accepting else []
        rescued = [(m["session"], m["position"]) for m in plan_ if m.get("done") and m["reason"].startswith("rescue")]
        cache = load_cache()
        state, actions = invariant_step(cache.get("_invariant") or {"stalled": cache.get("_stalled") or []}, stalls,
                                        accepting, rescued, spent, now,
                                        numbers=pool_numbers(rows, sessions, rates, wcalib, now))
        cache["_invariant"] = state
        save_cache(cache)
        of_bin = os.path.join(os.path.dirname(os.path.realpath(__file__)), "of")
        carded = set()
        sender = capacity_position(policy)
        still_stopped = stopped.keys() - {m["session"] for m in plan_ if m.get("done")}
        to, route_note = invariant_route(sender, positions, still_stopped)
        for kind, x in actions:
            if kind == "event":
                of_events.emit("capacity_stall", x)
                continue
            if kind == "pool" and policy.get("account_cards") is False:
                continue  # the pool is the shared accounts': its question comes from one contour only (watch)
            if not to:
                if kind == "self" and kind in carded:
                    continue  # one card per run names every stalled session
                carded.add(kind)
                text, options = owner_card(kind, stalls, accepting, spent,
                                           pool_numbers(rows, sessions, rates, wcalib, now), route_note)
                if route_note and kind == "pool":
                    text = f"{route_note}\n{text}"
                if ask and not dry_run:
                    ask(text, options) if options else ask(text)
                log(f"balance: invariant {kind}: {'the owner has a card' if ask else text}")
                continue
            if route_note:
                x = f"{route_note}\n{x}"
            r = subprocess.run([sys.executable, of_bin, "send", to, "--from", sender, x], capture_output=True, text=True,
                               timeout=60, env=dict(os.environ, OF_AUTOMATION="1", SSH_AUTH_SOCK=""))
            log(f"balance: invariant {kind}: {(r.stdout or r.stderr).strip()[-160:]}")
    if plan_ and not dry_run:
        cache = load_cache()
        cache["_balanced"] = recent
        asked = set(cache.get("_trust_asked") or [])
        new_folders = {f: ps for f, ps in untrusted.items() if f not in asked}
        if new_folders and ask:
            from of_locale import tr
            ask(tr("Trust these folders in another Claude account, so the balancer can move their positions? No "
                   "account marks them trusted, so no move starts: the session would stop on the folder-trust dialog, "
                   "and the tool may not press \"Yes, I trust\". Folders and positions: {folders}. Without a decision "
                   "these positions stay on their current account and stop when its limit runs out.",
                   folders="; ".join(f"{f} ({', '.join(ps)})" for f, ps in new_folders.items())),
                tr("trust them in the target account") + "|" + tr("leave the positions where they are"))
            cache["_trust_asked"] = sorted(asked | set(new_folders))
        save_cache(cache)
    return plan_


# ------------------------------------------------------- listener processor
#
# RFC 0001 §5.1a: the balancer's spend comes from the store by cursor, not from rereading transcripts.
# The listener ticks it every 5 minutes: new transcript_record rows (id > cursor) with a message_id go
# into view_capacity_spend, one row per API response, kept 6 hours. Until the store's backfill gives
# every usage row of the last 6 hours a message_id, the view is incomplete and the balancer keeps the
# transcript cursor; once it is complete, the view is rebuilt once and becomes the source. The balance
# itself (moves take minutes) runs as a detached `of capacity balance`, one at a time (a lock).

SPEND_DDL = """
CREATE TABLE IF NOT EXISTS view_capacity_spend (message_id TEXT PRIMARY KEY, session_id TEXT, epoch REAL,
  cost REAL, config_dir TEXT);
CREATE INDEX IF NOT EXISTS view_capacity_spend_epoch ON view_capacity_spend (epoch);
"""


def _meta(conn, key, value=None):
    if value is None:
        r = conn.execute("SELECT value FROM listener_meta WHERE key = ?", (key,)).fetchone()
        return r[0] if r else None
    conn.execute("INSERT OR REPLACE INTO listener_meta VALUES (?, ?)", (key, str(value)))


def row_cost(inp, out, cread, cw, cw5, cw1):
    if cw5 is None and cw1 is None:
        cw1, cw5 = cw or 0, 0
    return ((inp or 0) * PRICES["in"] + (out or 0) * PRICES["out"] + (cw1 or 0) * PRICES["cw1h"]
            + (cw5 or 0) * PRICES["cw5"] + (cread or 0) * PRICES["cr"]) / 1e6


def store_complete(conn, now, keep_s=SPEND_KEEP_S):
    """Every usage row of the last `keep_s` seconds carries a message_id (the backfill is done)."""
    since = time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(now - keep_s))
    r = conn.execute("SELECT count(*) FROM transcript_record WHERE timestamp >= ? AND input_tokens IS NOT NULL "
                     "AND message_id IS NULL", (since,)).fetchone()
    return r[0] == 0


def _owns(conn, mid, sid):
    """Whether session `sid` may write message `mid` into the view. A fork (a side question asked in a
    session) copies the session's records under its own id, and its Stop can come first while the session is
    in a long turn: the response belongs to the session whose earliest response in the view is older."""
    row = conn.execute("SELECT session_id FROM view_capacity_spend WHERE message_id = ?", (mid,)).fetchone()
    if not row or row[0] == sid:
        return True
    first = lambda s: conn.execute("SELECT min(epoch) FROM view_capacity_spend WHERE session_id = ?",
                                   (s,)).fetchone()[0]
    mine, theirs = first(sid), first(row[0])
    return mine is not None and theirs is not None and mine < theirs


def ingest_spend(conn, now, keep_s=SPEND_KEEP_S, batch=5000):
    """Advance the cursor over transcript_record into view_capacity_spend. Returns rows read."""
    conn.executescript(SPEND_DDL)
    since = time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(now - keep_s))
    if _meta(conn, "capacity_view_complete") != "1" and store_complete(conn, now, keep_s):
        conn.execute("DELETE FROM view_capacity_spend")  # rebuild once, now that old rows have message ids
        first = conn.execute("SELECT min(id) FROM transcript_record WHERE timestamp >= ?", (since,)).fetchone()[0]
        _meta(conn, "capacity_tr_cursor", (first or 1) - 1)
        _meta(conn, "capacity_view_complete", 1)
    cur = _meta(conn, "capacity_tr_cursor")
    if cur is None:
        first = conn.execute("SELECT min(id) FROM transcript_record WHERE timestamp >= ?", (since,)).fetchone()[0]
        cur = (first or 1) - 1
    cur, n = int(cur), 0
    # transcript_own leaves out a fork's copies of its parent's records (of_platform, 2026-11-06: a fork is
    # marked in the transaction of its first rows, so a reader by id never sees a copy before its mark);
    # an older store without it falls back to transcript_record and the _owns rule
    own = conn.execute("SELECT 1 FROM sqlite_master WHERE name = 'transcript_own'").fetchone() is not None
    src = "transcript_own" if own else "transcript_record"
    while True:
        rows = conn.execute(
            "SELECT id, source_path, session_id, message_id, timestamp, input_tokens, output_tokens, "
            f"cache_read_tokens, cache_write_tokens, cache_write_5m_tokens, cache_write_1h_tokens "
            f"FROM {src} WHERE id > ? ORDER BY id LIMIT ?", (cur, batch)).fetchall()
        if not rows:
            break
        for rid, path, sid, mid, ts, inp, out, cr, cw, cw5, cw1 in rows:
            if mid and inp is not None:
                m = _CONFIG_DIR_RE.match(path or "")
                t = _ts(ts or "")
                if m and t and t >= now - keep_s:
                    if f"{os.sep}subagents{os.sep}" in path:
                        sid = path.split(os.sep)[-3]
                    if not own and not _owns(conn, mid, sid):
                        continue
                    conn.execute("INSERT OR REPLACE INTO view_capacity_spend VALUES (?,?,?,?,?)",
                                 (mid, sid, t, row_cost(inp, out, cr, cw, cw5, cw1), m.group(1)))
        cur, n = rows[-1][0], n + len(rows)
    _meta(conn, "capacity_tr_cursor", cur)
    conn.execute("DELETE FROM view_capacity_spend WHERE epoch < ?", (now - keep_s,))
    return n


def store_index(conn):
    """The view in spend_index()'s shape, or None while the store is not complete."""
    try:
        if _meta(conn, "capacity_view_complete") != "1":
            return None
        return {mid: [t, sid, cost, d] for mid, sid, t, cost, d in
                conn.execute("SELECT message_id, session_id, epoch, cost, config_dir FROM view_capacity_spend")}
    except Exception:
        return None


def spawn_balance():
    """A detached `of capacity balance` (moves take minutes; the listener must not wait)."""
    of_path = os.path.join(os.path.dirname(os.path.realpath(__file__)), "of")
    logf = os.path.join(STATE_DIR, "capacity", "balance.log")
    of_events.own_dir(os.path.dirname(logf))
    env = dict(os.environ, OF_AUTOMATION="1", SSH_AUTH_SOCK="")
    with _log_file(logf) as fh:
        subprocess.Popen([sys.executable, of_path, "capacity", "balance"], stdout=fh, stderr=fh, env=env,
                         start_new_session=True, stdin=subprocess.DEVNULL)


TICK_LOG_MAX = 1 << 20


def _own_fd(path):
    """of_events.open_own: the file at PATH in OF's state folder, opened only as a regular file of this user with one
    name, never through a link, and with no wait on open, as the other state files are (of_server's hand-over 58681935
    and verdict on organic-framework PR 545, through of_platform, messages 01a2046b-ceb8 and 01a2049c-37f5)."""
    return of_events.open_own(path)


def _log_file(path):
    """A detached run's log, opened as a state file is; one that cannot be opened costs only the log, never the run
    (of_review on PR 566)."""
    try:
        return os.fdopen(_own_fd(path), "a")
    except OSError as e:
        _say_once(("log", path), f"capacity: {path} cannot be opened ({e}); the run goes on with its output discarded")
        return open(os.devnull, "a")


def _tick_lock(log=None):
    """The capacity tick's lock file, taken without waiting; None when another tick holds it, or when it cannot be
    opened, which skips the tick and is said (never a tick without its lock; of_server on PR 566)."""
    import fcntl
    lockf = os.path.join(STATE_DIR, "capacity", "tick.lock")
    of_events.own_dir(os.path.dirname(lockf))
    try:
        lock = os.fdopen(_own_fd(lockf), "a")
    except OSError as e:
        text = f"capacity tick: skipped: its lock {lockf} cannot be opened ({e})"
        log(text) if log else _say_once(("lock", lockf), text)
        return None
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        lock.close()
        return None
    return lock


def run_tick(conn, now, log=print, spawn=None):
    """The capacity tick's work, in `of capacity tick` (spawn_tick), never in the listener's loop: the spend view, the
    loop costs, spend per goal, then a detached balance. One at a time (a lock); returns False when another runs.

    of_asks, 2026-11-13 (msg 01a1d67e-9e48): run inside the listener, this tick once held its loop for 442 s (and
    18 s, 46 s and 135 s around it) while the store was contended. No heartbeat was written meanwhile, so every
    reader took the views as stale and projected the whole log, and the founder's questions screen stuttered."""
    lock = _tick_lock(log)
    if lock is None:
        log("capacity tick: not run (another tick holds its lock, or the lock is refused)")
        return False
    try:
        t0 = time.time()
        n = ingest_spend(conn, now)
        try:
            loop_costs(conn, now)  # RFC 0005 step 5: cost per cycle for of_studio's loop card
        except Exception as e:
            log(f"capacity tick: loop costs: {e}")
        try:  # spend per goal (bin/of_spend.py; docs/registry.md, Goals, "Spend per goal"): its own view and cursor
            import of_spend
            of_spend.tick(conn, now)
        except Exception as e:
            log(f"capacity tick: spend per goal: {e}")
        if load_policy().get("auto"):
            (spawn or spawn_balance)()
        if time.time() - t0 > 30:
            log(f"capacity tick: {time.time() - t0:.0f} s ({n} transcript records read)")
        return True
    finally:
        lock.close()


def spawn_tick():
    """A detached `of capacity tick`, unless one runs: the listener only starts it and goes on."""
    lock = _tick_lock()
    if lock is None:
        return False
    lock.close()
    of_path = os.path.join(os.path.dirname(os.path.realpath(__file__)), "of")
    logf = os.path.join(STATE_DIR, "capacity", "tick.log")
    try:  # one older copy is kept; the log never grows past twice this (of_review on PR 116)
        if os.path.getsize(logf) > TICK_LOG_MAX:
            os.replace(logf, logf + ".1")
    except OSError:
        pass
    env = dict(os.environ, OF_AUTOMATION="1", SSH_AUTH_SOCK="")
    with _log_file(logf) as fh:
        subprocess.Popen([sys.executable, of_path, "capacity", "tick"], stdout=fh, stderr=fh, env=env,
                         start_new_session=True, stdin=subprocess.DEVNULL)
    return True


STOP_WATCH_S = 15   # the stop watch: a usage-limit stop starts the balancer within this, not at the next tick
TICK_EVERY_S = 300  # the capacity tick: the spend view, loop costs, spend per goal, then a balance


def _replan_path():
    return os.path.join(STATE_DIR, "capacity", "balance.replan")


def mark_replan(sessions):
    """The stop watch names the sessions it saw stop, for a balance run already under way (replan_due)."""
    of_events.own_dir(os.path.dirname(_replan_path()))
    try:
        of_events.append_own(_replan_path(), "".join(f"{sid}\n" for sid in sessions if sid))
    except OSError as e:   # the run under way misses them; the balancer the stop watch starts reads them all
        _say_once(("replan", _replan_path()), f"capacity: {_replan_path()} cannot be written ({e})")


def clear_replan():
    try:
        os.unlink(_replan_path())
    except FileNotFoundError:
        pass


def replan_due(known):
    """The sessions the stop watch saw stop since this run began that the run's plan does not know: a run yields to
    them before its next move that is not a rescue (2026-11-20: twelve sessions stopped on ~/.claude-max-1's 5-hour
    limit while a relief run moved others one by one; the first rescue came 5 to 10 minutes after the stops)."""
    try:
        return {x.strip() for x in of_events.read_own(_replan_path()).splitlines() if x.strip()} - set(known)
    except OSError:
        return set()


def _balance_busy():
    """True while a balance run holds its lock (taken and released at once when free)."""
    import fcntl
    lockf = os.path.join(STATE_DIR, "capacity", "balance.lock")
    try:
        fh = os.fdopen(_own_fd(lockf), "a")
    except OSError:
        return False
    try:
        fcntl.flock(fh, fcntl.LOCK_EX | fcntl.LOCK_NB)
        return False
    except OSError:
        return True
    finally:
        fh.close()


def new_limit_stops(conn, stopped=None):
    """The sessions whose usage-limit stop reached the store since the stop watch's cursor: the harness's synthetic
    assistant record (model <synthetic>) that each stop writes, confirmed in that session's transcript (limit_stop).
    A record reaches the store at its session's Stop hook, the second the stop happens. The cursor is the store's
    newest transcript record; its first read sets it there and reports none, so a start never replays history.

    2026-11-20, the founder asked why a move takes 10-15 minutes: of a rescue's time, the move and its first reply
    took 0.3-1.6 min, and the wait for the 5-minute tick to see the stop took 3.5-7 min (organic-framework-build,
    of_capacity's measurements; his yes to reading limits from what the sessions receive, prompt 01a1f8ec-7494)."""
    stopped = stopped or limit_stop
    top = conn.execute("SELECT max(id) FROM transcript_record").fetchone()[0] or 0
    cur = _meta(conn, "capacity_stop_cursor")
    _meta(conn, "capacity_stop_cursor", top)
    if cur is None or int(cur) >= top:
        return []
    rows = conn.execute("SELECT session_id, source_path FROM transcript_record WHERE id > ? AND id <= ? "
                        "AND type = 'assistant' AND model = '<synthetic>'", (int(cur), top)).fetchall()
    return [sid for sid, path in dict(rows).items() if sid and path and stopped(path)]


def passive_crossed(conn, now=None):
    """Watch new session readings for policy crossings and resets, using the last value of each window."""
    now = time.time() if now is None else now
    candidates = _passive_candidates(now, PASSIVE_MAX_AGE_S)
    if not candidates:
        return False
    key = "capacity_passive"
    state = json.loads(_meta(conn, key) or "{}")
    seen = state.get("mtimes", {})
    mtimes = {path: stamp for files in candidates.values() for stamp, _, path in files}
    if seen == mtimes:
        return False
    changed = {account: [f for f in files if seen.get(f[2]) != f[0]] for account, files in candidates.items()}
    crossed = False
    last = state.get("last", {})
    if any(changed.values()):
        policy = load_policy()
        thresholds = [policy[k] for k in ("fill_to", "relief_at", "week_max")]
        for d in config_dirs():
            previous = last.get(d, {})
            # Removing a session file can expose an older one among the newest five. Never replay it.
            files = [f for f in changed.get(os.path.basename(os.path.normpath(d)), ())
                     if f[0] / 1e9 >= previous.get("observed", 0)]
            reading = _newest_passive(files, now, config_dir=d)
            if not reading:
                continue
            for name, window in reading["windows"].items():
                used = window["utilization"]
                old = previous.get(name)
                if old is not None and (old - used >= 20 or any(old < threshold <= used for threshold in thresholds)):
                    crossed = True
                previous[name] = used
            previous["observed"] = _ts(reading["observed_at"])
            last[d] = previous
    _meta(conn, key, json.dumps({"mtimes": mtimes, "last": last}))
    return crossed


class ListenerProcessor:
    """of_listen processor (duck-typed: name, version, tick_s, reset, handle, tick). It wakes every STOP_WATCH_S:
    a usage-limit stop or a session reading crossing policy wakes the balancer. Every TICK_EVERY_S the capacity
    tick runs. A pending balance waits for its lock and starts as soon as it is free."""
    name = "capacity"
    version = "2"  # 2: reads transcript_own, so a fork never takes its parent's responses (rebuilds the view)
    tick_s = STOP_WATCH_S

    def __init__(self):
        self._full_at = None  # the first tick runs the full one
        self._pending = False

    def reset(self, conn):
        conn.executescript(SPEND_DDL)
        conn.execute("DELETE FROM view_capacity_spend")
        conn.execute("DELETE FROM listener_meta WHERE key IN ('capacity_tr_cursor', 'capacity_view_complete')")

    def handle(self, conn, rows):
        return False  # its input is transcript_record, read in tick by its own cursor

    def tick(self, conn, now):
        if self._full_at is None or now - self._full_at >= TICK_EVERY_S:
            self._full_at = now
            spawn_tick()  # the work runs in its own process (run_tick): the listener's loop never waits on it
        try:
            stops = new_limit_stops(conn)
            if stops:
                self._pending = True
                mark_replan(stops)
        except Exception:  # noqa: BLE001 - a store that cannot be read: the 5-minute tick still balances
            pass
        try:
            if passive_crossed(conn, now):
                self._pending = True
        except Exception:  # as for stop detection, the regular balance still runs if this input is unavailable
            pass  # the next tick can retry the files
        if self._pending and load_policy().get("auto") and not _balance_busy():
            self._pending = False
            spawn_balance()
        return False
