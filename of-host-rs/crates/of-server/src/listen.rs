//! Zero-opinion native Rust event-store listener (`of-rs listen`).
//!
//! Responsibilities (100% domain-agnostic):
//! 1. Drain spooled JSONL records (`spool/events.jsonl`, `events.jsonl`, `spool/hook-raw.jsonl`)
//!    into SQLite WAL (`of.db`) atomically under a lock file.
//! 2. Maintain listener heartbeat (`listen.heartbeat` + `listener_meta['heartbeat']`),
//!    timer health (`listen.ticks` + `listen-ticks.json`), and `views.seq`.
//! 3. Execute declarative pure-Lua incremental folds (`view_fold` + `view_fold_meta` +
//!    `listener_cursor`) inside the hardened `of-lua-core` sandbox.
//! 4. Schedule declarative periodic & event-triggered oneshot jobs with lock files,
//!    quiet/gap debounce, load-average gating, and process-group timeouts.

use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use of_lua_core::{eval_call, read_regular_string, FILE_MAX};
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const LISTENER_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS listener_cursor (
    processor TEXT PRIMARY KEY,
    version TEXT NOT NULL,
    last_rowid INTEGER NOT NULL,
    updated_at TEXT
);
CREATE TABLE IF NOT EXISTS listener_meta (
    key TEXT PRIMARY KEY,
    value TEXT
);
CREATE TABLE IF NOT EXISTS view_fold (
    view TEXT,
    key TEXT,
    row TEXT,
    PRIMARY KEY (view, key)
);
CREATE TABLE IF NOT EXISTS view_fold_meta (
    view TEXT PRIMARY KEY,
    version TEXT,
    cursor INTEGER,
    at REAL
);
"#;

const EVENT_STORE_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS blob (
    sha256 TEXT PRIMARY KEY,
    size INTEGER NOT NULL,
    codec TEXT NOT NULL,
    zdata BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS hook_record (
    id INTEGER PRIMARY KEY,
    received_at TEXT NOT NULL,
    hook_event TEXT,
    session_id TEXT,
    blob_sha256 TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS event (
    event_id TEXT PRIMARY KEY,
    ts TEXT NOT NULL,
    name TEXT NOT NULL,
    schema INTEGER,
    host_id TEXT,
    host_name TEXT,
    session_id TEXT,
    position TEXT,
    org TEXT,
    source TEXT,
    harness_name TEXT,
    harness_version TEXT,
    config_dir TEXT,
    model TEXT,
    cwd TEXT,
    workplace TEXT,
    transcript TEXT,
    payload TEXT,
    raw_ref TEXT,
    record TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS event_name_ts ON event (name, ts);
CREATE INDEX IF NOT EXISTS event_position_ts ON event (position, ts);
CREATE INDEX IF NOT EXISTS event_session_ts ON event (session_id, ts);
"#;

const DEFAULT_POLL_MS: u64 = 500;
const DEFAULT_HEARTBEAT_S: u64 = 5;
const DEFAULT_SPOOL_S: u64 = 10;
const DEFAULT_BATCH: usize = 2000;
const DEFAULT_TICKS_STALE_S: u64 = 900;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ListenConfig {
    #[serde(default)]
    pub state_dir: Option<PathBuf>,
    #[serde(default)]
    pub db_path: Option<PathBuf>,
    #[serde(default = "default_poll_ms")]
    pub poll_ms: u64,
    #[serde(default = "default_heartbeat_s")]
    pub heartbeat_s: u64,
    #[serde(default = "default_spool_s")]
    pub spool_s: u64,
    #[serde(default = "default_ticks_stale_s")]
    pub ticks_stale_s: u64,
    #[serde(default)]
    pub folds: Vec<FoldSpec>,
    #[serde(default)]
    pub screen_checks: Vec<ScreenCheckSpec>,
    #[serde(default)]
    pub lua_views: Vec<LuaViewSpec>,
    #[serde(default)]
    pub jobs: Vec<JobSpec>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LuaViewSpec {
    pub name: String,
    #[serde(default = "default_ver")]
    pub version: String,
    pub mode: String,
    pub script: PathBuf,
    pub function: String,
    #[serde(default)]
    pub trigger_events: Vec<String>,
    #[serde(default = "default_min_gap_s")]
    pub min_gap_s: u64,
    #[serde(default)]
    pub interval_s: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ScreenCheckSpec {
    pub name: String,
    #[serde(default = "default_screen_iv")]
    pub interval_s: u64,
    pub terminal_bin: String,
    pub script: PathBuf,
    #[serde(default = "default_detect_fn")]
    pub function: String,
}

fn default_screen_iv() -> u64 {
    30
}
fn default_detect_fn() -> String {
    "detect".to_string()
}

fn default_poll_ms() -> u64 {
    DEFAULT_POLL_MS
}
fn default_heartbeat_s() -> u64 {
    DEFAULT_HEARTBEAT_S
}
fn default_spool_s() -> u64 {
    DEFAULT_SPOOL_S
}
fn default_ticks_stale_s() -> u64 {
    DEFAULT_TICKS_STALE_S
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FoldSpec {
    pub name: String,
    #[serde(default = "default_ver")]
    pub version: String,
    pub names: Vec<String>,
    pub script: PathBuf,
    #[serde(default)]
    pub function: Option<String>,
    #[serde(default)]
    pub output_file: Option<PathBuf>,
}

fn default_ver() -> String {
    "1".to_string()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct JobSpec {
    pub name: String,
    #[serde(default = "default_ver")]
    pub version: String,
    pub cmd: Vec<String>,
    #[serde(default)]
    pub trigger_events: Vec<String>,
    #[serde(default)]
    pub any_event: bool,
    #[serde(default)]
    pub only_when_dirty: bool,
    #[serde(default)]
    pub interval_s: Option<u64>,
    #[serde(default = "default_min_gap_s")]
    pub min_gap_s: u64,
    #[serde(default)]
    pub quiet_s: u64,
    #[serde(default = "default_timeout_s")]
    pub timeout_s: u64,
    #[serde(default)]
    pub max_load_factor: Option<f64>,
    #[serde(default)]
    pub max_wait_s: Option<u64>,
    #[serde(default)]
    pub nice: Option<i32>,
    #[serde(default)]
    pub lock_file: Option<String>,
    #[serde(default)]
    pub log_file: Option<String>,
    #[serde(default)]
    pub bump_views_seq: bool,
    #[serde(default)]
    pub run_on_start: bool,
    #[serde(default)]
    pub from_now: bool,
    #[serde(default)]
    pub own_cursor: bool,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

fn default_min_gap_s() -> u64 {
    5
}
fn default_timeout_s() -> u64 {
    280
}

#[derive(Debug, Clone)]
pub struct ListenOpts {
    pub config: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
}

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn now_iso() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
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

fn default_config_path() -> PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME").unwrap_or_else(|_| {
        format!(
            "{}/.config",
            std::env::var("HOME").unwrap_or_else(|_| "/tmp".into())
        )
    });
    PathBuf::from(base).join("of").join("listen.yaml")
}

fn expand_tilde(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix("~/") {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        return PathBuf::from(home).join(rest);
    }
    p.to_path_buf()
}

fn write_atomic_private(path: &Path, content: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!(
        "tmp.{}.{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(content)?;
    f.sync_all().ok();
    drop(f);
    fs::rename(&tmp, path)?;
    Ok(())
}

fn touch_private(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return;
        }
    }
    if let Ok(f) = OpenOptions::new()
        .write(true)
        .create(true)
        .mode(0o600)
        .open(path)
    {
        let _ = f.set_modified(SystemTime::now());
    }
}

fn bump_views_seq(state_dir: &Path) -> u64 {
    let path = state_dir.join("views.seq");
    let cur = fs::symlink_metadata(&path)
        .ok()
        .filter(|m| !m.file_type().is_symlink())
        .and_then(|_| fs::read_to_string(&path).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let next = cur + 1;
    let _ = write_atomic_private(&path, next.to_string().as_bytes());
    next
}

pub fn open_store_safe(db_path: &Path) -> Result<Connection> {
    if let Some(parent) = db_path.parent() {
        fs::create_dir_all(parent)?;
    }
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let p = PathBuf::from(format!("{}{}", db_path.display(), suffix));
        if let Ok(meta) = fs::symlink_metadata(&p) {
            if meta.file_type().is_symlink() || meta.nlink() > 1 {
                bail!("refusing to open store through symlink or hardlink: {}", p.display());
            }
        }
    }
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )
    .with_context(|| format!("opening {}", db_path.display()))?;
    conn.busy_timeout(Duration::from_secs(15))?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
    conn.execute_batch(EVENT_STORE_DDL)?;
    conn.execute_batch(LISTENER_DDL)?;
    Ok(conn)
}

fn strip_nulls(val: &mut Value) {
    match val {
        Value::Object(map) => {
            map.retain(|_, v| !v.is_null());
            for v in map.values_mut() {
                strip_nulls(v);
            }
        }
        Value::Array(arr) => {
            for v in arr.iter_mut() {
                strip_nulls(v);
            }
        }
        _ => {}
    }
}

fn collect_texts(val: &Value, out: &mut Vec<String>) {
    const FIELDS: &[&str] = &["text", "last_message", "message", "summary", "error", "question"];
    match val {
        Value::Object(map) => {
            for (k, v) in map {
                if let Value::String(s) = v {
                    if FIELDS.contains(&k.as_str()) {
                        out.push(s.clone());
                    }
                } else if v.is_object() || v.is_array() {
                    collect_texts(v, out);
                }
            }
        }
        Value::Array(arr) => {
            for v in arr {
                collect_texts(v, out);
            }
        }
        _ => {}
    }
}

fn insert_event_record(conn: &Connection, obj: &Value) -> Result<()> {
    let event_id = obj
        .get("event_id")
        .or_else(|| obj.get("of.event.id"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("missing event_id"))?;
    let ts = obj
        .get("ts")
        .or_else(|| obj.get("timestamp"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("missing ts"))?;
    let name = obj
        .get("name")
        .or_else(|| obj.get("event.name"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("missing name"))?;
    let schema = obj
        .get("schema")
        .or_else(|| obj.get("of.schema"))
        .and_then(|v| v.as_i64())
        .unwrap_or(1);
    let host_id = obj
        .pointer("/host/id")
        .or_else(|| obj.get("host_id"))
        .or_else(|| obj.get("host.id"))
        .and_then(|v| v.as_str());
    let host_name = obj
        .pointer("/host/name")
        .or_else(|| obj.get("host_name"))
        .or_else(|| obj.get("host.name"))
        .and_then(|v| v.as_str());
    let session_id = obj
        .pointer("/session/id")
        .or_else(|| obj.get("session_id"))
        .or_else(|| obj.get("gen_ai.conversation.id"))
        .and_then(|v| v.as_str());
    let position = obj
        .get("position")
        .or_else(|| obj.get("gen_ai.agent.name"))
        .and_then(|v| v.as_str());
    let org = obj
        .get("org")
        .or_else(|| obj.get("of.org"))
        .and_then(|v| v.as_str());
    let source = obj
        .get("source")
        .or_else(|| obj.get("of.source"))
        .and_then(|v| v.as_str());
    let harness_name = obj
        .pointer("/harness/name")
        .or_else(|| obj.get("harness_name"))
        .or_else(|| obj.get("of.harness.name"))
        .and_then(|v| v.as_str());
    let harness_version = obj
        .pointer("/harness/version")
        .or_else(|| obj.get("harness_version"))
        .or_else(|| obj.get("of.harness.version"))
        .and_then(|v| v.as_str());
    let config_dir = obj
        .pointer("/harness/config_dir")
        .or_else(|| obj.get("config_dir"))
        .or_else(|| obj.get("of.config_dir"))
        .and_then(|v| v.as_str());
    let model = obj
        .pointer("/harness/model")
        .or_else(|| obj.get("model"))
        .or_else(|| obj.get("gen_ai.request.model"))
        .and_then(|v| v.as_str());
    let cwd = obj
        .pointer("/session/cwd")
        .or_else(|| obj.get("cwd"))
        .or_else(|| obj.get("of.cwd"))
        .and_then(|v| v.as_str());
    let workplace = obj
        .pointer("/session/workplace")
        .or_else(|| obj.get("workplace"))
        .or_else(|| obj.get("of.workplace"))
        .and_then(|v| v.as_str());
    let transcript = obj
        .pointer("/session/transcript")
        .or_else(|| obj.get("transcript"))
        .or_else(|| obj.get("of.transcript"))
        .and_then(|v| v.as_str());
    let payload_val = obj
        .get("payload")
        .or_else(|| obj.get("of.payload"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let payload_str = serde_json::to_string(&payload_val)?;
    let raw_ref = obj.get("raw_ref").and_then(|v| v.as_str());
    let record_str = serde_json::to_string(obj)?;

    let changed = conn.execute(
        "INSERT OR IGNORE INTO event (
            event_id, ts, name, schema, host_id, host_name, session_id, position, org, source,
            harness_name, harness_version, config_dir, model, cwd, workplace, transcript,
            payload, raw_ref, record
         ) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        params![
            event_id,
            ts,
            name,
            schema,
            host_id,
            host_name,
            session_id,
            position,
            org,
            source,
            harness_name,
            harness_version,
            config_dir,
            model,
            cwd,
            workplace,
            transcript,
            payload_str,
            raw_ref,
            record_str,
        ],
    )?;

    if changed > 0 {
        let mut texts = Vec::new();
        collect_texts(&payload_val, &mut texts);
        if !texts.is_empty() {
            let _ = conn.execute(
                "INSERT INTO event_fts (event_id, text) VALUES (?, ?)",
                params![event_id, texts.join("\n")],
            );
        }
    }
    Ok(())
}

fn insert_hook_record(conn: &Connection, obj: &Value) -> Result<()> {
    let hook_event = obj
        .get("hook_event")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("missing hook_event"))?;
    let session_id = obj.get("session_id").and_then(|v| v.as_str());
    let raw = obj.get("raw").ok_or_else(|| anyhow!("missing raw"))?;
    let raw_bytes = match raw {
        Value::String(s) => s.as_bytes().to_vec(),
        other => serde_json::to_vec(other)?,
    };
    let mut hasher = Sha256::new();
    hasher.update(&raw_bytes);
    let sha = hex::encode(hasher.finalize());
    let (codec, zdata) = match zstd::stream::encode_all(raw_bytes.as_slice(), 3) {
        Ok(z) => ("zstd", z),
        Err(_) => ("raw", raw_bytes.clone()),
    };
    conn.execute(
        "INSERT OR IGNORE INTO blob (sha256, size, codec, zdata) VALUES (?, ?, ?, ?)",
        params![sha, raw_bytes.len() as i64, codec, zdata],
    )?;
    conn.execute(
        "INSERT INTO hook_record (received_at, hook_event, session_id, blob_sha256) VALUES (?, ?, ?, ?)",
        params![now_iso(), hook_event, session_id, sha],
    )?;
    Ok(())
}

/// Drain `<state_dir>/spool/events.jsonl`, `<state_dir>/events.jsonl`, and `<state_dir>/spool/hook-raw.jsonl`.
pub fn drain_spool(conn: &Connection, state_dir: &Path, budget: Duration) -> Result<usize> {
    let spool_dir = state_dir.join("spool");
    fs::create_dir_all(&spool_dir)?;
    let deadline = Instant::now() + budget;
    let mut count = 0usize;

    let sources: Vec<(&str, Vec<PathBuf>)> = vec![
        (
            "events.jsonl",
            vec![spool_dir.join("events.jsonl"), state_dir.join("events.jsonl")],
        ),
        ("hook-raw.jsonl", vec![spool_dir.join("hook-raw.jsonl")]),
    ];

    for (kind, paths) in sources {
        let mut work_files: Vec<PathBuf> = Vec::new();
        for src in paths {
            if let Some(parent) = src.parent() {
                let prefix = format!(
                    "{}.draining.",
                    src.file_name().unwrap_or_default().to_string_lossy()
                );
                if let Ok(rd) = fs::read_dir(parent) {
                    let mut leftovers: Vec<PathBuf> = rd
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| {
                            p.file_name()
                                .map(|n| n.to_string_lossy().starts_with(&prefix))
                                .unwrap_or(false)
                        })
                        .collect();
                    leftovers.sort();
                    work_files.extend(leftovers);
                }
            }
            if let Ok(meta) = fs::symlink_metadata(&src) {
                if !meta.file_type().is_symlink() && meta.is_file() && meta.len() > 0 {
                    let work = PathBuf::from(format!(
                        "{}.draining.{}.{}",
                        src.display(),
                        std::process::id(),
                        SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis()
                    ));
                    if fs::rename(&src, &work).is_ok() {
                        work_files.push(work);
                    }
                }
            }
        }

        for work in work_files {
            if fs::symlink_metadata(&work)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(true)
            {
                continue;
            }
            let raw = match fs::read_to_string(&work) {
                Ok(s) => s,
                Err(_) => {
                    fs::create_dir_all(&spool_dir)
                        .with_context(|| format!("creating spool dir {}", spool_dir.display()))?;
                    let qpath = spool_dir.join(format!(
                        "quarantine-{kind}-{}.bin",
                        SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis()
                    ));
                    fs::rename(&work, &qpath).with_context(|| {
                        format!(
                            "quarantining unreadable spool file {} -> {}",
                            work.display(),
                            qpath.display()
                        )
                    })?;
                    continue;
                }
            };
            let lines: Vec<&str> = raw.split('\n').collect();
            let mut done = 0usize;
            let mut stopped_early = false;

            let mut quarantined: Vec<&str> = Vec::new();
            let mut retry_lines: Vec<&str> = Vec::new();
            if conn.execute_batch("BEGIN IMMEDIATE").is_err() {
                return Ok(count);
            }
            for (idx, line) in lines.iter().enumerate() {
                if Instant::now() >= deadline {
                    stopped_early = true;
                    break;
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    done = idx + 1;
                    continue;
                }
                match serde_json::from_str::<Value>(trimmed) {
                    Ok(obj) => {
                        let res = if kind == "events.jsonl" {
                            insert_event_record(conn, &obj)
                        } else {
                            insert_hook_record(conn, &obj)
                        };
                        match res {
                            Ok(()) => count += 1,
                            Err(e) => {
                                let msg = e.to_string().to_ascii_lowercase();
                                if msg.contains("database is locked") || msg.contains("busy") {
                                    retry_lines.push(trimmed);
                                } else {
                                    quarantined.push(trimmed);
                                }
                            }
                        }
                    }
                    Err(_) => {
                        quarantined.push(trimmed);
                    }
                }
                done = idx + 1;
            }
            if conn.execute_batch("COMMIT").is_err() {
                let _ = conn.execute_batch("ROLLBACK");
                return Ok(count);
            }

            if !quarantined.is_empty() {
                let qpath = spool_dir.join(format!("quarantine-{kind}"));
                let q_res: Result<()> = (|| {
                    fs::create_dir_all(&spool_dir)
                        .with_context(|| format!("creating spool dir {}", spool_dir.display()))?;
                    let mut opts = fs::OpenOptions::new();
                    opts.create(true).append(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::OpenOptionsExt;
                        opts.mode(0o600);
                    }
                    let mut f = opts
                        .open(&qpath)
                        .with_context(|| format!("opening quarantine file {}", qpath.display()))?;
                    use std::io::Write as _;
                    for ql in &quarantined {
                        f.write_all(ql.as_bytes())
                            .with_context(|| format!("writing quarantine file {}", qpath.display()))?;
                        f.write_all(b"\n")
                            .with_context(|| format!("writing newline to quarantine file {}", qpath.display()))?;
                    }
                    f.sync_all()
                        .with_context(|| format!("syncing quarantine file {}", qpath.display()))?;
                    Ok(())
                })();
                if let Err(err) = q_res {
                    // Never unlink the working spool file if quarantine did not durably succeed.
                    return Err(err.context(format!(
                        "quarantine write failed; retaining working spool file {}",
                        work.display()
                    )));
                }
            }

            if (stopped_early && done < lines.len()) || !retry_lines.is_empty() {
                let mut retain: Vec<&str> = retry_lines;
                if stopped_early && done < lines.len() {
                    retain.extend(lines[done..].iter().copied().filter(|l| !l.trim().is_empty()));
                }
                let rest = retain.join("\n") + "\n";
                write_atomic_private(&work, rest.as_bytes()).with_context(|| {
                    format!("rewriting remaining spool lines to {}", work.display())
                })?;
                if stopped_early {
                    return Ok(count);
                }
            } else {
                fs::remove_file(&work)
                    .with_context(|| format!("removing drained spool file {}", work.display()))?;
            }
        }
    }

    Ok(count)
}

/// Run a single Lua fold spec incrementally from its cursor up to `top`.
pub fn step_lua_fold(conn: &Connection, spec: &FoldSpec, top: i64) -> Result<bool> {
    let script_path = expand_tilde(&spec.script);
    let src = read_regular_string(&script_path, FILE_MAX)
        .with_context(|| format!("reading fold script {}", script_path.display()))?;
    let fn_name = spec.function.as_deref().unwrap_or(&spec.name);

    let meta_row: Option<(String, i64)> = conn
        .query_row(
            "SELECT version, cursor FROM view_fold_meta WHERE view = ?",
            params![spec.name],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();

    let mut cursor = match meta_row {
        Some((v, c)) if v == spec.version => c,
        _ => {
            conn.execute("DELETE FROM view_fold WHERE view = ?", params![spec.name])?;
            conn.execute(
                "DELETE FROM view_fold_meta WHERE view = ?",
                params![spec.name],
            )?;
            0
        }
    };

    if cursor >= top {
        // Ensure listener_cursor is in sync
        let _ = conn.execute(
            "INSERT OR REPLACE INTO listener_cursor (processor, version, last_rowid, updated_at) VALUES (?, ?, ?, ?)",
            params![format!("fold:{}", spec.name), spec.version, cursor, now_iso()],
        );
        return Ok(false);
    }

    if spec.names.is_empty() {
        return Ok(false);
    }

    let placeholders = vec!["?"; spec.names.len()].join(",");
    let sql = format!(
        "SELECT rowid, event_id, ts, name, session_id, position, source, org, payload \
         FROM event WHERE rowid > ? AND rowid <= ? AND name IN ({placeholders}) ORDER BY rowid LIMIT ?"
    );

    let mut events = Vec::new();
    let mut last_rowid = cursor;
    {
        let mut stmt = conn.prepare(&sql)?;
        let mut dyn_params: Vec<rusqlite::types::Value> = Vec::with_capacity(spec.names.len() + 3);
        dyn_params.push(rusqlite::types::Value::Integer(cursor));
        dyn_params.push(rusqlite::types::Value::Integer(top));
        for n in &spec.names {
            dyn_params.push(rusqlite::types::Value::Text(n.clone()));
        }
        dyn_params.push(rusqlite::types::Value::Integer(DEFAULT_BATCH as i64));

        let rows = stmt.query_map(rusqlite::params_from_iter(dyn_params), |r| {
            let rowid: i64 = r.get(0)?;
            let event_id: String = r.get(1)?;
            let ts: String = r.get(2)?;
            let name: String = r.get(3)?;
            let session_id: Option<String> = r.get(4)?;
            let position: Option<String> = r.get(5)?;
            let source: Option<String> = r.get(6)?;
            let org: Option<String> = r.get(7)?;
            let payload_s: Option<String> = r.get(8)?;
            Ok((rowid, event_id, ts, name, session_id, position, source, org, payload_s))
        })?;
        for r in rows {
            let (rowid, event_id, ts, name, session_id, position, source, org, payload_s) = r?;
            last_rowid = last_rowid.max(rowid);
            let payload: Value = payload_s
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_else(|| json!({}));
            let mut ev = json!({
                "rowid": rowid,
                "event_id": event_id,
                "ts": ts,
                "name": name,
                "session_id": session_id,
                "position": position,
                "source": source,
                "org": org,
                "payload": payload,
            });
            strip_nulls(&mut ev);
            events.push(ev);
        }
    }

    let next_cursor = if events.len() < DEFAULT_BATCH {
        top
    } else {
        last_rowid
    };

    let mut changed_any = false;
    let mut changed_map: Map<String, Value> = Map::new();

    if !events.is_empty() {
        let mut current_rows = Map::new();
        {
            let mut stmt = conn.prepare("SELECT key, row FROM view_fold WHERE view = ?")?;
            let iter = stmt.query_map(params![spec.name], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for item in iter {
                let (k, raw_row) = item?;
                if let Ok(mut v) = serde_json::from_str::<Value>(&raw_row) {
                    strip_nulls(&mut v);
                    current_rows.insert(k, v);
                }
            }
        }
        let res = eval_call(
            BTreeMap::new(),
            &src,
            fn_name,
            &[Value::Object(current_rows), Value::Array(events)],
        )
        .with_context(|| format!("lua fold {}::{}", spec.name, fn_name))?;
        if let Value::Object(map) = res {
            changed_any = !map.is_empty();
            changed_map = map;
        }
    }

    cursor = next_cursor;
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let tx_res: Result<()> = (|| {
        for (k, v) in changed_map {
            if v.is_null() {
                conn.execute(
                    "DELETE FROM view_fold WHERE view = ? AND key = ?",
                    params![spec.name, k],
                )?;
            } else {
                conn.execute(
                    "INSERT OR REPLACE INTO view_fold (view, key, row) VALUES (?, ?, ?)",
                    params![spec.name, k, serde_json::to_string(&v)?],
                )?;
            }
        }
        conn.execute(
            "INSERT OR REPLACE INTO view_fold_meta (view, version, cursor, at) VALUES (?, ?, ?, ?)",
            params![spec.name, spec.version, cursor, now_epoch()],
        )?;
        conn.execute(
            "INSERT OR REPLACE INTO listener_cursor (processor, version, last_rowid, updated_at) VALUES (?, ?, ?, ?)",
            params![format!("fold:{}", spec.name), spec.version, cursor, now_iso()],
        )?;
        Ok(())
    })();
    match tx_res {
        Ok(()) => conn.execute_batch("COMMIT")?,
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(e);
        }
    }
    if let Some(ref out_path) = spec.output_file {
        let out_p = expand_tilde(out_path);
        if changed_any || !out_p.exists() {
            let mut full_rows = Map::new();
            if let Ok(mut stmt) = conn.prepare("SELECT key, row FROM view_fold WHERE view = ?") {
                if let Ok(iter) = stmt.query_map(params![spec.name], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                }) {
                    for item in iter.flatten() {
                        if let Ok(v) = serde_json::from_str::<Value>(&item.1) {
                            full_rows.insert(item.0, v);
                        }
                    }
                }
            }
            if let Ok(bytes) = serde_json::to_vec(&Value::Object(full_rows)) {
                let _ = write_atomic_private(&out_p, &bytes);
            }
        }
    }
    Ok(changed_any)
}

#[derive(Debug, Default)]
struct JobState {
    cursor: i64,
    dirty: bool,
    last_event_at: f64,
    last_started_at: f64,
    last_tick_at: f64,
    running: bool,
}

fn load_avg_1m() -> Option<f64> {
    let raw = fs::read_to_string("/proc/loadavg").ok()?;
    raw.split_whitespace().next()?.parse::<f64>().ok()
}

fn cpu_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

fn spawn_job_detached(
    spec: JobSpec,
    state_dir: PathBuf,
    running_flags: Arc<Mutex<HashMap<String, bool>>>,
    ticks_map: Arc<Mutex<BTreeMap<String, Value>>>,
    seq_bump_flag: Arc<AtomicBool>,
) {
    let name = spec.name.clone();
    std::thread::spawn(move || {
        let res = run_job_child(&spec, &state_dir);
        match res {
            Ok(code) => {
                if code == 0 && spec.bump_views_seq {
                    seq_bump_flag.store(true, Ordering::Relaxed);
                }
                if code != 0 {
                    eprintln!("of-listen-rs: job {} exited with code {}", name, code);
                }
            }
            Err(e) => {
                eprintln!("of-listen-rs: job {} error: {:#}", name, e);
            }
        }
        if let Some(every) = spec.interval_s {
            if let Ok(mut tm) = ticks_map.lock() {
                tm.insert(name.clone(), json!({ "at": now_epoch(), "every": every }));
            }
        }
        if let Ok(mut rf) = running_flags.lock() {
            rf.insert(name, false);
        }
    });
}

fn run_job_child(spec: &JobSpec, state_dir: &Path) -> Result<i32> {
    if spec.cmd.is_empty() {
        return Ok(0);
    }
    // Optional non-overlapping lock check using flock(2) LOCK_EX | LOCK_NB.
    let _lock_guard = if let Some(ref lf) = spec.lock_file {
        let lp = if Path::new(lf).is_absolute() {
            PathBuf::from(lf)
        } else {
            state_dir.join(lf)
        };
        let f = OpenOptions::new()
            .write(true)
            .create(true)
            .mode(0o600)
            .open(&lp)?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            extern "C" {
                fn flock(fd: i32, operation: i32) -> i32;
            }
            const LOCK_EX: i32 = 2;
            const LOCK_NB: i32 = 4;
            if unsafe { flock(f.as_raw_fd(), LOCK_EX | LOCK_NB) } != 0 {
                // Another instance holds the lock; skip cleanly without overlap.
                return Ok(0);
            }
        }
        Some(f)
    } else {
        None
    };

    let nice_str = spec.nice.map(|n| n.to_string());
    let mut cmd = if let Some(ref ns) = nice_str {
        let mut c = Command::new("nice");
        c.arg("-n").arg(ns).args(&spec.cmd);
        c
    } else {
        let mut c = Command::new(&spec.cmd[0]);
        c.args(&spec.cmd[1..]);
        c
    };
    cmd.stdin(Stdio::null())
        .env("OF_AUTOMATION", "1")
        .env("SSH_AUTH_SOCK", "");
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }

    if let Some(ref lf) = spec.log_file {
        let lp = if Path::new(lf).is_absolute() {
            PathBuf::from(lf)
        } else {
            state_dir.join(lf)
        };
        if let Ok(out) = OpenOptions::new().create(true).append(true).mode(0o600).open(&lp) {
            if let Ok(err) = out.try_clone() {
                cmd.stdout(Stdio::from(out)).stderr(Stdio::from(err));
            }
        }
    } else {
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    }

    let mut child = cmd.spawn().with_context(|| format!("spawning job {}", spec.name))?;
    let deadline = Instant::now() + Duration::from_secs(spec.timeout_s.max(5));
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status.code().unwrap_or(1));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("job {} timed out after {}s", spec.name, spec.timeout_s);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn check_event_trigger(
    conn: &Connection,
    after: i64,
    top: i64,
    trigger_events: &[String],
    any_event: bool,
) -> Result<bool> {
    if top <= after {
        return Ok(false);
    }
    if any_event {
        return Ok(true);
    }
    if trigger_events.is_empty() {
        return Ok(false);
    }
    let placeholders = vec!["?"; trigger_events.len()].join(",");
    let sql = format!(
        "SELECT 1 FROM event WHERE rowid > ? AND rowid <= ? AND name IN ({placeholders}) LIMIT 1"
    );
    let mut dyn_params: Vec<rusqlite::types::Value> = Vec::with_capacity(trigger_events.len() + 2);
    dyn_params.push(rusqlite::types::Value::Integer(after));
    dyn_params.push(rusqlite::types::Value::Integer(top));
    for n in trigger_events {
        dyn_params.push(rusqlite::types::Value::Text(n.clone()));
    }
    let mut stmt = conn.prepare(&sql)?;
    let found = stmt
        .query_row(rusqlite::params_from_iter(dyn_params), |_| Ok(1i64))
        .ok()
        .is_some();
    Ok(found)
}

fn run_screen_check(conn: &Connection, sc: &ScreenCheckSpec) -> Result<()> {
    let script_path = expand_tilde(&sc.script);
    let src = read_regular_string(&script_path, FILE_MAX)
        .with_context(|| format!("reading screen_check script {}", script_path.display()))?;

    let list_out = Command::new(&sc.terminal_bin)
        .args(["agent", "list"])
        .env("OF_AUTOMATION", "1")
        .env("SSH_AUTH_SOCK", "")
        .output();
    let Ok(out) = list_out else {
        return Ok(());
    };
    if !out.status.success() {
        return Ok(());
    }
    let Ok(val) = serde_json::from_slice::<Value>(&out.stdout) else {
        return Ok(());
    };
    let agents = val
        .pointer("/result/agents")
        .or_else(|| val.get("agents"))
        .and_then(|v| v.as_array())
        .or_else(|| val.as_array())
        .cloned()
        .unwrap_or_default();

    // Load currently open blocked asks
    let mut answered: HashSet<String> = HashSet::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT payload FROM event WHERE name = 'of.agent_question_answered' AND payload LIKE '%ask_id%'",
    ) {
        if let Ok(iter) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            for pl in iter.flatten() {
                if let Ok(v) = serde_json::from_str::<Value>(&pl) {
                    if let Some(arr) = v.get("ask_ids").and_then(|x| x.as_array()) {
                        for a in arr {
                            if let Some(s) = a.as_str() {
                                answered.insert(s.to_string());
                            }
                        }
                    }
                    if let Some(s) = v.get("ask_id").and_then(|x| x.as_str()) {
                        answered.insert(s.to_string());
                    }
                }
            }
        }
    }
    let mut opened: HashMap<String, (String, String)> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT event_id, payload FROM event WHERE name = 'of.agent_question' \
         AND json_extract(payload, '$.detected_by') = 'blocked' ORDER BY ts",
    ) {
        if let Ok(iter) = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        }) {
            for (eid, pl) in iter.flatten() {
                if answered.contains(&eid) {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<Value>(&pl) {
                    let key = v
                        .get("session")
                        .or_else(|| v.get("pane"))
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string();
                    let fp = v
                        .get("fingerprint")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string();
                    if !key.is_empty() {
                        opened.insert(key, (eid, fp));
                    }
                }
            }
        }
    }

    let mut kept: HashSet<String> = HashSet::new();
    let mut seen: HashSet<String> = HashSet::new();

    for a in &agents {
        let status = a.get("agent_status").and_then(|v| v.as_str()).unwrap_or("");
        if status == "working" {
            continue;
        }
        let Some(pane) = a.get("pane_id").and_then(|v| v.as_str()) else {
            continue;
        };
        let sid = a
            .pointer("/agent_session/value")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let key = if !sid.is_empty() { sid } else { pane };
        if !seen.insert(key.to_string()) {
            continue;
        }
        let Ok(scr_out) = Command::new(&sc.terminal_bin)
            .args(["pane", "read", pane, "--source", "recent", "--lines", "40"])
            .env("OF_AUTOMATION", "1")
            .env("SSH_AUTH_SOCK", "")
            .output()
        else {
            continue;
        };
        if !scr_out.status.success() {
            continue;
        }
        let screen = String::from_utf8_lossy(&scr_out.stdout).to_string();
        let det = eval_call(
            BTreeMap::new(),
            &src,
            &sc.function,
            &[Value::String(screen)],
        )
        .unwrap_or(Value::Null);
        let Some(obj) = det.as_object() else {
            continue;
        };
        let fp = obj.get("fingerprint").and_then(|v| v.as_str()).unwrap_or("");
        if let Some((eid, old_fp)) = opened.get(key).or_else(|| opened.get(pane)) {
            if old_fp == fp {
                kept.insert(eid.clone());
                continue;
            }
        }
        let btype = obj.get("type").and_then(|v| v.as_str()).unwrap_or("blocked");
        let snippet = obj.get("snippet").and_then(|v| v.as_str()).unwrap_or("");
        let to = obj.get("to").and_then(|v| v.as_str()).unwrap_or("founder");
        let pos = a.get("name").and_then(|v| v.as_str());
        let ts = now_iso();
        let ev = json!({
            "schema": 1,
            "event_id": Uuid::now_v7().to_string(),
            "ts": ts,
            "name": "of.agent_question",
            "position": pos,
            "session": { "id": if sid.is_empty() { Value::Null } else { Value::String(sid.to_string()) } },
            "source": "of",
            "payload": {
                "detected_by": "blocked",
                "blocked_type": btype,
                "pane": pane,
                "session": if sid.is_empty() { Value::Null } else { Value::String(sid.to_string()) },
                "fingerprint": fp,
                "snippet": snippet,
                "to": to,
                "since": ts,
                "questions": [{ "question": format!("{} waits on a {} dialog.", pos.unwrap_or(pane), btype), "options": [] }],
            }
        });
        let _ = insert_event_record(conn, &ev);
    }

    // Reconcile vanished dialogs
    for (eid, _fp) in opened.values() {
        if !kept.contains(eid) {
            let ev = json!({
                "schema": 1,
                "event_id": Uuid::now_v7().to_string(),
                "ts": now_iso(),
                "name": "of.agent_question_answered",
                "source": "of",
                "payload": {
                    "ask_id": eid,
                    "ask_ids": [eid],
                    "via": "reconcile",
                    "reason": "dialog_closed",
                    "by": "of",
                }
            });
            let _ = insert_event_record(conn, &ev);
        }
    }
    Ok(())
}

pub fn run_lua_view(conn: &Connection, state_dir: &Path, lv: &LuaViewSpec, top: i64) -> Result<bool> {
    let script_path = expand_tilde(&lv.script);
    let src = read_regular_string(&script_path, FILE_MAX)
        .with_context(|| format!("reading lua_view script {}", script_path.display()))?;

    if lv.mode == "card_view" {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS view_asks (event_id TEXT PRIMARY KEY, ts TEXT, org TEXT, session_id TEXT,
               position TEXT, kind TEXT, text TEXT, state TEXT, closed_by TEXT, closed_at TEXT, closed_by_kind TEXT,
               to_ TEXT, delegation TEXT, labels TEXT, view_version TEXT, ask TEXT);
             CREATE TABLE IF NOT EXISTS view_ask_groups (n INTEGER PRIMARY KEY, since TEXT, kind TEXT, text TEXT,
               who TEXT, ask_ids TEXT, first TEXT);",
        )?;
        let names = if lv.trigger_events.is_empty() {
            vec![
                "of.agent_question".to_string(),
                "of.agent_question_answered".to_string(),
                "of.permission_request".to_string(),
                "of.ask_withdrawn".to_string(),
                "of.ask_amended".to_string(),
                "of.ask_reassigned".to_string(),
                "of.ask_escalated".to_string(),
                "of.ask_ref".to_string(),
                "of.decision_accepted".to_string(),
                "of.agent_question_judged".to_string(),
                "of.human_prompt".to_string(),
                "of.turn_end".to_string(),
                "of.session_end".to_string(),
                "of.permission_denied".to_string(),
                "of.permission_resolved".to_string(),
                "of.prompt_origin".to_string(),
            ]
        } else {
            lv.trigger_events.clone()
        };
        let placeholders = vec!["?"; names.len()].join(",");
        let sql = format!(
            "SELECT event_id, ts, name, session_id, position, source, org, payload, host_id \
             FROM event WHERE rowid <= ? AND name IN ({placeholders}) ORDER BY ts, event_id"
        );
        let mut raw_rows: Vec<(String, String, String, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>)> = Vec::new();
        {
            let mut stmt = conn.prepare(&sql)?;
            let mut dyn_params: Vec<rusqlite::types::Value> = Vec::with_capacity(names.len() + 1);
            dyn_params.push(rusqlite::types::Value::Integer(top));
            for n in &names {
                dyn_params.push(rusqlite::types::Value::Text(n.clone()));
            }
            let rows = stmt.query_map(rusqlite::params_from_iter(dyn_params), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<String>>(8)?,
                ))
            })?;
            for item in rows.flatten() {
                raw_rows.push(item);
            }
        }
        // Prune already-closed historical asks + irrelevant turn/session lifecycle rows so large
        // event stores (hundreds of thousands of rows) stay well within the Lua VM memory budget
        // while keeping 100% of open asks and recent activity (last 7 days) lossless.
        let mut closed_ask_ids: HashSet<String> = HashSet::new();
        for (_, _, name, _, _, _, _, pl_s, _) in &raw_rows {
            if matches!(
                name.as_str(),
                "of.agent_question_answered" | "of.ask_withdrawn" | "of.ask_escalated"
            ) {
                if let Some(pl) = pl_s.as_deref().and_then(|s| serde_json::from_str::<Value>(s).ok()) {
                    for key in ["ask_id", "event_id", "reply_to"] {
                        if let Some(id) = pl.get(key).and_then(|v| v.as_str()) {
                            if !id.is_empty() {
                                closed_ask_ids.insert(id.to_string());
                            }
                        }
                    }
                    if let Some(arr) = pl.get("ask_ids").and_then(|v| v.as_array()) {
                        for id in arr.iter().filter_map(|v| v.as_str()) {
                            if !id.is_empty() {
                                closed_ask_ids.insert(id.to_string());
                            }
                        }
                    }
                }
            }
        }
        let cutoff_ts = (chrono::Utc::now() - chrono::Duration::days(7))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();

        let mut active_ask_ids: HashSet<String> = HashSet::new();
        let mut perm_sessions: HashSet<String> = HashSet::new();
        let mut ask_sessions: HashSet<String> = HashSet::new();
        for (eid, ts, name, sid, _, _, _, _, _) in &raw_rows {
            let recent = ts.as_str() >= cutoff_ts.as_str();
            if name == "of.agent_question" || name == "of.permission_request" {
                if recent || !closed_ask_ids.contains(eid) {
                    active_ask_ids.insert(eid.clone());
                    if let Some(ref s) = sid {
                        ask_sessions.insert(s.clone());
                        if name == "of.permission_request" {
                            perm_sessions.insert(s.clone());
                        }
                    }
                }
            }
        }

        let mut events = Vec::new();
        for (eid, ts, name, sid, pos, src_s, org, pl_s, host) in raw_rows {
            let recent = ts.as_str() >= cutoff_ts.as_str();
            if name == "of.turn_end" {
                let keep = recent
                    && sid
                        .as_deref()
                        .map(|s| perm_sessions.contains(s))
                        .unwrap_or(false);
                if !keep {
                    continue;
                }
            } else if name == "of.human_prompt" || name == "of.session_end" {
                let keep = recent
                    && sid
                        .as_deref()
                        .map(|s| ask_sessions.contains(s))
                        .unwrap_or(false);
                if !keep {
                    continue;
                }
            } else if name == "of.agent_question" || name == "of.permission_request" {
                if !active_ask_ids.contains(&eid) {
                    continue;
                }
            } else if !recent {
                // Skip old auxiliary events (answers/refs/judgments) for already-pruned historical asks.
                let references_active = pl_s
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .map(|pl| {
                        ["ask_id", "event_id", "reply_to"]
                            .iter()
                            .filter_map(|k| pl.get(*k).and_then(|v| v.as_str()))
                            .any(|id| active_ask_ids.contains(id))
                            || pl
                                .get("ask_ids")
                                .and_then(|v| v.as_array())
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|v| v.as_str())
                                        .any(|id| active_ask_ids.contains(id))
                                })
                                .unwrap_or(false)
                    })
                    .unwrap_or(false);
                if !references_active {
                    continue;
                }
            }
            let pl: Value = if name == "of.turn_end" || name == "of.session_end" {
                json!({})
            } else if name == "of.human_prompt" {
                let origin = pl_s
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .and_then(|v| v.get("origin").and_then(|o| o.as_str()).map(String::from));
                match origin {
                    Some(o) => json!({ "origin": o }),
                    None => json!({}),
                }
            } else {
                pl_s.as_deref()
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_else(|| json!({}))
            };
            let mut ev = json!({
                "event_id": eid,
                "ts": ts,
                "name": name,
                "session_id": sid,
                "position": pos,
                "source": src_s,
                "org": org,
                "payload": pl,
                "host_id": host,
            });
            strip_nulls(&mut ev);
            events.push(ev);
        }
        let out = eval_call(BTreeMap::new(), &src, &lv.function, &[Value::Array(events)])?;
        let asks = out
            .get("asks")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let groups = out
            .get("groups")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        conn.execute_batch("BEGIN IMMEDIATE")?;
        let res: Result<()> = (|| {
            // Preserve pruned historical closed asks while replacing all open/recent rows cleanly.
            conn.execute(
                "DELETE FROM view_asks WHERE state IN ('open', 'escalated', 'claimed') OR ts >= ?1",
                params![cutoff_ts],
            )?;
            for a in &asks {
                let eid = a.get("event_id").and_then(|v| v.as_str()).unwrap_or("");
                if eid.is_empty() {
                    continue;
                }
                conn.execute(
                    "INSERT OR REPLACE INTO view_asks VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
                    params![
                        eid,
                        a.get("ts").and_then(|v| v.as_str()),
                        a.get("org").and_then(|v| v.as_str()),
                        a.get("session_id").and_then(|v| v.as_str()),
                        a.get("position").and_then(|v| v.as_str()),
                        a.get("kind").and_then(|v| v.as_str()),
                        a.get("text").and_then(|v| v.as_str()),
                        a.get("state").and_then(|v| v.as_str()),
                        a.get("closed_by").and_then(|v| v.as_str()),
                        a.get("closed_at").and_then(|v| v.as_str()),
                        a.get("closed_by_kind").and_then(|v| v.as_str()),
                        a.get("to").and_then(|v| v.as_str()),
                        a.get("delegation").and_then(|v| v.as_str()),
                        "{}",
                        lv.version,
                        serde_json::to_string(a)?,
                    ],
                )?;
            }
            conn.execute("DELETE FROM view_ask_groups", [])?;
            for (idx, g) in groups.iter().enumerate() {
                conn.execute(
                    "INSERT INTO view_ask_groups VALUES (?,?,?,?,?,?,?)",
                    params![
                        idx as i64,
                        g.get("since").and_then(|v| v.as_str()).unwrap_or(""),
                        g.get("kind").and_then(|v| v.as_str()).unwrap_or(""),
                        g.get("text").and_then(|v| v.as_str()).unwrap_or(""),
                        serde_json::to_string(g.get("who").unwrap_or(&json!([])))?,
                        serde_json::to_string(g.get("ask_ids").unwrap_or(&json!([])))?,
                        serde_json::to_string(g.get("first").unwrap_or(&Value::Null))?,
                    ],
                )?;
            }
            conn.execute(
                "INSERT OR REPLACE INTO listener_cursor (processor, version, last_rowid, updated_at) VALUES (?, ?, ?, ?)",
                params![lv.name, lv.version, top, now_iso()],
            )?;
            Ok(())
        })();
        match res {
            Ok(()) => conn.execute_batch("COMMIT")?,
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(e);
            }
        }
        return Ok(true);
    }

    if lv.mode == "pulse_eval" {
        let mut asks = Vec::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT event_id, ts, COALESCE(position,''), COALESCE(state,''), COALESCE(to_,''), \
             COALESCE(json_extract(ask, '$.ref'), substr(event_id, -8)) \
             FROM view_asks WHERE state = 'open'",
        ) {
            if let Ok(iter) = stmt.query_map([], |r| {
                Ok(json!({
                    "event_id": r.get::<_, String>(0)?,
                    "ts": r.get::<_, String>(1)?,
                    "position": r.get::<_, String>(2)?,
                    "state": r.get::<_, String>(3)?,
                    "to": r.get::<_, String>(4)?,
                    "ref": r.get::<_, String>(5)?,
                }))
            }) {
                asks = iter.flatten().collect();
            }
        }
        let mut pos_map: HashMap<String, Value> = HashMap::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT position, COALESCE(json_extract(payload, '$.state'),''), \
             COALESCE(json_extract(payload, '$.waiting_on'), json_extract(payload, '$.on'), '') \
             FROM event WHERE name = 'of.state_declared' AND position IS NOT NULL ORDER BY rowid ASC",
        ) {
            if let Ok(iter) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            }) {
                for (name, state, won) in iter.flatten() {
                    pos_map.insert(
                        name.clone(),
                        json!({ "name": name, "state": state, "waiting_on": won }),
                    );
                }
            }
        }
        let input = json!({
            "now_epoch": now_epoch(),
            "asks": asks,
            "positions": pos_map.into_values().collect::<Vec<Value>>(),
        });
        let out = eval_call(BTreeMap::new(), &src, &lv.function, &[input])?;
        let ts = now_iso();
        let pulse_payload = json!({
            "observed_at": ts,
            "summary": out.get("summary").cloned().unwrap_or_else(|| json!({})),
            "positions": out.get("positions").cloned().unwrap_or_else(|| json!([])),
            "stale": out.get("stale").cloned().unwrap_or_else(|| json!([])),
            "dead_end": out.get("dead_end").cloned().unwrap_or_else(|| json!([])),
            "escalation_due": out.get("escalation_due").cloned().unwrap_or_else(|| json!([])),
        });
        let _ = write_atomic_private(
            &state_dir.join("pulse.json"),
            serde_json::to_string_pretty(&pulse_payload)?.as_bytes(),
        );
        let ev = json!({
            "schema": 1,
            "event_id": Uuid::now_v7().to_string(),
            "ts": ts,
            "name": "of.pulse",
            "source": "of",
            "payload": pulse_payload,
        });
        let _ = insert_event_record(conn, &ev);
        let _ = conn.execute(
            "INSERT OR REPLACE INTO listener_cursor (processor, version, last_rowid, updated_at) VALUES (?, ?, ?, ?)",
            params![lv.name, lv.version, top, now_iso()],
        );
        return Ok(false);
    }

    bail!("unknown lua_view mode: {:?}", lv.mode)
}

pub fn load_config(opts: &ListenOpts) -> Result<ListenConfig> {
    let cfg_path = opts
        .config
        .clone()
        .unwrap_or_else(default_config_path);
    let mut cfg: ListenConfig = if cfg_path.exists() {
        let raw = read_regular_string(&cfg_path, FILE_MAX)
            .with_context(|| format!("reading {}", cfg_path.display()))?;
        serde_yaml::from_str(&raw)
            .with_context(|| format!("parsing {}", cfg_path.display()))?
    } else {
        ListenConfig {
            state_dir: None,
            db_path: None,
            poll_ms: DEFAULT_POLL_MS,
            heartbeat_s: DEFAULT_HEARTBEAT_S,
            spool_s: DEFAULT_SPOOL_S,
            ticks_stale_s: DEFAULT_TICKS_STALE_S,
            folds: vec![],
            screen_checks: vec![],
            lua_views: vec![],
            jobs: vec![],
        }
    };
    if opts.state_dir.is_some() {
        cfg.state_dir = opts.state_dir.clone();
    }
    Ok(cfg)
}

pub fn run_listen(opts: ListenOpts) -> Result<()> {
    let cfg = load_config(&opts)?;
    let state_dir = cfg
        .state_dir
        .as_deref()
        .map(expand_tilde)
        .unwrap_or_else(default_state_dir);
    fs::create_dir_all(&state_dir)?;
    let _ = fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700));
    let db_path = cfg
        .db_path
        .as_deref()
        .map(expand_tilde)
        .unwrap_or_else(|| state_dir.join("of.db"));

    let conn = open_store_safe(&db_path)?;
    let top0: i64 = conn
        .query_row("SELECT COALESCE(MAX(rowid), 0) FROM event", [], |r| r.get(0))
        .unwrap_or(0);

    let mut job_states: HashMap<String, JobState> = HashMap::new();
    let now0 = now_epoch();
    let running_flags: Arc<Mutex<HashMap<String, bool>>> = Arc::new(Mutex::new(HashMap::new()));
    let ticks_map: Arc<Mutex<BTreeMap<String, Value>>> = Arc::new(Mutex::new(BTreeMap::new()));
    let seq_bump_flag = Arc::new(AtomicBool::new(false));

    // Prune stale cursors only if we know the active set
    let mut active_names: HashSet<String> = HashSet::new();
    for f in &cfg.folds {
        active_names.insert(format!("fold:{}", f.name));
    }
    for j in &cfg.jobs {
        active_names.insert(j.name.clone());
        let saved: Option<(String, i64)> = conn
            .query_row(
                "SELECT version, last_rowid FROM listener_cursor WHERE processor = ?",
                params![j.name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        let cursor = match saved {
            Some((v, c)) if v == j.version => c,
            _ => {
                let start = if j.from_now { top0 } else { 0 };
                let _ = conn.execute(
                    "INSERT OR REPLACE INTO listener_cursor (processor, version, last_rowid, updated_at) VALUES (?, ?, ?, ?)",
                    params![j.name, j.version, start, now_iso()],
                );
                start
            }
        };
        let initial_tick = if let Some(iv) = j.interval_s {
            // Match Python listener behavior: first periodic tick ~20s after boot (or immediately if run_on_start)
            if j.run_on_start {
                now0 - iv as f64
            } else {
                now0 - iv as f64 + 20.0
            }
        } else {
            now0
        };
        if let Some(iv) = j.interval_s {
            if let Ok(mut tm) = ticks_map.lock() {
                tm.insert(j.name.clone(), json!({ "at": now0, "every": iv }));
            }
        }
        job_states.insert(
            j.name.clone(),
            JobState {
                cursor,
                dirty: j.run_on_start,
                last_event_at: 0.0,
                last_started_at: 0.0,
                last_tick_at: initial_tick,
                running: false,
            },
        );
    }

    eprintln!(
        "of-listen-rs: db={} folds={} jobs={} top_rowid={}",
        db_path.display(),
        cfg.folds.len(),
        cfg.jobs.len(),
        top0
    );

    // Initial heartbeat & ticks touch
    touch_private(&state_dir.join("listen.heartbeat"));
    touch_private(&state_dir.join("listen.ticks"));
    let _ = conn.execute(
        "INSERT OR REPLACE INTO listener_meta (key, value) VALUES ('heartbeat', ?)",
        params![now_epoch().to_string()],
    );

    let mut last_beat = Instant::now();
    let mut last_spool = Instant::now() - Duration::from_secs(cfg.spool_s);
    let mut last_ticks_save = Instant::now();
    let mut screen_last: HashMap<String, f64> = HashMap::new();
    let mut lv_cursor: HashMap<String, i64> = HashMap::new();
    let mut lv_last: HashMap<String, f64> = HashMap::new();
    for lv in &cfg.lua_views {
        let saved: i64 = conn
            .query_row(
                "SELECT last_rowid FROM listener_cursor WHERE processor = ?",
                params![lv.name],
                |r| r.get(0),
            )
            .unwrap_or(0);
        lv_cursor.insert(lv.name.clone(), saved);
        lv_last.insert(lv.name.clone(), 0.0);
    }
    let poll_dur = Duration::from_millis(cfg.poll_ms.max(100));
    let ncpus = cpu_count() as f64;

    loop {
        let now = now_epoch();

        // 1. Drain spool periodically
        if last_spool.elapsed() >= Duration::from_secs(cfg.spool_s) {
            last_spool = Instant::now();
            if let Err(e) = drain_spool(&conn, &state_dir, Duration::from_secs(2)) {
                eprintln!("of-listen-rs: spool drain error: {:#}", e);
            }
        }

        // 2. Read current log top
        let top: i64 = conn
            .query_row("SELECT COALESCE(MAX(rowid), 0) FROM event", [], |r| r.get(0))
            .unwrap_or(0);

        let mut views_changed = seq_bump_flag.swap(false, Ordering::Relaxed);

        // 3. Run native pure-Lua incremental folds
        for fold in &cfg.folds {
            match step_lua_fold(&conn, fold, top) {
                Ok(changed) => {
                    if changed {
                        views_changed = true;
                    }
                }
                Err(e) => {
                    eprintln!("of-listen-rs: fold {} error: {:#}", fold.name, e);
                }
            }
        }

        // 3b. Run native pure-Lua screen checks (e.g. blocked dialog detection)
        for sc in &cfg.screen_checks {
            let prev = screen_last.get(&sc.name).copied().unwrap_or(0.0);
            if now - prev >= sc.interval_s as f64 {
                screen_last.insert(sc.name.clone(), now);
                if let Err(e) = run_screen_check(&conn, sc) {
                    eprintln!("of-listen-rs: screen_check {} error: {:#}", sc.name, e);
                }
                if let Ok(mut tm) = ticks_map.lock() {
                    tm.insert(sc.name.clone(), json!({ "at": now, "every": sc.interval_s }));
                }
            }
        }

        // 3c. Run native pure-Lua views (card_view projector & pulse_eval)
        for lv in &cfg.lua_views {
            let cur = lv_cursor.get(&lv.name).copied().unwrap_or(0);
            let prev_t = lv_last.get(&lv.name).copied().unwrap_or(0.0);
            let has_trigger = if top > cur && lv.interval_s.is_none() {
                check_event_trigger(&conn, cur, top, &lv.trigger_events, lv.trigger_events.is_empty())
                    .unwrap_or(false)
            } else {
                false
            };
            let should_run = if let Some(iv) = lv.interval_s {
                now - prev_t >= iv as f64
            } else {
                has_trigger && (now - prev_t >= lv.min_gap_s as f64)
            };
            if should_run {
                lv_last.insert(lv.name.clone(), now);
                match run_lua_view(&conn, &state_dir, lv, top) {
                    Ok(changed) => {
                        lv_cursor.insert(lv.name.clone(), top);
                        if changed {
                            views_changed = true;
                        }
                    }
                    Err(e) => {
                        eprintln!("of-listen-rs: lua_view {} error: {:#}", lv.name, e);
                    }
                }
                if let Some(iv) = lv.interval_s {
                    if let Ok(mut tm) = ticks_map.lock() {
                        tm.insert(lv.name.clone(), json!({ "at": now, "every": iv }));
                    }
                }
            } else if top > cur && lv.interval_s.is_none() && !has_trigger {
                // Only advance past non-triggering events; debounced trigger events stay pending
                // until min_gap_s elapses so they are projected even if no further event arrives.
                lv_cursor.insert(lv.name.clone(), top);
                let _ = conn.execute(
                    "INSERT OR REPLACE INTO listener_cursor (processor, version, last_rowid, updated_at) VALUES (?, ?, ?, ?)",
                    params![lv.name, lv.version, top, now_iso()],
                );
            }
        }

        // 4. Advance job cursors & trigger jobs
        for job in &cfg.jobs {
            let st = job_states.get_mut(&job.name).unwrap();
            st.running = running_flags
                .lock()
                .ok()
                .and_then(|m| m.get(&job.name).copied())
                .unwrap_or(false);

            if top > st.cursor {
                let matched = check_event_trigger(
                    &conn,
                    st.cursor,
                    top,
                    &job.trigger_events,
                    job.any_event,
                )
                .unwrap_or(false);
                if matched {
                    st.dirty = true;
                    st.last_event_at = now;
                }
                st.cursor = top;
                if !job.own_cursor {
                    let _ = conn.execute(
                        "INSERT OR REPLACE INTO listener_cursor (processor, version, last_rowid, updated_at) VALUES (?, ?, ?, ?)",
                        params![job.name, job.version, top, now_iso()],
                    );
                }
            }

            if st.running {
                continue;
            }

            let event_ready = st.dirty
                && (!job.trigger_events.is_empty() || job.any_event || job.run_on_start)
                && job.interval_s.is_none()
                && (now - st.last_event_at >= job.quiet_s as f64)
                && (now - st.last_started_at >= job.min_gap_s as f64);

            let interval_ready = if let Some(iv) = job.interval_s {
                let due = now - st.last_tick_at >= iv as f64;
                if due {
                    if job.only_when_dirty {
                        st.dirty && (now - st.last_event_at >= job.quiet_s as f64)
                    } else {
                        true
                    }
                } else {
                    false
                }
            } else {
                false
            };

            if event_ready || interval_ready {
                // Optional load gating
                if let Some(factor) = job.max_load_factor {
                    if let Some(load) = load_avg_1m() {
                        let waited = now - st.last_started_at;
                        let max_wait = job.max_wait_s.unwrap_or(7200) as f64;
                        if load > factor * ncpus && waited < max_wait {
                            continue;
                        }
                    }
                }
                st.dirty = false;
                st.last_started_at = now;
                if job.interval_s.is_some() {
                    st.last_tick_at = now;
                }
                st.running = true;
                if let Ok(mut rf) = running_flags.lock() {
                    rf.insert(job.name.clone(), true);
                }
                spawn_job_detached(
                    job.clone(),
                    state_dir.clone(),
                    Arc::clone(&running_flags),
                    Arc::clone(&ticks_map),
                    Arc::clone(&seq_bump_flag),
                );
            }
        }

        if views_changed {
            bump_views_seq(&state_dir);
        }

        // 5. Save listen-ticks.json and touch listen.ticks periodically if no timer is stuck
        if last_ticks_save.elapsed() >= Duration::from_secs(10) {
            last_ticks_save = Instant::now();
            if let Ok(tm) = ticks_map.lock() {
                let mut stuck = false;
                for j in &cfg.jobs {
                    if let Some(iv) = j.interval_s {
                        let at = tm
                            .get(&j.name)
                            .and_then(|v| v.get("at"))
                            .and_then(|v| v.as_f64())
                            .unwrap_or(now);
                        if now - at > (iv + cfg.ticks_stale_s) as f64 {
                            stuck = true;
                            break;
                        }
                    }
                }
                if let Ok(bytes) = serde_json::to_vec(&*tm) {
                    let _ = write_atomic_private(&state_dir.join("listen-ticks.json"), &bytes);
                }
                if !stuck {
                    touch_private(&state_dir.join("listen.ticks"));
                }
            }
        }

        // 6. Heartbeat
        if last_beat.elapsed() >= Duration::from_secs(cfg.heartbeat_s) {
            last_beat = Instant::now();
            touch_private(&state_dir.join("listen.heartbeat"));
            let _ = conn.execute(
                "INSERT OR REPLACE INTO listener_meta (key, value) VALUES ('heartbeat', ?)",
                params![now_epoch().to_string()],
            );
        }

        std::thread::sleep(poll_dur);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spool_drains_events_and_hook_records_atomically() {
        let dir = std::env::temp_dir().join(format!("of-listen-spool-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("spool")).unwrap();
        let db = dir.join("of.db");
        let conn = open_store_safe(&db).unwrap();

        let ev_line = json!({
            "event_id": "01a22378-0000-7000-8000-000000000001",
            "ts": "2026-11-28T18:00:00.000Z",
            "name": "of.agent_question_answered",
            "org": "acme",
            "payload": {"ask_id": "ask-1", "by": "owner", "via": "cli", "answer": "yes"}
        });
        fs::write(
            dir.join("spool/events.jsonl"),
            format!("{}\n", serde_json::to_string(&ev_line).unwrap()),
        )
        .unwrap();

        let hr_line = json!({
            "hook_event": "PreToolUse",
            "session_id": "sess-1",
            "raw": {"tool": "Read"}
        });
        fs::write(
            dir.join("spool/hook-raw.jsonl"),
            format!("{}\n", serde_json::to_string(&hr_line).unwrap()),
        )
        .unwrap();

        let n = drain_spool(&conn, &dir, Duration::from_secs(5)).unwrap();
        assert_eq!(n, 2);
        let ev_cnt: i64 = conn
            .query_row("SELECT count(*) FROM event", [], |r| r.get(0))
            .unwrap();
        let hr_cnt: i64 = conn
            .query_row("SELECT count(*) FROM hook_record", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ev_cnt, 1);
        assert_eq!(hr_cnt, 1);
        assert!(!dir.join("spool/events.jsonl").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lua_fold_projects_and_advances_cursor_incrementally() {
        let dir = std::env::temp_dir().join(format!("of-listen-fold-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("of.db");
        let conn = open_store_safe(&db).unwrap();

        let script = dir.join("fold.lua");
        fs::write(
            &script,
            r#"
            local M = {}
            function M.demo(rows, events)
              local out = {}
              for _, e in ipairs(events) do
                local k = e.payload.k
                local cur = out[k] or rows[k] or { count = 0 }
                out[k] = { count = cur.count + 1, last = e.event_id }
              end
              return out
            end
            return M
            "#,
        )
        .unwrap();

        insert_event_record(
            &conn,
            &json!({
                "event_id": "e1",
                "ts": "2026-11-28T18:00:00Z",
                "name": "demo.ev",
                "payload": {"k": "alpha"}
            }),
        )
        .unwrap();

        let spec = FoldSpec {
            name: "demo".into(),
            version: "1".into(),
            names: vec!["demo.ev".into()],
            script: script.clone(),
            function: Some("demo".into()),
            output_file: None,
        };

        assert!(step_lua_fold(&conn, &spec, 1).unwrap());
        let row1: String = conn
            .query_row(
                "SELECT row FROM view_fold WHERE view = 'demo' AND key = 'alpha'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let v1: Value = serde_json::from_str(&row1).unwrap();
        assert_eq!(v1["count"], 1);

        // Second event increments existing folded row
        insert_event_record(
            &conn,
            &json!({
                "event_id": "e2",
                "ts": "2026-11-28T18:01:00Z",
                "name": "demo.ev",
                "payload": {"k": "alpha"}
            }),
        )
        .unwrap();
        assert!(step_lua_fold(&conn, &spec, 2).unwrap());
        let row2: String = conn
            .query_row(
                "SELECT row FROM view_fold WHERE view = 'demo' AND key = 'alpha'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let v2: Value = serde_json::from_str(&row2).unwrap();
        assert_eq!(v2["count"], 2);
        assert_eq!(v2["last"], "e2");

        // Running again with no new events returns false
        assert!(!step_lua_fold(&conn, &spec, 2).unwrap());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn drain_spool_retains_working_spool_when_quarantine_fails() {
        let dir = std::env::temp_dir().join(format!("of-listen-quar-{}", uuid::Uuid::now_v7()));
        let spool = dir.join("spool");
        fs::create_dir_all(&spool).unwrap();
        let conn = open_store_safe(&dir.join("of.db")).unwrap();

        // Block the quarantine target path by placing a directory at quarantine-events.jsonl
        let qpath = spool.join("quarantine-events.jsonl");
        fs::create_dir_all(&qpath).unwrap();

        let bad_line = "{not valid json";
        let good_line = r#"{"event_id":"ev-good-1","ts":"2026-11-28T18:00:00Z","name":"demo.ok","payload":{}}"#;
        fs::write(spool.join("events.jsonl"), format!("{good_line}\n{bad_line}\n")).unwrap();

        // First drain MUST return Err and retain the .draining.* spool file
        let err = drain_spool(&conn, &dir, Duration::from_secs(5));
        assert!(err.is_err(), "expected quarantine failure to propagate as Err");
        let draining: Vec<PathBuf> = fs::read_dir(&spool)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().starts_with("events.jsonl.draining."))
                    .unwrap_or(false)
            })
            .collect();
        assert_eq!(draining.len(), 1, "working spool file must be retained on quarantine failure");
        let retained = fs::read_to_string(&draining[0]).unwrap();
        assert!(retained.contains(bad_line));

        // Remove the blocker directory; next drain succeeds, writes quarantine durably, and removes working spool
        fs::remove_dir(&qpath).unwrap();
        drain_spool(&conn, &dir, Duration::from_secs(5)).unwrap();
        assert!(!draining[0].exists(), "working spool file should be removed after durable quarantine");
        let qcontent = fs::read_to_string(&qpath).unwrap();
        assert!(qcontent.contains(bad_line));

        let _ = fs::remove_dir_all(&dir);
    }
}
