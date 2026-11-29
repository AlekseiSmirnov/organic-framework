//! Zero-opinion native Rust fast-path agent CLI verbs (`of-rs cli ...`, `statusline`, `hook-fast`).
//!
//! Designed to run inside read-only `$HOME` sandboxes with <10ms latency and zero Python:
//! - Writes go to the coordination server over its Unix socket (`POST /v1/batches`, `/v1/card-refs`,
//!   `/v1/messages`, `/v1/messages/take`) and never require writable `$HOME`.
//! - Reads open `of.db` strictly read-only (`SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only=1`) and
//!   load organization positions directly from verified `Benchfile.lock`.

use crate::relay::{neutralize_mentions, CoordHttpClient};
use anyhow::{anyhow, bail, Context, Result};
use chrono::{SecondsFormat, Utc};
use rusqlite::{params, Connection, OpenFlags};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use uuid::Uuid;

#[derive(Debug, Clone, Deserialize)]
struct OrgsYaml {
    #[serde(default)]
    orgs: Vec<OrgConfig>,
}

#[derive(Debug, Clone, Deserialize)]
struct OrgConfig {
    name: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    server: Option<String>,
    #[serde(default)]
    short: Option<String>,
    #[serde(default)]
    paths: Vec<String>,
}

fn expand_home(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    } else if p == "~" {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(p)
}

fn default_config_dir() -> PathBuf {
    if let Ok(v) = std::env::var("OF_CONFIG") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    let base = std::env::var("XDG_CONFIG_HOME").unwrap_or_else(|_| {
        format!(
            "{}/.config",
            std::env::var("HOME").unwrap_or_else(|_| "/tmp".into())
        )
    });
    PathBuf::from(base).join("of")
}

fn default_state_dir() -> PathBuf {
    if let Ok(v) = std::env::var("OF_STATE") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    let base = std::env::var("XDG_STATE_HOME").unwrap_or_else(|_| {
        format!(
            "{}/.local/state",
            std::env::var("HOME").unwrap_or_else(|_| "/tmp".into())
        )
    });
    PathBuf::from(base).join("of")
}

fn load_machine_id(state_dir: &Path) -> String {
    fs::read_to_string(state_dir.join("machine_id"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

fn load_hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "localhost".into())
}

fn load_orgs(config_dir: &Path) -> Vec<OrgConfig> {
    let path = std::env::var("OF_ORGS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| config_dir.join("orgs.yaml"));
    let Ok(raw) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    serde_yaml::from_str::<OrgsYaml>(&raw)
        .map(|d| d.orgs)
        .unwrap_or_default()
}

fn resolve_org(config_dir: &Path, explicit_org: Option<&str>) -> Result<OrgConfig> {
    let orgs = load_orgs(config_dir);
    let explicit = explicit_org
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(String::from);
    let env_org = std::env::var("OF_ORG")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(target) = explicit.or(env_org) {
        if let Some(found) = orgs.iter().find(|o| o.name == target) {
            return Ok(found.clone());
        }
        bail!("organization {target:?} not found in orgs.yaml");
    }
    if let Ok(cwd) = std::env::current_dir() {
        let cwd_canon = fs::canonicalize(&cwd).unwrap_or(cwd);
        for o in &orgs {
            let mut roots = Vec::new();
            if let Some(ref p) = o.path {
                roots.push(expand_home(p));
            }
            for p in &o.paths {
                roots.push(expand_home(p));
            }
            for r in roots {
                let rc = fs::canonicalize(&r).unwrap_or(r);
                if cwd_canon.starts_with(&rc) {
                    return Ok(o.clone());
                }
            }
        }
    }
    if orgs.len() == 1 {
        return Ok(orgs[0].clone());
    }
    orgs.into_iter()
        .next()
        .ok_or_else(|| anyhow!("no organization configured in orgs.yaml"))
}

fn resolve_position(explicit_from: Option<&str>) -> Result<String> {
    if let Some(p) = explicit_from.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        return Ok(p.to_string());
    }
    if let Ok(p) = std::env::var("OF_POSITION") {
        let t = p.trim();
        if !t.is_empty() {
            return Ok(t.to_string());
        }
    }
    bail!("cannot tell which position you are; pass --from <position>")
}

fn outln(s: &str) {
    let mut out = io::stdout().lock();
    if let Err(e) = writeln!(out, "{s}") {
        if e.kind() == io::ErrorKind::BrokenPipe {
            std::process::exit(0);
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
struct ShipYaml {
    server_url: Option<String>,
}

fn resolve_server_url(org: &OrgConfig, config_dir: &Path) -> Result<String> {
    if let Some(ref s) = org.server {
        let t = s.trim();
        if !t.is_empty() {
            return Ok(t.to_string());
        }
    }
    let ship_path = config_dir.join("ship.yaml");
    if let Ok(raw) = fs::read_to_string(&ship_path) {
        if let Ok(doc) = serde_yaml::from_str::<ShipYaml>(&raw) {
            if let Some(s) = doc.server_url {
                let t = s.trim();
                if !t.is_empty() {
                    return Ok(t.to_string());
                }
            }
        }
    }
    // Fallback for single-machine local setups where orgs.yaml omits `server:` and server.yaml defines host/port.
    let srv_path = config_dir.join("server.yaml");
    if let Ok(raw) = fs::read_to_string(&srv_path) {
        if let Ok(cfg) = serde_yaml::from_str::<crate::coord_server::CoordConfig>(&raw) {
            let host = cfg.host.unwrap_or_else(|| "127.0.0.1".into());
            let port = cfg.port.unwrap_or(18200);
            return Ok(format!("http://{host}:{port}"));
        }
    }
    bail!("no coordination server configured for org {}", org.name)
}

fn is_inactive_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "parked" | "closed" | "finished" | "archived" | "retired"
    )
}

fn check_recipient_active(
    positions: &[crate::relay::PositionSpec],
    target_pos: &str,
    allow_inactive: bool,
) -> Result<()> {
    let want = target_pos.trim();
    if want.is_empty() {
        return Ok(());
    }
    let Some(spec) = positions
        .iter()
        .find(|p| p.name == want)
        .or_else(|| positions.iter().find(|p| p.aliases.iter().any(|a| a == want)))
    else {
        return Ok(());
    };
    if !is_inactive_status(&spec.status) {
        return Ok(());
    }
    let msg = if !spec.redirect_to.is_empty() {
        format!(
            "recipient '{}' is {} (routed to '{}'); send to '{}' instead (or pass --allow-inactive)",
            spec.name, spec.status, spec.redirect_to, spec.redirect_to
        )
    } else {
        format!(
            "recipient '{}' is {} and has no live holder; run `of who` to pick an active position (or pass --allow-inactive)",
            spec.name, spec.status
        )
    };
    if allow_inactive {
        eprintln!("warning: {msg}");
        return Ok(());
    }
    bail!("{msg}")
}

fn check_org_recipient_active(
    config_dir: &Path,
    default_org: &OrgConfig,
    target_org: &str,
    target_pos: &str,
    allow_inactive: bool,
) -> Result<()> {
    let resolved_org = if target_org == default_org.name {
        Some(default_org.clone())
    } else {
        resolve_org(config_dir, Some(target_org)).ok()
    };
    let Some(org_cfg) = resolved_org else {
        return Ok(());
    };
    let Some(ref p) = org_cfg.path else {
        return Ok(());
    };
    let positions = crate::relay::load_positions_from_lock(&org_cfg.name, &expand_home(p));
    check_recipient_active(&positions, target_pos, allow_inactive)
}

fn session_for_position(org: &OrgConfig, pos: &str) -> String {
    if let Ok(sid) = std::env::var("OF_SESSION_ID") {
        let trimmed = sid.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    let Some(ref p) = org.path else {
        return String::new();
    };
    let root = expand_home(p);
    for spec in crate::relay::load_positions_from_lock(&org.name, &root) {
        if spec.name == pos {
            return spec.session_id;
        }
    }
    String::new()
}

fn open_ro_store(state_dir: &Path) -> Option<Connection> {
    let db = std::env::var("OF_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|_| state_dir.join("of.db"));
    if let Ok(conn) = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        let _ = conn.busy_timeout(Duration::from_secs(2));
        if conn.execute_batch("PRAGMA query_only = 1;").is_ok()
            && conn.query_row("SELECT 1 FROM sqlite_master LIMIT 1", [], |_| Ok(())).is_ok()
        {
            return Some(conn);
        }
    }
    // Inside read-only $HOME sandboxes, WAL -shm creation can fail unless immutable=1 is set.
    let uri = format!("file:{}?mode=ro&immutable=1", db.display());
    let conn = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .ok()?;
    let _ = conn.execute_batch("PRAGMA query_only = 1;");
    Some(conn)
}

fn org_card_prefix(org: &OrgConfig) -> String {
    if let Some(ref s) = org.short {
        let up = s.trim().to_uppercase();
        if !up.is_empty() {
            return up;
        }
    }
    let letters: String = org
        .name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter_map(|part| part.chars().next())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if letters.len() >= 2 {
        letters
    } else {
        org.name
            .chars()
            .filter(|c| c.is_ascii_alphabetic())
            .take(2)
            .collect::<String>()
            .to_uppercase()
    }
}

fn make_event(
    name: &str,
    org: &str,
    position: &str,
    machine_id: &str,
    payload: Value,
) -> Value {
    let eid = Uuid::now_v7().to_string();
    let ts = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let cwd = std::env::current_dir()
        .ok()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    json!({
        "of.schema": 1,
        "of.event.id": eid,
        "timestamp": ts,
        "event.name": name,
        "of.org": org,
        "gen_ai.agent.name": position,
        "of.source": "of",
        "host.id": machine_id,
        "host.name": load_hostname(),
        "of.cwd": cwd,
        "of.payload": payload,
    })
}

fn waiting_inbox_count(state_dir: &Path, org: &str, pos: &str) -> usize {
    let path = state_dir.join("relay-queues.json");
    let Ok(raw) = fs::read_to_string(&path) else {
        return 0;
    };
    let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
        return 0;
    };
    let key = format!("{org}:{pos}");
    doc.pointer(&format!("/queues/{key}"))
        .and_then(|v| {
            v.get("n")
                .and_then(|x| x.as_u64())
                .or_else(|| v.as_u64())
                .or_else(|| v.as_array().map(|a| a.len() as u64))
        })
        .unwrap_or(0) as usize
}

fn resolve_ask_id(conn: &Connection, org: &str, ref_or_id: &str) -> Option<String> {
    let q = ref_or_id.trim();
    if q.is_empty() {
        return None;
    }
    let upper = q.to_uppercase();
    // 1. Direct match by card ref in view_asks scoped strictly to org
    if let Ok(id) = conn.query_row(
        "SELECT event_id FROM view_asks WHERE COALESCE(org,'') = ?1 \
         AND (upper(json_extract(ask, '$.ref')) = ?2 \
              OR upper(json_extract(ask, '$.ref_plain')) = ?2) \
         ORDER BY ts DESC LIMIT 1",
        params![org, upper],
        |r| r.get::<_, String>(0),
    ) {
        return Some(id);
    }
    // 2. Match by exact event_id, prefix, or >=8-char suffix scoped strictly to org
    if let Ok(id) = conn.query_row(
        "SELECT event_id FROM event WHERE name IN ('of.agent_question', 'of.permission_request') \
         AND COALESCE(org,'') = ?1 \
         AND (event_id = ?2 OR event_id LIKE ?3 OR upper(json_extract(payload, '$.ref')) = ?4) \
         ORDER BY rowid DESC LIMIT 1",
        params![org, q, format!("{q}%"), upper],
        |r| r.get::<_, String>(0),
    ) {
        return Some(id);
    }
    if q.len() >= 8 {
        if let Ok(id) = conn.query_row(
            "SELECT event_id FROM event WHERE name IN ('of.agent_question', 'of.permission_request') \
             AND COALESCE(org,'') = ?1 AND event_id LIKE ?2 \
             ORDER BY rowid DESC LIMIT 1",
            params![org, format!("%{q}")],
            |r| r.get::<_, String>(0),
        ) {
            return Some(id);
        }
    }
    None
}

fn format_age_short(ts_iso: &str) -> String {
    let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts_iso) else {
        return "?m".into();
    };
    let secs = (Utc::now().timestamp() - dt.timestamp()).max(0);
    if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

fn url_encode_q(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

pub struct StatusArgs {
    pub state: String,
    pub on: Option<String>,
    pub from: Option<String>,
    pub note: Option<String>,
    pub answered: Vec<String>,
    pub done_task: Option<String>,
    pub reopen_task: Option<String>,
    pub org: Option<String>,
}

fn build_status_event_payload(
    pos: &str,
    state: &str,
    on: Option<&str>,
    note: Option<&str>,
    done_task: Option<&str>,
    reopen_task: Option<&str>,
) -> Value {
    let mut state_pl = json!({
        "position": pos,
        "state": state,
        "waiting_on": on,
        "reason": "",
        "note": "",
    });
    if let Some(on_s) = on {
        state_pl["on"] = Value::String(on_s.to_string());
    }
    if let Some(note_s) = note {
        let (clean, _) = neutralize_mentions(note_s);
        state_pl["note"] = Value::String(clean.clone());
        state_pl["reason"] = Value::String(clean);
    }
    if let Some(tid) = done_task.filter(|s| !s.trim().is_empty()) {
        state_pl["done_task"] = Value::String(tid.to_string());
    }
    if let Some(tid) = reopen_task.filter(|s| !s.trim().is_empty()) {
        state_pl["reopen_task"] = Value::String(tid.to_string());
    }
    state_pl
}

pub async fn cmd_status(args: StatusArgs) -> Result<()> {
    let valid = ["working", "waiting", "idle", "done"];
    if !valid.contains(&args.state.as_str()) {
        bail!("invalid state {:?} (expected working|waiting|idle|done)", args.state);
    }
    if args.done_task.is_some() && args.reopen_task.is_some() {
        bail!("--done-task and --reopen-task cannot be used together");
    }
    let config_dir = default_config_dir();
    let state_dir = default_state_dir();
    let org = resolve_org(&config_dir, args.org.as_deref())?;
    let pos = resolve_position(args.from.as_deref())?;
    let machine_id = load_machine_id(&state_dir);
    let server_url = resolve_server_url(&org, &config_dir)?;
    let client = CoordHttpClient::new(server_url, config_dir, state_dir.clone(), machine_id.clone());

    let need_ro = !args.answered.is_empty() || args.done_task.is_some() || args.reopen_task.is_some();
    let conn = if need_ro {
        open_ro_store(&state_dir)
    } else {
        None
    };

    let mut events = Vec::new();
    let mut closed_n = 0usize;
    if !args.answered.is_empty() {
        for item in &args.answered {
            let ask_id = conn
                .as_ref()
                .and_then(|c| resolve_ask_id(c, &org.name, item))
                .unwrap_or_else(|| item.clone());
            let mut pl = json!({
                "ask_id": ask_id,
                "ask_ids": [ask_id],
                "via": "status",
                "by": pos,
                "answer": args.note.clone().unwrap_or_else(|| "answered".into()),
            });
            if let Some(ref note) = args.note {
                pl["note"] = Value::String(note.clone());
            }
            events.push(make_event(
                "of.agent_question_answered",
                &org.name,
                &pos,
                &machine_id,
                pl,
            ));
            closed_n += 1;
        }
    }

    let resolved_done = args.done_task.as_deref().map(|item| {
        conn.as_ref()
            .and_then(|c| resolve_ask_id(c, &org.name, item))
            .unwrap_or_else(|| item.trim().to_string())
    });
    let resolved_reopen = args.reopen_task.as_deref().map(|item| {
        conn.as_ref()
            .and_then(|c| resolve_ask_id(c, &org.name, item))
            .unwrap_or_else(|| item.trim().to_string())
    });

    let state_pl = build_status_event_payload(
        &pos,
        &args.state,
        args.on.as_deref(),
        args.note.as_deref(),
        resolved_done.as_deref(),
        resolved_reopen.as_deref(),
    );
    events.push(make_event(
        "of.state_declared",
        &org.name,
        &pos,
        &machine_id,
        state_pl,
    ));

    let (st, resp) = client.post_batch_events(&org.name, &events).await?;
    let rejected_n = resp
        .get("rejected")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    if (st != 200 && st != 202) || rejected_n > 0 {
        bail!("failed to publish status (HTTP {st}): {resp}");
    }

    if closed_n > 0 {
        println!("{pos}: {closed_n} ask(s) closed as answered");
    }
    if let Some(ref raw_tid) = args.done_task {
        println!("{pos}: task {raw_tid} done (checked)");
    }
    if let Some(ref raw_tid) = args.reopen_task {
        println!("{pos}: task {raw_tid} reopened");
    }
    if args.state == "waiting" {
        if let Some(ref on) = args.on {
            println!("{pos}: waiting on {on}");
        } else {
            println!("{pos}: waiting");
        }
    } else {
        println!("{pos}: {}", args.state);
    }
    let waiting = waiting_inbox_count(&state_dir, &org.name, &pos);
    if waiting > 0 {
        println!(
            "{waiting} message(s) waiting for you (run `of inbox --mine` to read and `--take all` to take)"
        );
    }
    Ok(())
}

pub struct AskArgs {
    pub text: String,
    pub options: Option<String>,
    pub to: Option<String>,
    pub from: Option<String>,
    pub blocking: bool,
    pub tags: Option<String>,
    pub due: Option<String>,
    pub org: Option<String>,
    pub allow_inactive: bool,
}

pub async fn cmd_ask(args: AskArgs) -> Result<()> {
    let config_dir = default_config_dir();
    let state_dir = default_state_dir();
    let org = resolve_org(&config_dir, args.org.as_deref())?;
    let pos = resolve_position(args.from.as_deref())?;
    let machine_id = load_machine_id(&state_dir);
    let server_url = resolve_server_url(&org, &config_dir)?;
    let client = CoordHttpClient::new(server_url, config_dir.clone(), state_dir, machine_id.clone());

    let to = args
        .to
        .as_deref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("founder")
        .to_string();
    let (to_org, to_pos) = match to.split_once(':') {
        Some((o, p)) => (o, p),
        None => (org.name.as_str(), to.as_str()),
    };
    check_org_recipient_active(&config_dir, &org, to_org, to_pos, args.allow_inactive)?;
    let (clean_text, _) = neutralize_mentions(&args.text);
    let opts: Vec<String> = args
        .options
        .as_deref()
        .map(|s| {
            s.split('|')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let prefix = org_card_prefix(&org);
    let ev = make_event("of.agent_question", &org.name, &pos, &machine_id, json!({}));
    let ask_id = ev["of.event.id"].as_str().unwrap_or("").to_string();

    let mut payload = json!({
        "detected_by": "declared",
        "source": "declared",
        "from_position": pos,
        "to": to,
        "blocking": args.blocking,
        "text": clean_text,
        "questions": [{
            "question": clean_text,
            "options": opts,
        }],
    });
    if let Some(ref tags) = args.tags {
        let tlist: Vec<String> = tags
            .split(',')
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect();
        if !tlist.is_empty() {
            payload["tags"] = json!(tlist);
        }
    }
    if let Some(ref due) = args.due {
        payload["due"] = Value::String(due.clone());
    }

    let mut full_ev = ev;
    full_ev["of.payload"] = payload;

    // Run locked `before "file"` extensions BEFORE burning a monotonic card ref on coord server.
    if let Some(ref op) = org.path {
        if let Err(reason) = of_lua_core::hooks::run_before_extensions(&expand_home(op), "file", &full_ev) {
            bail!("ask rejected by filing extension: {reason}");
        }
    }

    let (st_ref, ref_resp) = client
        .authed(
            "POST",
            "/v1/card-refs",
            Some(&json!({
                "org": org.name,
                "prefix": prefix,
                "event_id": ask_id,
            })),
            15,
        )
        .await?;
    let card_ref = if st_ref == 200 {
        ref_resp
            .get("ref")
            .and_then(|v| v.as_str())
            .map(String::from)
    } else {
        None
    };
    let display_ref = card_ref
        .clone()
        .unwrap_or_else(|| ask_id.chars().rev().take(8).collect::<String>().chars().rev().collect());
    if let Some(ref r) = card_ref {
        full_ev["of.payload"]["ref"] = Value::String(r.clone());
    }

    let (st, resp) = client.post_batch_events(&org.name, &[full_ev]).await?;
    let rejected_n = resp
        .get("rejected")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    if (st != 200 && st != 202) || rejected_n > 0 {
        bail!("failed to publish ask (HTTP {st}): {resp}");
    }
    println!(
        "asked {to} ({display_ref}); it shows in `of asks` and stays open until answered. Meanwhile carry on with other work. When the answer reaches you elsewhere, run `of status working --answered {display_ref}`."
    );
    Ok(())
}

pub struct AsksArgs {
    pub chat: bool,
    pub all: bool,
    pub json: bool,
    pub org: Option<String>,
}

pub fn cmd_asks(args: AsksArgs) -> Result<()> {
    let state_dir = default_state_dir();
    let conn = open_ro_store(&state_dir)
        .ok_or_else(|| anyhow!("cannot open read-only event store in {}", state_dir.display()))?;

    if args.chat {
        let mut stmt = conn.prepare(
            "SELECT since, kind, text, who, ask_ids, first FROM view_ask_groups ORDER BY n",
        )?;
        let rows: Vec<(String, String, String, String, String, Option<String>)> = stmt
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })?
            .filter_map(|r| r.ok())
            .collect();

        if rows.is_empty() {
            println!("No open cards.");
            return Ok(());
        }
        let mut cards = Vec::new();
        let mut waits = Vec::new();
        for (since, kind, text, who_s, ids_s, first_s) in rows {
            let who: Vec<String> = serde_json::from_str(&who_s).unwrap_or_default();
            let ids: Vec<String> = serde_json::from_str(&ids_s).unwrap_or_default();
            let first: Value = first_s
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(Value::Null);
            let card_ref = first
                .get("ref")
                .and_then(|v| v.as_str())
                .map(String::from)
                .or_else(|| {
                    ids.first().and_then(|eid| {
                        conn.query_row(
                            "SELECT json_extract(ask, '$.ref') FROM view_asks WHERE event_id = ?",
                            params![eid],
                            |r| r.get::<_, Option<String>>(0),
                        )
                        .ok()
                        .flatten()
                    })
                })
                .unwrap_or_else(|| {
                    ids.first()
                        .map(|s| s.chars().rev().take(8).collect::<String>().chars().rev().collect())
                        .unwrap_or_else(|| "?".into())
                });
            let age = format_age_short(&since);
            let opts: Vec<String> = first
                .get("options")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|o| {
                            o.as_str().map(String::from).or_else(|| {
                                o.get("label")
                                    .and_then(|l| l.as_str())
                                    .map(String::from)
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            if kind.starts_with("blocked:") {
                waits.push((card_ref, who.join(", "), age, text));
            } else {
                cards.push((card_ref, who.join(", "), age, text, opts));
            }
        }
        if !cards.is_empty() {
            outln("Cards to answer here:");
            for (r, who, age, text, opts) in cards {
                outln(&format!("  [{r}] {who}, waiting {age}: {text}"));
                for (i, o) in opts.iter().enumerate() {
                    outln(&format!("      {}) {o}", i + 1));
                }
            }
        }
        if !waits.is_empty() {
            outln("Waits until the person is at the machine:");
            for (r, who, age, text) in waits {
                outln(&format!("  [{r}] {who}, waiting {age} (blocked in a pane): {text}"));
            }
        }
        return Ok(());
    }

    if args.json {
        let sql = if args.all {
            "SELECT event_id, COALESCE(json_extract(ask, '$.ref'), substr(event_id, -8)), COALESCE(position, ''), \
             COALESCE(state, ''), COALESCE(to_, ''), ts, COALESCE(text, ''), COALESCE(org, ''), COALESCE(kind, ''), ask \
             FROM view_asks ORDER BY ts DESC LIMIT 200"
        } else {
            "SELECT event_id, COALESCE(json_extract(ask, '$.ref'), substr(event_id, -8)), COALESCE(position, ''), \
             COALESCE(state, ''), COALESCE(to_, ''), ts, COALESCE(text, ''), COALESCE(org, ''), COALESCE(kind, ''), ask \
             FROM view_asks WHERE state IN ('open', 'escalated', 'claimed') ORDER BY ts ASC"
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, Option<String>>(9)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows.flatten() {
            let (eid, card_ref, pos, st, to, ts, text, row_org, kind, ask_s) = row;
            if let Some(ref want_org) = args.org {
                if row_org != *want_org {
                    continue;
                }
            }
            let mut item: Value = ask_s
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .filter(|v: &Value| v.is_object())
                .unwrap_or_else(|| json!({}));
            if let Some(obj) = item.as_object_mut() {
                obj.entry("event_id").or_insert_with(|| Value::String(eid));
                obj.entry("ref").or_insert_with(|| Value::String(card_ref));
                obj.entry("position").or_insert_with(|| Value::String(pos));
                obj.entry("state").or_insert_with(|| Value::String(st));
                obj.entry("to").or_insert_with(|| Value::String(to));
                obj.entry("ts").or_insert_with(|| Value::String(ts));
                obj.entry("text").or_insert_with(|| Value::String(text));
                obj.entry("org").or_insert_with(|| Value::String(row_org));
                obj.entry("kind").or_insert_with(|| Value::String(kind));
            }
            out.push(item);
        }
        outln(&serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    let sql = if args.all {
        "SELECT COALESCE(json_extract(ask, '$.ref'), substr(event_id, -8)), COALESCE(position, ''), \
         COALESCE(state, ''), COALESCE(to_, ''), ts, substr(COALESCE(text, ''), 1, 100), COALESCE(org, '') \
         FROM view_asks ORDER BY ts DESC LIMIT 50"
    } else {
        "SELECT COALESCE(json_extract(ask, '$.ref'), substr(event_id, -8)), COALESCE(position, ''), \
         COALESCE(state, ''), COALESCE(to_, ''), ts, substr(COALESCE(text, ''), 1, 100), COALESCE(org, '') \
         FROM view_asks WHERE state IN ('open', 'escalated', 'claimed') ORDER BY ts ASC"
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
        ))
    })?;
    let mut count = 0;
    for row in rows.flatten() {
        let (card_ref, pos, st, to, ts, text, row_org) = row;
        if let Some(ref want_org) = args.org {
            if row_org != *want_org {
                continue;
            }
        }
        let age = format_age_short(&ts);
        let one_line = text.replace('\n', " ");
        outln(&format!("[{card_ref}] {pos} -> {to} ({st}, {age}): {one_line}"));
        count += 1;
    }
    if count == 0 {
        outln("No open asks.");
    }
    Ok(())
}

pub struct SendArgs {
    pub target: String,
    pub text: String,
    pub from: Option<String>,
    pub reply_to: Option<String>,
    pub fyi: bool,
    pub urgent: bool,
    pub org: Option<String>,
    pub allow_inactive: bool,
}

pub async fn cmd_send(args: SendArgs) -> Result<()> {
    let config_dir = default_config_dir();
    let state_dir = default_state_dir();
    let org = resolve_org(&config_dir, args.org.as_deref())?;
    // Refuse `--from` spoofing when called interactively inside an agent session holding a position.
    let automation = std::env::var("OF_AUTOMATION").ok().as_deref() == Some("1");
    if !automation {
        if let Ok(held_pos) = std::env::var("OF_POSITION") {
            let held = held_pos.trim();
            if !held.is_empty() {
                if let Some(ref explicit) = args.from {
                    let want = explicit.trim();
                    let want_bare = want.split_once(':').map(|(_, p)| p).unwrap_or(want);
                    let held_bare = held.split_once(':').map(|(_, p)| p).unwrap_or(held);
                    if !want_bare.is_empty() && want_bare != held_bare {
                        bail!("refusing --from {explicit:?}: calling session holds position {held:?}");
                    }
                }
            }
        }
    }
    let from_pos = resolve_position(args.from.as_deref())?;
    let _ = args.urgent; // deprecated compatibility flag; ordinary sends use the same timing
    let machine_id = load_machine_id(&state_dir);
    let server_url = resolve_server_url(&org, &config_dir)?;
    let client = CoordHttpClient::new(server_url, config_dir.clone(), state_dir, machine_id);

    let (to_org, to_pos) = match args.target.split_once(':') {
        Some((o, p)) => (o.to_string(), p.to_string()),
        None => (org.name.clone(), args.target.clone()),
    };
    check_org_recipient_active(&config_dir, &org, &to_org, &to_pos, args.allow_inactive)?;
    let (clean_text, _) = neutralize_mentions(&args.text);
    let msg_id = Uuid::now_v7().to_string();
    let mut body = json!({
        "msg_id": msg_id,
        "from": format!("{}:{}", org.name, from_pos),
        "to": format!("{}:{}", to_org, to_pos),
        "text": clean_text,
        "priority": if args.fyi { "fyi" } else { "normal" },
    });
    if let Some(ref rt) = args.reply_to {
        body["reply_to"] = Value::String(rt.clone());
    }
    let (st, resp) = client.authed("POST", "/v1/messages", Some(&body), 15).await?;
    if st != 200 && st != 202 {
        bail!("send failed (HTTP {st}): {resp}");
    }
    let out_id = resp
        .get("msg_id")
        .or_else(|| resp.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or(&msg_id);
    let auth = resp
        .get("authority")
        .and_then(|v| v.as_str())
        .unwrap_or("none: no grant");
    outln(&format!("queued: {out_id} to {to_org}:{to_pos} (authority: {auth})"));
    Ok(())
}

pub struct InboxArgs {
    pub from: Option<String>,
    pub take: Option<String>,
    pub org: Option<String>,
}

pub async fn cmd_inbox(args: InboxArgs) -> Result<()> {
    let config_dir = default_config_dir();
    let state_dir = default_state_dir();
    let org = resolve_org(&config_dir, args.org.as_deref())?;
    let pos = resolve_position(args.from.as_deref())?;
    let machine_id = load_machine_id(&state_dir);
    let server_url = resolve_server_url(&org, &config_dir)?;
    let client = CoordHttpClient::new(server_url, config_dir, state_dir, machine_id);

    let who = format!("{}:{}", org.name, pos);
    let sid = session_for_position(&org, &pos);
    let q = if sid.is_empty() {
        format!("/v1/messages/queued?to={}", url_encode_q(&who))
    } else {
        format!(
            "/v1/messages/queued?to={}&session={}",
            url_encode_q(&who),
            url_encode_q(&sid)
        )
    };
    let (st, resp) = client.authed("GET", &q, None, 15).await?;
    if st != 200 {
        bail!("inbox fetch failed (HTTP {st}): {resp}");
    }
    let msgs = resp
        .get("messages")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    if msgs.is_empty() {
        outln(&format!("0 message(s) queued for {pos}"));
        return Ok(());
    }

    let take_ids: Vec<String> = match args.take.as_deref() {
        Some("all") => msgs
            .iter()
            .filter_map(|m| {
                m.get("msg_id")
                    .or_else(|| m.get("id"))
                    .and_then(|v| v.as_str())
                    .map(String::from)
            })
            .collect(),
        Some(id) => msgs
            .iter()
            .filter_map(|m| {
                m.get("msg_id")
                    .or_else(|| m.get("id"))
                    .and_then(|v| v.as_str())
            })
            .filter(|mid| *mid == id || mid.starts_with(id))
            .map(String::from)
            .collect(),
        None => Vec::new(),
    };

    let mut actually_taken = Vec::new();
    for tid in &take_ids {
        let take_path = format!("/v1/messages/{}/take", url_encode_q(tid));
        let (st_t, resp_t) = client
            .authed(
                "POST",
                &take_path,
                Some(&json!({ "to": who, "session": sid })),
                15,
            )
            .await?;
        if st_t == 200 {
            actually_taken.push(tid.clone());
        } else {
            eprintln!("inbox take {tid} failed (HTTP {st_t}): {resp_t}");
        }
    }

    outln(&format!("{} message(s) queued for {pos}", msgs.len()));
    for m in &msgs {
        let id = m
            .get("msg_id")
            .or_else(|| m.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        let f_str = m
            .get("from")
            .and_then(|v| v.as_str())
            .map(String::from)
            .unwrap_or_else(|| {
                format!(
                    "{}:{}",
                    m.get("from_org").and_then(|v| v.as_str()).unwrap_or(""),
                    m.get("from_position").and_then(|v| v.as_str()).unwrap_or("?")
                )
            });
        let text = m.get("text").and_then(|v| v.as_str()).unwrap_or("");
        let tag = if actually_taken.iter().any(|x| x == id) {
            "taken"
        } else {
            "queued"
        };
        outln(&format!("\n[{tag}] from {f_str} (msg {id})\n{text}"));
        outln(&format!("[reply: of send {f_str} --reply-to {id} \"…\"]"));
    }
    Ok(())
}

pub struct WhoArgs {
    pub org: Option<String>,
    pub json: bool,
}

#[derive(Debug, Clone, Default)]
struct PresenceRow {
    pane: String,
    state: String,
    machine_id: Option<String>,
    person: Option<String>,
    session_id: Option<String>,
}

fn build_who_rows(
    org_name: &str,
    positions_val: Option<&Value>,
    panes: &HashMap<String, PresenceRow>,
    declared: &HashMap<String, (String, String)>,
) -> Vec<Value> {
    let mut items: Vec<(String, &Value)> = Vec::new();
    if let Some(Value::Array(arr)) = positions_val {
        for v in arr {
            if let Some(name) = v.get("name").and_then(|x| x.as_str()) {
                items.push((name.to_string(), v));
            }
        }
    } else if let Some(Value::Object(map)) = positions_val {
        for (k, v) in map {
            let name = v
                .get("name")
                .and_then(|x| x.as_str())
                .unwrap_or(k)
                .to_string();
            items.push((name, v));
        }
    }
    items.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = Vec::new();
    for (name, v) in items {
        let status = v
            .get("status")
            .and_then(|x| x.as_str())
            .unwrap_or("active");
        if status == "finished" {
            continue;
        }
        let unit = v.get("unit").and_then(|x| x.as_str()).unwrap_or("");
        let sys = v.get("system").and_then(|x| x.as_str()).unwrap_or("");
        let summary = v.get("summary").and_then(|x| x.as_str()).unwrap_or("");
        let mandate = v.get("mandate").and_then(|x| x.as_str()).unwrap_or("");
        let holder = v.get("holder").cloned().unwrap_or(Value::Null);
        let pres = panes.get(&name).cloned().unwrap_or_default();
        let (dstate, won) = declared
            .get(&name)
            .cloned()
            .unwrap_or_else(|| (pres.state.clone(), String::new()));
        let state = if dstate.is_empty() {
            if pres.state.is_empty() {
                "offline".to_string()
            } else {
                pres.state.clone()
            }
        } else {
            dstate
        };
        let session_id = pres
            .session_id
            .or_else(|| {
                holder
                    .get("session")
                    .and_then(|x| x.as_str())
                    .map(String::from)
            });
        out.push(json!({
            "name": name,
            "position": name,
            "org": org_name,
            "unit": unit,
            "system": sys,
            "state": state,
            "waiting_on": won,
            "status": status,
            "summary": summary,
            "mandate": mandate,
            "pane": pres.pane,
            "holder": holder,
            "session_id": session_id,
            "machine": pres.machine_id,
            "person": pres.person,
            "stale_session": false,
        }));
    }
    out
}

pub async fn cmd_who(args: WhoArgs) -> Result<()> {
    let config_dir = default_config_dir();
    let state_dir = default_state_dir();
    let org = resolve_org(&config_dir, args.org.as_deref())?;
    let org_root = org
        .path
        .as_deref()
        .map(expand_home)
        .ok_or_else(|| anyhow!("no path for org {}", org.name))?;

    // Read full position metadata from Benchfile.lock
    let lock_raw = fs::read_to_string(org_root.join("Benchfile.lock"))
        .with_context(|| format!("reading {}/Benchfile.lock", org_root.display()))?;
    let lock_doc: Value = serde_json::from_str(&lock_raw)?;
    let pkgs = lock_doc
        .get("packages")
        .and_then(|v| v.as_object())
        .or_else(|| lock_doc.as_object());
    let mut positions_val: Option<&Value> = None;
    if let Some(p) = pkgs {
        for entry in p.values() {
            if let Some(item) = entry
                .get("configs")
                .and_then(|c| c.get("config/organization.lua"))
                .and_then(|c| c.get("values"))
                .and_then(|v| v.get("positions"))
            {
                positions_val = Some(item);
                break;
            }
        }
    }

    // Query live presence from coordination server
    let mut panes: HashMap<String, PresenceRow> = HashMap::new();
    if let Ok(server_url) = resolve_server_url(&org, &config_dir) {
        let machine_id = load_machine_id(&state_dir);
        let client = CoordHttpClient::new(server_url, config_dir, state_dir.clone(), machine_id);
        let q = format!("/v1/presence?org={}", url_encode_q(&org.name));
        if let Ok((200, resp)) = client.authed("GET", &q, None, 10).await {
            if let Some(arr) = resp.get("holders").and_then(|v| v.as_array()) {
                for h in arr {
                    if let Some(pos) = h.get("position").and_then(|v| v.as_str()) {
                        let pane = h.get("pane").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        let st = h.get("state").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        let machine_id = h.get("machine_id").and_then(|v| v.as_str()).map(String::from);
                        let person = h.get("person").and_then(|v| v.as_str()).map(String::from);
                        let session_id = h.get("session_id").and_then(|v| v.as_str()).map(String::from);
                        panes.insert(
                            pos.to_string(),
                            PresenceRow {
                                pane,
                                state: st,
                                machine_id,
                                person,
                                session_id,
                            },
                        );
                    }
                }
            }
        }
    }

    // Query latest declared states from read-only of.db scoped to org
    let mut declared: HashMap<String, (String, String)> = HashMap::new();
    if let Some(conn) = open_ro_store(&state_dir) {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT position, json_extract(payload, '$.state'), COALESCE(json_extract(payload, '$.waiting_on'), json_extract(payload, '$.on'), '') \
             FROM event WHERE name = 'of.state_declared' AND position IS NOT NULL AND COALESCE(org,'') = ?1 ORDER BY rowid ASC",
        ) {
            if let Ok(iter) = stmt.query_map(params![org.name], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, String>(2)?,
                ))
            }) {
                for item in iter.flatten() {
                    declared.insert(item.0, (item.1, item.2));
                }
            }
        }
    }

    let rows = build_who_rows(&org.name, positions_val, &panes, &declared);
    if args.json {
        outln(&serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }

    outln(&format!(
        "{:<26} {:<14} {:<16} {:<9} {:<12} {:<9} {:<40} {}",
        "NAME", "UNIT", "SYSTEM", "STATE", "WAITING_ON", "STATUS", "SUMMARY", "PANE"
    ));

    for r in rows {
        let name = r["name"].as_str().unwrap_or("");
        let unit = r["unit"].as_str().unwrap_or("");
        let sys = r["system"].as_str().unwrap_or("");
        let dstate = r["state"].as_str().unwrap_or("");
        let disp_state = if dstate == "offline" && !declared.contains_key(name) && !panes.contains_key(name) {
            ""
        } else {
            dstate
        };
        let won = r["waiting_on"].as_str().unwrap_or("");
        let status = r["status"].as_str().unwrap_or("");
        let summary: String = r["summary"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(40)
            .collect();
        let pane = r["pane"].as_str().unwrap_or("");
        outln(&format!(
            "{:<26} {:<14} {:<16} {:<9} {:<12} {:<9} {:<40} {}",
            name, unit, sys, disp_state, won, status, summary, pane
        ));
    }
    Ok(())
}

/// Native Rust zero-Python statusline renderer (reads optional JSON on stdin + OF_POSITION + queue count).
pub fn cmd_statusline() -> Result<()> {
    let mut stdin_buf = String::new();
    if !atty_stdin() {
        let _ = io::stdin().take(65536).read_to_string(&mut stdin_buf);
    }
    let stdin_json: Value = serde_json::from_str(&stdin_buf).unwrap_or(Value::Null);
    let pos = std::env::var("OF_POSITION")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            stdin_json
                .get("position")
                .and_then(|v| v.as_str())
                .map(String::from)
        })
        .unwrap_or_else(|| "of".into());
    let model = stdin_json
        .pointer("/model/display_name")
        .or_else(|| stdin_json.pointer("/model/id"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let state_dir = default_state_dir();
    let config_dir = default_config_dir();
    let org_name = resolve_org(&config_dir, None)
        .map(|o| o.name)
        .unwrap_or_default();
    let inbox = if !org_name.is_empty() {
        waiting_inbox_count(&state_dir, &org_name, &pos)
    } else {
        0
    };
    let mut parts = vec![pos];
    if !model.is_empty() {
        parts.push(model.to_string());
    }
    if inbox > 0 {
        parts.push(format!("inbox:{inbox}"));
    }
    println!("{}", parts.join(" · "));
    Ok(())
}

fn atty_stdin() -> bool {
    // Simple portable heuristic: check if stdin is a FIFO/file vs tty via metadata or env
    use std::os::unix::fs::FileTypeExt;
    fs::metadata("/dev/stdin")
        .map(|m| !m.file_type().is_fifo() && !m.is_file())
        .unwrap_or(false)
}

fn emit_hook_deny(event: &str, rule: &str, reason: &str) -> ! {
    if event == "PreToolUse" || event == "before_tool" {
        let reason_json = serde_json::to_string(&format!("of-hook deny ({rule}): {reason}"))
            .unwrap_or_else(|_| "\"denied by guard\"".into());
        println!(
            "{{\"hookSpecificOutput\": {{\"hookEventName\": \"PreToolUse\", \"permissionDecision\": \"deny\", \"permissionDecisionReason\": {reason_json}}}}}"
        );
    }
    eprintln!("of-hook deny ({rule}): {reason}");
    std::process::exit(2);
}

/// Native Rust zero-Python hook dispatcher (`of-rs hook-fast <event>`).
///
/// For blocking events (`PreToolUse`, `before_tool`, `UserPromptSubmit`), connects directly to
/// `doors/hook.sock` (or falls back to sibling `of-hook`) and fails closed (exit 2) on any deny
/// or runtime error.
pub fn cmd_hook_fast(event: &str, project: Option<PathBuf>) -> Result<()> {
    let is_blocking = matches!(event, "PreToolUse" | "before_tool" | "UserPromptSubmit");
    let mut raw = Vec::new();
    if let Err(e) = io::stdin().take(1024 * 1024).read_to_end(&mut raw) {
        if is_blocking {
            emit_hook_deny(event, "stdin_error", &format!("failed reading hook stdin: {e}"));
        }
        return Ok(());
    }
    let raw_str = match String::from_utf8(raw) {
        Ok(s) => s,
        Err(_) if is_blocking => emit_hook_deny(event, "invalid_payload", "non-UTF-8 hook stdin"),
        Err(_) => String::new(),
    };

    let mut payload: Value = if raw_str.trim().is_empty() {
        json!({})
    } else {
        match serde_json::from_str(&raw_str) {
            Ok(Value::Object(m)) => Value::Object(m),
            _ if is_blocking => emit_hook_deny(event, "invalid_payload", "malformed hook JSON"),
            _ => json!({}),
        }
    };

    if let Some(map) = payload.as_object_mut() {
        if map.get("position").and_then(|v| v.as_str()).unwrap_or("").is_empty() {
            if let Ok(p) = std::env::var("OF_POSITION") {
                if !p.trim().is_empty() {
                    map.insert("position".into(), Value::String(p));
                }
            }
        }
        if map.get("org").and_then(|v| v.as_str()).unwrap_or("").is_empty() {
            if let Ok(o) = std::env::var("OF_ORG") {
                if !o.trim().is_empty() {
                    map.insert("org".into(), Value::String(o));
                }
            }
        }
    }

    let state_dir = default_state_dir();
    let home_sock = expand_home("~/.local/state/of/doors/hook.sock");
    let sock_path = {
        let p = state_dir.join("doors").join("hook.sock");
        if p.exists() { p } else { home_sock }
    };
    let harness = payload
        .get("harness")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let resolved_proj = project.clone().or_else(|| {
        resolve_org(&default_config_dir(), None)
            .ok()
            .and_then(|o| o.path)
            .map(|p| expand_home(&p))
    });

    // 1. Fast path: persistent Rust supervisor hook.sock (~2ms)
    if sock_path.exists() {
        if let Ok(mut stream) = StdUnixStream::connect(&sock_path) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            let mut req = json!({
                "event": event,
                "harness": harness,
                "payload": payload,
            });
            if let Some(ref pp) = resolved_proj {
                req["project"] = Value::String(pp.display().to_string());
            }
            let mut line = serde_json::to_string(&req)?;
            line.push('\n');
            if stream.write_all(line.as_bytes()).is_ok() {
                let mut resp = String::new();
                let mut buf = [0u8; 4096];
                while !resp.contains('\n') {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => resp.push_str(&String::from_utf8_lossy(&buf[..n])),
                    }
                }
                if let Ok(val) = serde_json::from_str::<Value>(resp.trim()) {
                    let rule = val.get("rule").and_then(|v| v.as_str()).unwrap_or("guard");
                    // On project_mismatch from a shared supervisor socket, fall through to per-project of-hook.
                    if rule != "project_mismatch" {
                        let decision = val.get("decision").and_then(|v| v.as_str()).unwrap_or("");
                        if decision == "allow" {
                            return Ok(());
                        }
                        if is_blocking || decision == "deny" {
                            let reason = val
                                .get("reason")
                                .and_then(|v| v.as_str())
                                .unwrap_or("denied by guard");
                            emit_hook_deny(event, rule, reason);
                        }
                        return Ok(());
                    }
                }
            }
        }
    }

    // 2. Fallback: sibling `of-hook` binary for blocking events (always fail-closed)
    if is_blocking {
        let Some(proj_path) = resolved_proj else {
            emit_hook_deny(event, "missing_project", "cannot resolve organization project");
        };
        let hook_bin = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("of-hook-rs")))
            .filter(|p| p.is_file())
            .or_else(|| {
                std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(|d| d.join("of-hook")))
                    .filter(|p| p.is_file())
            });
        let Some(bin) = hook_bin else {
            emit_hook_deny(
                event,
                "missing_runtime",
                "neither hook.sock nor of-hook is available",
            );
        };
        let mut child = match Command::new(bin)
            .args(["run", "--project"])
            .arg(&proj_path)
            .args(["--event", event, "--harness", &harness])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => emit_hook_deny(event, "runtime_error", &format!("failed spawning of-hook: {e}")),
        };
        if let Some(mut sin) = child.stdin.take() {
            let _ = sin.write_all(serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into()).as_bytes());
        }
        let out = match child.wait_with_output() {
            Ok(o) => o,
            Err(e) => emit_hook_deny(event, "runtime_error", &format!("of-hook wait failed: {e}")),
        };
        if !out.status.success() {
            let reason = String::from_utf8_lossy(&out.stderr).trim().to_string();
            emit_hook_deny(
                event,
                "guard",
                if reason.is_empty() { "denied by guard" } else { &reason },
            );
        }
    }
    Ok(())
}

fn valid_studio_pos(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && !s.contains(':')
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// Programmatic card answer helper used by Studio API (`/api/asks/answer`).
pub async fn answer_card_via_coord(
    org_name: &str,
    state_dir: &Path,
    ref_or_id: &str,
    answer: &str,
    by: &str,
) -> Result<String> {
    let config_dir = default_config_dir();
    let org = resolve_org(&config_dir, Some(org_name))?;
    let machine_id = load_machine_id(state_dir);
    let server_url = resolve_server_url(&org, &config_dir)?;
    let client = CoordHttpClient::new(server_url, config_dir, state_dir.to_path_buf(), machine_id.clone());
    let conn = open_ro_store(state_dir);
    let ask_id = match conn.as_ref() {
        Some(c) => resolve_ask_id(c, &org.name, ref_or_id)
            .ok_or_else(|| anyhow!("ask {ref_or_id:?} not found in organization {:?}", org.name))?,
        None => ref_or_id.to_string(),
    };
    let (clean_ans, _) = neutralize_mentions(answer);
    let ev = make_event(
        "of.agent_question_answered",
        &org.name,
        by,
        &machine_id,
        json!({
            "ask_id": ask_id,
            "ask_ids": [ask_id],
            "via": "studio-ui",
            "by": by,
            "answer": clean_ans,
        }),
    );
    let eid = ev["of.event.id"].as_str().unwrap_or("").to_string();
    let (st, resp) = client.post_batch_events(&org.name, &[ev]).await?;
    let rejected_n = resp
        .get("rejected")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    if (st != 200 && st != 202) || rejected_n > 0 {
        bail!("failed to publish answer (HTTP {st}): {resp}");
    }
    Ok(eid)
}

/// Programmatic message send helper used by Studio API (`/api/send`).
pub async fn send_msg_via_coord(
    org_name: &str,
    state_dir: &Path,
    from_pos: &str,
    target: &str,
    text: &str,
    fyi: bool,
) -> Result<String> {
    if !valid_studio_pos(from_pos) {
        bail!("invalid sender position {from_pos:?}");
    }
    let config_dir = default_config_dir();
    let org = resolve_org(&config_dir, Some(org_name))?;
    let (to_org, to_pos) = match target.split_once(':') {
        Some((o, p)) => (o.to_string(), p.to_string()),
        None => (org.name.clone(), target.to_string()),
    };
    if to_org != org.name {
        bail!("cross-organization send from {:?} to {:?} is not allowed via Studio API", org.name, to_org);
    }
    if !valid_studio_pos(&to_pos) {
        bail!("invalid recipient position {to_pos:?}");
    }
    let machine_id = load_machine_id(state_dir);
    let server_url = resolve_server_url(&org, &config_dir)?;
    let client = CoordHttpClient::new(server_url, config_dir, state_dir.to_path_buf(), machine_id);
    let (clean_text, _) = neutralize_mentions(text);
    let msg_id = Uuid::now_v7().to_string();
    let body = json!({
        "msg_id": msg_id,
        "from": format!("{}:{}", org.name, from_pos),
        "to": format!("{}:{}", to_org, to_pos),
        "text": clean_text,
        "priority": if fyi { "fyi" } else { "normal" },
    });
    let (st, resp) = client.authed("POST", "/v1/messages", Some(&body), 15).await?;
    if st != 200 && st != 202 {
        bail!("send failed (HTTP {st}): {resp}");
    }
    Ok(resp
        .get("msg_id")
        .or_else(|| resp.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or(&msg_id)
        .to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn org_card_prefix_prefers_short_or_initials() {
        let o1 = OrgConfig {
            name: "acme-corp".into(),
            path: None,
            server: None,
            short: Some("ac".into()),
            paths: vec![],
        };
        assert_eq!(org_card_prefix(&o1), "AC");

        let o2 = OrgConfig {
            name: "demo-lab".into(),
            path: None,
            server: None,
            short: None,
            paths: vec![],
        };
        assert_eq!(org_card_prefix(&o2), "DL");
    }

    #[test]
    fn resolve_ask_id_matches_ref_case_insensitively_and_scopes_org() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE view_asks (event_id TEXT PRIMARY KEY, org TEXT, ts TEXT, ask TEXT);
             CREATE TABLE event (event_id TEXT PRIMARY KEY, org TEXT, name TEXT, payload TEXT);
             INSERT INTO view_asks VALUES ('ev-1', 'acme', '2026-11-28T18:00:00Z', '{\"ref\":\"AC-42\"}');
             INSERT INTO view_asks VALUES ('ev-2', 'beta', '2026-11-28T18:00:00Z', '{\"ref\":\"BT-10\"}');",
        )
        .unwrap();
        assert_eq!(resolve_ask_id(&conn, "acme", "ac-42").as_deref(), Some("ev-1"));
        assert_eq!(resolve_ask_id(&conn, "acme", "BT-10"), None);
        assert_eq!(resolve_ask_id(&conn, "acme", "AC-99"), None);
    }

    #[test]
    fn waiting_inbox_count_reads_relay_object_shape() {
        let tmp = std::env::temp_dir().join(format!("of-inbox-test-{}", Uuid::now_v7()));
        fs::create_dir_all(&tmp).unwrap();
        fs::write(
            tmp.join("relay-queues.json"),
            r#"{"queues":{"acme:ops":{"n":3},"acme:dev":2,"acme:qa":[1,2,3,4]}}"#,
        )
        .unwrap();
        assert_eq!(waiting_inbox_count(&tmp, "acme", "ops"), 3);
        assert_eq!(waiting_inbox_count(&tmp, "acme", "dev"), 2);
        assert_eq!(waiting_inbox_count(&tmp, "acme", "qa"), 4);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn status_payload_carries_done_task_and_reopen_task_fields() {
        let done_pl = build_status_event_payload(
            "acme_ops",
            "working",
            None,
            Some("verified output"),
            Some("ev-task-1"),
            None,
        );
        assert_eq!(done_pl["position"], "acme_ops");
        assert_eq!(done_pl["state"], "working");
        assert_eq!(done_pl["done_task"], "ev-task-1");
        assert!(done_pl.get("reopen_task").is_none());
        assert_eq!(done_pl["note"], "verified output");

        let reopen_pl = build_status_event_payload(
            "acme_ops",
            "working",
            None,
            Some("needs rerun"),
            None,
            Some("ev-task-2"),
        );
        assert_eq!(reopen_pl["reopen_task"], "ev-task-2");
        assert!(reopen_pl.get("done_task").is_none());
        assert_eq!(reopen_pl["note"], "needs rerun");
    }

    #[test]
    fn build_who_rows_emits_structured_json_with_holder_and_presence() {
        let positions = json!([
            {
                "name": "acme_ops",
                "unit": "ops",
                "system": "infra",
                "status": "active",
                "summary": "Runs cluster operations",
                "holder": { "kind": "agent", "runtime": "worker", "session": "ses-1" }
            },
            {
                "name": "acme_done",
                "status": "finished"
            }
        ]);
        let mut panes = HashMap::new();
        panes.insert(
            "acme_ops".to_string(),
            PresenceRow {
                pane: "pane-7".into(),
                state: "idle".into(),
                machine_id: Some("mach-1".into()),
                person: Some("alice".into()),
                session_id: Some("ses-1".into()),
            },
        );
        let mut declared = HashMap::new();
        declared.insert("acme_ops".to_string(), ("working".into(), "".into()));

        let rows = build_who_rows("acme", Some(&positions), &panes, &declared);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["name"], "acme_ops");
        assert_eq!(rows[0]["position"], "acme_ops");
        assert_eq!(rows[0]["org"], "acme");
        assert_eq!(rows[0]["state"], "working");
        assert_eq!(rows[0]["pane"], "pane-7");
        assert_eq!(rows[0]["session_id"], "ses-1");
        assert_eq!(rows[0]["machine"], "mach-1");
        assert_eq!(rows[0]["holder"]["runtime"], "worker");
    }

    #[test]
    fn rejects_inactive_recipients_with_redirect_hint_and_allows_override() {
        let positions = vec![
            crate::relay::PositionSpec {
                org: "acme".into(),
                name: "ci_keeper".into(),
                session_id: String::new(),
                runtime: "agent".into(),
                machine: String::new(),
                aliases: vec!["runner_coord".into()],
                status: "active".into(),
                redirect_to: String::new(),
            },
            crate::relay::PositionSpec {
                org: "acme".into(),
                name: "runner_coord".into(),
                session_id: String::new(),
                runtime: "agent".into(),
                machine: String::new(),
                aliases: vec!["legacy_runner".into()],
                status: "parked".into(),
                redirect_to: "ci_keeper".into(),
            },
            crate::relay::PositionSpec {
                org: "acme".into(),
                name: "old_owner".into(),
                session_id: String::new(),
                runtime: "agent".into(),
                machine: String::new(),
                aliases: vec![],
                status: "closed".into(),
                redirect_to: String::new(),
            },
        ];

        assert!(check_recipient_active(&positions, "ci_keeper", false).is_ok());
        assert!(check_recipient_active(&positions, "founder", false).is_ok());

        let err_redirect = check_recipient_active(&positions, "runner_coord", false)
            .unwrap_err()
            .to_string();
        assert!(err_redirect.contains("parked"));
        assert!(err_redirect.contains("ci_keeper"));

        let err_alias = check_recipient_active(&positions, "legacy_runner", false)
            .unwrap_err()
            .to_string();
        assert!(err_alias.contains("runner_coord"));
        assert!(err_alias.contains("ci_keeper"));

        let err_closed = check_recipient_active(&positions, "old_owner", false)
            .unwrap_err()
            .to_string();
        assert!(err_closed.contains("closed"));
        assert!(err_closed.contains("of who"));

        assert!(check_recipient_active(&positions, "runner_coord", true).is_ok());
        assert!(check_recipient_active(&positions, "old_owner", true).is_ok());
    }
}
