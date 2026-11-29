//! Native Rust Coordination & Relay Server (zero-opinion drop-in for `server.yaml` + `server.db`).
//!
//! Serves the standard OF v1 coordination & message-relay wire protocol directly over:
//! - Plain Unix socket (`http.sock`, `0o600`),
//! - TLS-over-Unix-socket (`tls.sock`, `0o600` via `tokio-rustls`), and/or
//! - Optional loopback TCP (`host:port`).
//!
//! Mounts existing `server.db` SQLite databases in-place (WAL mode), eliminates the separate
//! writer subprocess by writing coordination events directly into `coord`, and wakes long-polling
//! clients immediately via async `tokio::sync::Notify`.

use crate::supervisor::bind_private_unix_socket;
use anyhow::{anyhow, Context, Result};
use axum::{
    body::Bytes,
    extract::{Path as AxumPath, Query, State},
    http::{header, HeaderMap, StatusCode},
    routing::{delete, get, post, put},
    Json, Router,
};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use base64::Engine;
use chrono::{SecondsFormat, Utc};
use flate2::read::GzDecoder;
use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Cursor, Read, Write as _};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;
use tokio_rustls::TlsAcceptor;
use uuid::Uuid;

pub const SERVER_VERSION: &str = "0.4";
pub const AUTH_NAMESPACE: &str = "of-server";
const PRESENCE_TTL_S: f64 = 180.0;
const LEASE_S: f64 = 90.0;
const ALIAS_TTL_S: f64 = 30.0 * 86400.0;
const ALIAS_QUIET_S: f64 = 7.0 * 86400.0;
const MAX_WAIT_S: f64 = 30.0;
const BACKOFF_S: f64 = 30.0;
const BACKOFF_MAX_S: f64 = 900.0;
const MAX_FAILURES: i64 = 5;
const MAX_TEXT_BYTES: usize = 64 * 1024;
const QUEUED_LIMIT: i64 = 100;
const UNSENT_ITEMS: i64 = 10;
const CARD_FLOOR_MAX: i64 = 1_000_000;
const COORD_RETENTION_S: f64 = 30.0 * 86400.0;

const SHARED_COORD_EVENTS: &[&str] = &[
    "of.agent_question",
    "of.agent_question_judged",
    "of.agent_question_answered",
    "of.ask_escalated",
    "of.ask_withdrawn",
    "of.ask_amended",
    "of.ask_reassigned",
    "of.escalation_due",
    "of.question_labelled",
    "of.ask_handed",
    "of.ask_snoozed",
    "of.state_declared",
    "of.stall_detected",
    "of.nudge_sent",
    "of.ask_ref",
    "of.booking_judged",
    "of.holder_changed",
    "of.holder_bound",
    "of.holder_unbound",
    "of.mandate_changed",
    "of.issue_labelled",
    "of.diff_approved",
    "of.diff_applied",
    "of.loop_hypothesis",
    "of.loop_run",
    "of.loop_decision",
    "of.loop_cost",
    "of.loop_run_located",
    "of.loop_wait",
    "of.spend_hours",
    "of.ask_transition",
    "of.ask_stopped",
    "of.ask_held",
];

const SERVER_ONLY_EVENTS: &[&str] = &["of.decision_accepted", "of.decision_cutover"];

const DDL: &str = r#"
CREATE TABLE IF NOT EXISTS machines (
  machine_id TEXT PRIMARY KEY, pubkey TEXT NOT NULL, orgs TEXT NOT NULL,
  raw_orgs TEXT NOT NULL, tenant INTEGER NOT NULL DEFAULT 0, enrolled_at TEXT,
  revoked_at TEXT, person TEXT, allowed_raw TEXT NOT NULL DEFAULT '[]',
  consent TEXT NOT NULL DEFAULT '{}'
);
CREATE TABLE IF NOT EXISTS challenges (nonce TEXT PRIMARY KEY, machine_id TEXT, expires REAL);
CREATE TABLE IF NOT EXISTS tokens (token_sha TEXT PRIMARY KEY, machine_id TEXT, expires REAL);
CREATE TABLE IF NOT EXISTS batches (
  seq INTEGER PRIMARY KEY AUTOINCREMENT, batch_id TEXT UNIQUE, machine_id TEXT,
  body_sha TEXT, state TEXT, accepted INTEGER, rejected TEXT, by_org TEXT,
  created_at TEXT, committed_at TEXT, attempts INTEGER DEFAULT 0, error TEXT,
  tiers TEXT, duplicates INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS seen (k BLOB PRIMARY KEY) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS invites (
  code_sha TEXT PRIMARY KEY, orgs TEXT NOT NULL, raw_allowed TEXT NOT NULL,
  person TEXT, note TEXT, created_by TEXT, created_at TEXT, expires REAL,
  used_at TEXT, used_by TEXT
);
CREATE TABLE IF NOT EXISTS card_refs (
  event_id TEXT PRIMARY KEY, org TEXT NOT NULL, prefix TEXT NOT NULL,
  number INTEGER NOT NULL, machine_id TEXT, at TEXT NOT NULL,
  UNIQUE (org, prefix, number)
);
CREATE TABLE IF NOT EXISTS card_seeds (
  org TEXT NOT NULL, prefix TEXT NOT NULL, highest INTEGER, at TEXT, by TEXT,
  PRIMARY KEY (org, prefix)
);
CREATE TABLE IF NOT EXISTS presence (
  machine_id TEXT, org TEXT, position TEXT, session_id TEXT, state TEXT,
  pane TEXT, kind TEXT, updated REAL, PRIMARY KEY (machine_id, org, position)
);
CREATE TABLE IF NOT EXISTS messages (
  seq INTEGER PRIMARY KEY AUTOINCREMENT, msg_id TEXT UNIQUE, body_sha TEXT,
  to_org TEXT, to_position TEXT, from_org TEXT, from_position TEXT, text TEXT,
  reply_to TEXT, grant_id TEXT, authority TEXT, authority_reason TEXT,
  sender_machine TEXT, sender_person TEXT, created_at TEXT, created REAL,
  state TEXT, leased_to TEXT, lease_until REAL, attempts INTEGER DEFAULT 0,
  failures INTEGER DEFAULT 0, done_at TEXT, reason TEXT,
  priority TEXT DEFAULT 'normal', moved_from TEXT, moved_by TEXT
);
CREATE INDEX IF NOT EXISTS messages_to ON messages (to_org, to_position, state);
CREATE INDEX IF NOT EXISTS messages_from ON messages (from_org, from_position, state);
CREATE TABLE IF NOT EXISTS position_aliases (
  org TEXT, alias TEXT, position TEXT, machine_id TEXT, updated REAL,
  PRIMARY KEY (org, alias)
);
CREATE TABLE IF NOT EXISTS presented (
  org TEXT, position TEXT, last_seen REAL, PRIMARY KEY (org, position)
);
CREATE TABLE IF NOT EXISTS health_checks (
  name TEXT PRIMARY KEY, state TEXT, value REAL, since TEXT,
  updated TEXT, told TEXT, reminded TEXT
);
CREATE TABLE IF NOT EXISTS coord (
  seq INTEGER PRIMARY KEY AUTOINCREMENT, org TEXT NOT NULL, event_id TEXT NOT NULL,
  name TEXT, ts TEXT, host_id TEXT, record TEXT NOT NULL, added REAL NOT NULL,
  UNIQUE (org, event_id)
);
CREATE INDEX IF NOT EXISTS coord_org_seq ON coord (org, seq);
CREATE INDEX IF NOT EXISTS coord_added ON coord (added);
CREATE TABLE IF NOT EXISTS sent_across (
  msg_id TEXT PRIMARY KEY, from_org TEXT, from_position TEXT, to_org TEXT,
  to_position TEXT, sender_machine TEXT, created REAL
);
CREATE INDEX IF NOT EXISTS sent_across_created ON sent_across (created);
CREATE TABLE IF NOT EXISTS records (
  seq INTEGER PRIMARY KEY AUTOINCREMENT, batch_id TEXT NOT NULL,
  record_type TEXT NOT NULL, record_id TEXT, org TEXT NOT NULL,
  host_id TEXT, ts TEXT, body TEXT NOT NULL, added REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS records_org_type ON records (org, record_type, seq);
"#;

#[derive(Debug, Clone, Deserialize, Default)]
pub struct TlsConfig {
    pub socket: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub cert: Option<String>,
    pub key: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CoordConfig {
    #[serde(default = "default_state_dir")]
    pub state_dir: String,
    #[serde(default)]
    pub socket: Option<String>,
    #[serde(default)]
    pub tls: Option<TlsConfig>,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub orgs: Option<HashMap<String, Value>>,
    #[serde(default = "default_true")]
    pub health_detail: bool,
    #[serde(default = "default_token_ttl")]
    pub token_ttl: f64,
    #[serde(default = "default_challenge_ttl")]
    pub challenge_ttl: f64,
    #[serde(default = "default_max_body")]
    pub max_body: usize,
}

fn default_state_dir() -> String {
    "~/.local/state/of/server".into()
}
fn default_true() -> bool {
    true
}
fn default_token_ttl() -> f64 {
    3600.0
}
fn default_challenge_ttl() -> f64 {
    60.0
}
fn default_max_body() -> usize {
    64 * 1024 * 1024
}

#[derive(Clone, Debug)]
struct MachineRow {
    machine_id: String,
    orgs: Vec<String>,
    raw_orgs: Vec<String>,
    tenant: bool,
    person: Option<String>,
}

pub struct CoordState {
    pub cfg: CoordConfig,
    pub served: Option<HashSet<String>>,
    pub db: Arc<Mutex<Connection>>,
    pub coord_notify: Arc<Notify>,
    pub msg_notify: Arc<Notify>,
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

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn iso_from_epoch(ts: f64) -> String {
    let secs = ts.floor() as i64;
    let nanos = ((ts - ts.floor()) * 1e9) as u32;
    chrono::DateTime::from_timestamp(secs, nanos)
        .unwrap_or_else(Utc::now)
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

fn random_token_urlsafe() -> Result<String> {
    let mut bytes = [0u8; 32];
    let mut f = fs::File::open("/dev/urandom").context("opening /dev/urandom")?;
    f.read_exact(&mut bytes)?;
    Ok(B64URL.encode(bytes))
}

fn problem(status: StatusCode, typ: &str, title: impl Into<String>) -> (StatusCode, Json<Value>) {
    (
        status,
        Json(json!({
            "type": typ,
            "title": title.into(),
            "status": status.as_u16(),
        })),
    )
}

fn problem_extra(
    status: StatusCode,
    typ: &str,
    title: impl Into<String>,
    extra: Value,
) -> (StatusCode, Json<Value>) {
    let mut obj = json!({
        "type": typ,
        "title": title.into(),
        "status": status.as_u16(),
    });
    if let (Some(dst), Some(src)) = (obj.as_object_mut(), extra.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    (status, Json(obj))
}

fn valid_org_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-' || *c == b'_')
}

fn valid_pos_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 32
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-' || *c == b'_')
}

fn valid_card_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    (2..=5).contains(&b.len()) && b.iter().all(|c| c.is_ascii_uppercase())
}

fn valid_card_event(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 128
        && b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(*c, b'_' | b'.' | b':' | b'-'))
}

fn parse_address(a: &str) -> std::result::Result<(String, String), (StatusCode, Json<Value>)> {
    let Some((org, pos)) = a.split_once(':') else {
        return Err(problem(
            StatusCode::BAD_REQUEST,
            "address",
            format!("address must be <org>:<position>, got {a:?}"),
        ));
    };
    if org.is_empty() || pos.is_empty() {
        return Err(problem(
            StatusCode::BAD_REQUEST,
            "address",
            format!("address must be <org>:<position>, got {a:?}"),
        ));
    }
    Ok((org.to_string(), pos.to_string()))
}

fn is_shared_coord_event(name: &str) -> bool {
    if SERVER_ONLY_EVENTS.contains(&name) {
        return false;
    }
    SHARED_COORD_EVENTS.contains(&name)
        || name.starts_with("of.handover_")
        || name.starts_with("of.diff_")
}

fn decode_body(headers: &HeaderMap, raw: Bytes, max_body: usize) -> std::result::Result<Vec<u8>, (StatusCode, Json<Value>)> {
    if raw.len() > max_body {
        return Err(problem(StatusCode::PAYLOAD_TOO_LARGE, "too_large", "over the body limit"));
    }
    let enc = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if enc.is_empty() || enc == "identity" {
        return Ok(raw.to_vec());
    }
    if enc == "gzip" {
        let mut dec = GzDecoder::new(Cursor::new(raw));
        let mut out = Vec::new();
        let mut limited = (&mut dec).take((max_body + 1) as u64);
        limited
            .read_to_end(&mut out)
            .map_err(|e| problem(StatusCode::BAD_REQUEST, "bad_request", format!("gzip decode failed: {e}")))?;
        if out.len() > max_body {
            return Err(problem(StatusCode::PAYLOAD_TOO_LARGE, "too_large", "decompressed body over limit"));
        }
        return Ok(out);
    }
    if enc == "zstd" {
        let mut dec = zstd::stream::read::Decoder::new(Cursor::new(raw))
            .map_err(|e| problem(StatusCode::BAD_REQUEST, "bad_request", format!("zstd init failed: {e}")))?;
        let mut out = Vec::new();
        let mut limited = (&mut dec).take((max_body + 1) as u64);
        limited
            .read_to_end(&mut out)
            .map_err(|e| problem(StatusCode::BAD_REQUEST, "bad_request", format!("zstd decode failed: {e}")))?;
        if out.len() > max_body {
            return Err(problem(StatusCode::PAYLOAD_TOO_LARGE, "too_large", "decompressed body over limit"));
        }
        return Ok(out);
    }
    Err(problem(
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "unsupported_encoding",
        format!("Content-Encoding {enc:?} not supported"),
    ))
}

/// Verify an OpenSSH `SSHSIG` signature against `pubkey` for principal `machine_id` and namespace `of-server`.
fn verify_ssh_sig(machine_id: &str, pubkey: &str, nonce: &[u8], sig_pem: &str) -> bool {
    if machine_id.is_empty()
        || machine_id.contains(|c: char| c.is_whitespace() || c == '\n' || c == '\r')
        || sig_pem.trim().is_empty()
    {
        return false;
    }
    let parts: Vec<&str> = pubkey.split_whitespace().collect();
    if parts.len() < 2 {
        return false;
    }
    let clean_pk = format!("{} {}", parts[0], parts[1]);
    if clean_pk.contains('\n') || clean_pk.contains('\r') {
        return false;
    }
    let tmp = std::env::temp_dir().join(format!("of-auth-verify-{}", Uuid::now_v7()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        if fs::DirBuilder::new().mode(0o700).create(&tmp).is_err() {
            return false;
        }
    }
    #[cfg(not(unix))]
    if fs::create_dir(&tmp).is_err() {
        return false;
    }
    let allowed = tmp.join("allowed");
    let sig_file = tmp.join("sig");
    let ok = (|| -> Result<bool> {
        fs::write(&allowed, format!("{machine_id} {clean_pk}\n"))?;
        fs::write(&sig_file, sig_pem)?;
        let mut child = Command::new("/usr/bin/ssh-keygen")
            .env("SSH_AUTH_SOCK", "")
            .env("OF_AUTOMATION", "1")
            .args(["-Y", "verify", "-f"])
            .arg(&allowed)
            .args(["-I", machine_id, "-n", AUTH_NAMESPACE, "-s"])
            .arg(&sig_file)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        if let Some(mut sin) = child.stdin.take() {
            sin.write_all(nonce)?;
        }
        Ok(child.wait()?.success())
    })()
    .unwrap_or(false);
    let _ = fs::remove_dir_all(&tmp);
    ok
}

fn auth_machine(db: &Arc<Mutex<Connection>>, headers: &HeaderMap) -> Option<MachineRow> {
    let val = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let tok = val.strip_prefix("Bearer ")?.trim();
    if tok.is_empty() {
        return None;
    }
    let tsha = sha256_hex(tok.as_bytes());
    let now = now_epoch();
    let conn = db.lock().ok()?;
    let row: Option<(String, String, String, i64, Option<String>)> = conn
        .query_row(
            "SELECT m.machine_id, m.orgs, m.raw_orgs, m.tenant, m.person
             FROM tokens t JOIN machines m ON m.machine_id = t.machine_id
             WHERE t.token_sha = ?1 AND t.expires > ?2 AND m.revoked_at IS NULL",
            params![tsha, now],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .ok()?;
    let (machine_id, orgs_s, raw_s, tenant_i, person) = row?;
    let orgs: Vec<String> = serde_json::from_str(&orgs_s).unwrap_or_default();
    let raw_orgs: Vec<String> = serde_json::from_str(&raw_s).unwrap_or_default();
    Some(MachineRow {
        machine_id,
        orgs,
        raw_orgs,
        tenant: tenant_i != 0,
        person,
    })
}

fn migrate_server_db(conn: &Connection, state_dir: &Path) -> Result<()> {
    // 1. Idempotent column migrations for legacy v1 server.db schemas.
    let msg_cols: HashSet<String> = conn
        .prepare("PRAGMA table_info(messages)")?
        .query_map([], |r| r.get::<_, String>(1))?
        .filter_map(|x| x.ok())
        .collect();
    if !msg_cols.contains("moved_from") {
        conn.execute("ALTER TABLE messages ADD COLUMN moved_from TEXT", [])?;
    }
    if !msg_cols.contains("moved_by") {
        conn.execute("ALTER TABLE messages ADD COLUMN moved_by TEXT", [])?;
    }

    // 2. Auto-seed card_seeds for legacy orgs already present in `coord` that have no seed yet.
    let existing_orgs: Vec<String> = conn
        .prepare("SELECT DISTINCT org FROM coord WHERE org IS NOT NULL AND org != ''")?
        .query_map([], |r| r.get::<_, String>(0))?
        .filter_map(|x| x.ok())
        .collect();
    if existing_orgs.is_empty() {
        return Ok(());
    }

    // Load optional legacy parent ask-refs.json ({ "PREFIX": highest_num }) as floor hints.
    let mut local_floors: HashMap<String, i64> = HashMap::new();
    if let Some(parent) = state_dir.parent() {
        let refs_path = parent.join("ask-refs.json");
        if let Ok(raw) = fs::read_to_string(&refs_path) {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) {
                for (k, v) in map {
                    if let Some(n) = v.as_i64() {
                        if !k.is_empty() && n >= 0 {
                            local_floors.insert(k, n);
                        }
                    }
                }
            }
        }
    }

    let ts = now_iso();
    for org in existing_orgs {
        let has_seed: i64 = conn
            .query_row(
                "SELECT count(*) FROM card_seeds WHERE org = ?1",
                params![org],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if has_seed > 0 {
            continue;
        }
        // Scan existing coord records for this org to find highest PREFIX-NUM refs.
        let mut by_prefix: HashMap<String, i64> = HashMap::new();
        if let Ok(mut st) = conn.prepare("SELECT record FROM coord WHERE org = ?1") {
            if let Ok(rows) = st.query_map(params![org], |r| r.get::<_, String>(0)) {
                for raw in rows.flatten() {
                    if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                        for key in ["ref", "card_ref"] {
                            if let Some(s) = v.get(key).and_then(|x| x.as_str()) {
                                if let Some((p, num_s)) = s.rsplit_once('-') {
                                    if !p.is_empty() {
                                        if let Ok(n) = num_s.parse::<i64>() {
                                            let e = by_prefix.entry(p.to_string()).or_insert(0);
                                            if n > *e {
                                                *e = n;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        // Merge matching floors from ask-refs.json and seed wildcard fallback.
        for (p, n) in &local_floors {
            let e = by_prefix.entry(p.clone()).or_insert(0);
            if *n > *e {
                *e = *n;
            }
        }
        let max_all = by_prefix.values().copied().max().unwrap_or(0);
        for (p, n) in by_prefix {
            let _ = conn.execute(
                "INSERT OR IGNORE INTO card_seeds (org, prefix, highest, at, by) VALUES (?1, ?2, ?3, ?4, 'migration')",
                params![org, p, n, ts],
            );
        }
        let _ = conn.execute(
            "INSERT OR IGNORE INTO card_seeds (org, prefix, highest, at, by) VALUES (?1, '*', ?2, ?3, 'migration')",
            params![org, max_all, ts],
        );
    }
    Ok(())
}

pub fn open_server_db(state_dir: &Path) -> Result<Connection> {
    fs::create_dir_all(state_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(state_dir, fs::Permissions::from_mode(0o700))?;
    }
    let db_path = state_dir.join("server.db");
    let conn = Connection::open(&db_path).with_context(|| format!("opening {}", db_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&db_path, fs::Permissions::from_mode(0o600));
    }
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=10000;")?;
    conn.execute_batch(DDL)?;
    migrate_server_db(&conn, state_dir)?;
    Ok(conn)
}

pub fn build_coord_router(state: Arc<CoordState>) -> Router {
    let max_body = state.cfg.max_body;
    Router::new()
        .route("/v1/health", get(handle_health))
        .route("/v1/terms", get(handle_terms))
        .route("/v1/health/checks", get(handle_health_checks))
        .route("/v1/auth/challenge", post(handle_auth_challenge))
        .route("/v1/auth/token", post(handle_auth_token))
        .route("/v1/batches", post(handle_post_batches))
        .route("/v1/receipts", get(handle_get_receipts))
        .route("/v1/coord", get(handle_get_coord))
        .route("/v1/card-refs", post(handle_post_card_refs))
        .route("/v1/presence", put(handle_put_presence).get(handle_get_presence))
        .route("/v1/messages", post(handle_post_messages).get(handle_poll_messages))
        .route("/v1/messages/queued", get(handle_queued_messages))
        .route("/v1/messages/sent", post(handle_sent_header))
        .route("/v1/messages/:msg_id/take", post(handle_take_message))
        .route("/v1/messages/:msg_id/ack", post(handle_ack_message))
        .route("/v1/invites", post(handle_post_invites))
        .route("/v1/enroll", post(handle_post_enroll))
        .route("/v1/machines/:machine_id", delete(handle_delete_machine))
        .route("/v1/metrics", get(handle_metrics))
        .layer(axum::extract::DefaultBodyLimit::max(max_body))
        .with_state(state)
}

async fn handle_health(State(st): State<Arc<CoordState>>) -> (StatusCode, Json<Value>) {
    if !st.cfg.health_detail {
        return (
            StatusCode::OK,
            Json(json!({ "ok": true, "version": SERVER_VERSION })),
        );
    }
    let db = Arc::clone(&st.db);
    let queued = tokio::task::spawn_blocking(move || -> i64 {
        let conn = db.lock().unwrap();
        conn.query_row("SELECT count(*) FROM batches WHERE state = 'queued'", [], |r| r.get(0))
            .unwrap_or(0)
    })
    .await
    .unwrap_or(0);
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "version": SERVER_VERSION,
            "engine": "of-coord-rs",
            "queued": queued,
        })),
    )
}

async fn handle_terms() -> (StatusCode, Json<Value>) {
    (
        StatusCode::OK,
        Json(json!({
            "current": "v1",
            "tiers": ["typed", "raw"],
            "required": ["typed"],
            "capabilities": ["coord", "finance_facts", "secrets", "card_refs"],
        })),
    )
}

async fn handle_health_checks(
    State(st): State<Arc<CoordState>>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    if auth_machine(&st.db, &headers).is_none() {
        return problem(StatusCode::UNAUTHORIZED, "unauthorized", "missing or expired token");
    }
    let db = Arc::clone(&st.db);
    let checks = tokio::task::spawn_blocking(move || -> Vec<Value> {
        let conn = db.lock().unwrap();
        let Ok(mut stmt) = conn.prepare("SELECT name, state, value, since, updated FROM health_checks") else {
            return vec![];
        };
        stmt.query_map([], |r| {
            Ok(json!({
                "name": r.get::<_, String>(0)?,
                "state": r.get::<_, Option<String>>(1)?,
                "value": r.get::<_, Option<f64>>(2)?,
                "since": r.get::<_, Option<String>>(3)?,
                "updated": r.get::<_, Option<String>>(4)?,
            }))
        })
        .ok()
        .map(|it| it.filter_map(|x| x.ok()).collect())
        .unwrap_or_default()
    })
    .await
    .unwrap_or_default();
    (StatusCode::OK, Json(json!({ "checks": checks })))
}

async fn handle_auth_challenge(
    State(st): State<Arc<CoordState>>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let mid = body.get("machine_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let Ok(nonce) = random_token_urlsafe() else {
        return problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", "rng failed");
    };
    let ttl = st.cfg.challenge_ttl;
    let db = Arc::clone(&st.db);
    let nonce_c = nonce.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let conn = db.lock().unwrap();
        let now = now_epoch();
        let _ = conn.execute("DELETE FROM challenges WHERE expires < ?1", params![now]);
        let _ = conn.execute(
            "INSERT INTO challenges (nonce, machine_id, expires) VALUES (?1, ?2, ?3)",
            params![nonce_c, mid, now + ttl],
        );
    })
    .await;
    (
        StatusCode::OK,
        Json(json!({ "nonce": nonce, "namespace": AUTH_NAMESPACE })),
    )
}

async fn handle_auth_token(
    State(st): State<Arc<CoordState>>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let mid = body.get("machine_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let nonce = body.get("nonce").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let sig = body.get("signature").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let ttl = st.cfg.token_ttl;
    let db = Arc::clone(&st.db);

    let res = tokio::task::spawn_blocking(move || -> Result<Option<(String, f64)>> {
        let pubkey_opt: Option<String> = {
            let conn = db.lock().unwrap();
            let now = now_epoch();
            let ch: Option<String> = conn
                .query_row(
                    "SELECT machine_id FROM challenges WHERE nonce = ?1 AND expires > ?2",
                    params![nonce, now],
                    |r| r.get(0),
                )
                .optional()?;
            let _ = conn.execute("DELETE FROM challenges WHERE nonce = ?1", params![nonce]);
            if ch.as_deref() != Some(mid.as_str()) {
                return Ok(None);
            }
            conn.query_row(
                "SELECT pubkey FROM machines WHERE machine_id = ?1 AND revoked_at IS NULL",
                params![mid],
                |r| r.get(0),
            )
            .optional()?
        };
        let Some(pubkey) = pubkey_opt else {
            return Ok(None);
        };
        if !verify_ssh_sig(&mid, &pubkey, nonce.as_bytes(), &sig) {
            return Ok(None);
        }
        let token = random_token_urlsafe()?;
        let expires = now_epoch() + ttl;
        let tsha = sha256_hex(token.as_bytes());
        let conn = db.lock().unwrap();
        let _ = conn.execute("DELETE FROM tokens WHERE expires < ?1", params![now_epoch()]);
        conn.execute(
            "INSERT INTO tokens (token_sha, machine_id, expires) VALUES (?1, ?2, ?3)",
            params![tsha, mid, expires],
        )?;
        Ok(Some((token, expires)))
    })
    .await;

    match res {
        Ok(Ok(Some((token, expires)))) => (StatusCode::OK, Json(json!({ "token": token, "expires": expires }))),
        Ok(Ok(None)) => problem(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "unknown machine, bad challenge or bad signature",
        ),
        _ => problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", "auth verification error"),
    }
}

async fn handle_post_batches(
    State(st): State<Arc<CoordState>>,
    headers: HeaderMap,
    raw: Bytes,
) -> (StatusCode, Json<Value>) {
    let Some(m) = auth_machine(&st.db, &headers) else {
        return problem(StatusCode::UNAUTHORIZED, "unauthorized", "missing or expired token");
    };
    let bytes = match decode_body(&headers, raw, st.cfg.max_body) {
        Ok(b) => b,
        Err(e) => return e,
    };
    let body_sha = sha256_hex(&bytes);
    let batch: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => return problem(StatusCode::BAD_REQUEST, "bad_request", "body is not JSON"),
    };
    let batch_id = match batch.get("batch_id").and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => return problem(StatusCode::BAD_REQUEST, "bad_request", "batch_id and records are required"),
    };
    let Some(records) = batch.get("records").and_then(|v| v.as_array()).cloned() else {
        return problem(StatusCode::BAD_REQUEST, "bad_request", "batch_id and records are required");
    };
    if let Some(req_mid) = batch.get("machine_id").and_then(|v| v.as_str()) {
        if req_mid != m.machine_id {
            return problem(StatusCode::FORBIDDEN, "forbidden", "machine_id does not match the token");
        }
    }
    let schema = batch.get("schema").and_then(|v| v.as_i64()).unwrap_or(1);
    if schema != 1 {
        return problem(StatusCode::BAD_REQUEST, "schema", format!("schema {schema} not supported"));
    }

    let db = Arc::clone(&st.db);
    let served = st.served.clone();
    let coord_notify = Arc::clone(&st.coord_notify);
    let res = tokio::task::spawn_blocking(move || -> std::result::Result<(StatusCode, Value, bool), String> {
        let mut conn = db.lock().unwrap();
        // Idempotent retry check
        if let Some((old_sha, state, accepted, rej_s, by_org_s, dups)) = conn
            .query_row(
                "SELECT body_sha, state, accepted, rejected, by_org, duplicates FROM batches WHERE batch_id = ?1",
                params![batch_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| e.to_string())?
        {
            if old_sha != body_sha {
                return Ok((
                    StatusCode::CONFLICT,
                    json!({ "type": "conflict", "status": 409, "title": "batch_id reused with different body" }),
                    false,
                ));
            }
            return Ok((
                StatusCode::ACCEPTED,
                json!({
                    "batch_id": batch_id,
                    "state": state,
                    "accepted": accepted,
                    "duplicates": dups,
                    "rejected": serde_json::from_str::<Value>(&rej_s).unwrap_or_else(|_| json!([])),
                    "by_org": serde_json::from_str::<Value>(&by_org_s).unwrap_or_else(|_| json!({})),
                }),
                false,
            ));
        }

        let joined: HashSet<String> = m.orgs.iter().cloned().collect();
        let joined_raw: HashSet<String> = m.raw_orgs.iter().cloned().collect();
        let mut accepted = 0i64;
        let mut duplicates = 0i64;
        let mut rejected: Vec<Value> = Vec::new();
        let mut by_org: HashMap<String, i64> = HashMap::new();
        let mut coord_added = false;
        let now = now_epoch();
        let now_s = now_iso();

        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(|e| e.to_string())?;
        for (idx, rec) in records.iter().enumerate() {
            let rtype = rec.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let Some(data) = rec.get("data").and_then(|v| v.as_object()) else {
                rejected.push(json!({ "index": idx, "reason": "record must be {type, data}" }));
                continue;
            };
            let org = data
                .get("org_id")
                .or_else(|| data.get("org"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if let Some(ref srv) = served {
                if !srv.contains(org) {
                    rejected.push(json!({ "index": idx, "reason": format!("organization {} not served here", if org.is_empty() { "missing" } else { org }) }));
                    continue;
                }
            }
            if !m.tenant && !org.is_empty() && !joined.contains(org) {
                rejected.push(json!({ "index": idx, "reason": format!("organization {org} not joined by this machine") }));
                continue;
            }
            if rtype == "event" {
                let ev_name = data.get("name").and_then(|v| v.as_str()).unwrap_or("");
                if SERVER_ONLY_EVENTS.contains(&ev_name) {
                    rejected.push(json!({ "index": idx, "reason": "server-only event rejected in batch" }));
                    continue;
                }
                let ev_id = data.get("event_id").and_then(|v| v.as_str()).unwrap_or("");
                let rec_str = data.get("record").and_then(|v| v.as_str()).unwrap_or("");
                if ev_id.is_empty() || ev_name.is_empty() || rec_str.is_empty() {
                    rejected.push(json!({ "index": idx, "reason": "missing event_id, name, or record" }));
                    continue;
                }
                let mut h = Sha256::new();
                h.update(format!("event\x1f{org}\x1f{ev_id}").as_bytes());
                let key = &h.finalize()[..16];
                let inserted = tx
                    .execute("INSERT OR IGNORE INTO seen (k) VALUES (?1)", params![key])
                    .map_err(|e| e.to_string())?;
                if inserted == 0 {
                    duplicates += 1;
                    continue;
                }
                let ts = data.get("ts").and_then(|v| v.as_str()).unwrap_or("");
                let host_id = data.get("host_id").and_then(|v| v.as_str()).unwrap_or(&m.machine_id);
                // Persist every accepted event record durably before issuing a committed receipt.
                tx.execute(
                    "INSERT INTO records (batch_id, record_type, record_id, org, host_id, ts, body, added)
                     VALUES (?1, 'event', ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![batch_id, ev_id, org, host_id, ts, rec_str, now],
                )
                .map_err(|e| e.to_string())?;
                accepted += 1;
                *by_org.entry(org.to_string()).or_insert(0) += 1;

                if is_shared_coord_event(ev_name) {
                    let is_shape = serde_json::from_str::<Value>(rec_str)
                        .ok()
                        .and_then(|v| v.get("of.shape").and_then(|s| s.as_bool()))
                        .unwrap_or(false);
                    if !is_shape {
                        let c_ins = tx
                            .execute(
                                "INSERT OR IGNORE INTO coord (org, event_id, name, ts, host_id, record, added)
                                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                                params![org, ev_id, ev_name, ts, host_id, rec_str, now],
                            )
                            .map_err(|e| e.to_string())?;
                        if c_ins > 0 {
                            coord_added = true;
                        }
                    }
                }
            } else if matches!(rtype, "transcript_record" | "blob" | "hook_record" | "runtime_record") {
                let is_raw_record = matches!(rtype, "transcript_record" | "blob");
                let raw_consented = m.tenant || (!org.is_empty() && joined_raw.contains(org));
                if is_raw_record && !raw_consented {
                    rejected.push(json!({
                        "index": idx,
                        "reason": format!(
                            "raw tier not consented for organization {}",
                            if org.is_empty() { "missing" } else { org }
                        )
                    }));
                    continue;
                }
                let mut clean_data = data.clone();
                if !raw_consented && clean_data.contains_key("raw") {
                    clean_data.insert("raw".into(), Value::String(String::new()));
                }
                let rec_id = clean_data
                    .get("record_id")
                    .or_else(|| clean_data.get("id"))
                    .or_else(|| clean_data.get("event_id"))
                    .or_else(|| clean_data.get("blob_id"))
                    .or_else(|| clean_data.get("sha256"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let ts = clean_data
                    .get("ts")
                    .or_else(|| clean_data.get("received_at"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let host_id = clean_data
                    .get("host_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&m.machine_id);
                let body_str = serde_json::to_string(&clean_data).map_err(|e| e.to_string())?;
                let mut h = Sha256::new();
                h.update(format!("{rtype}\x1f{org}\x1f{rec_id}\x1f").as_bytes());
                if rec_id.is_empty() {
                    h.update(body_str.as_bytes());
                }
                let key = &h.finalize()[..16];
                let inserted = tx
                    .execute("INSERT OR IGNORE INTO seen (k) VALUES (?1)", params![key])
                    .map_err(|e| e.to_string())?;
                if inserted == 0 {
                    duplicates += 1;
                    continue;
                }
                tx.execute(
                    "INSERT INTO records (batch_id, record_type, record_id, org, host_id, ts, body, added)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![batch_id, rtype, rec_id, org, host_id, ts, body_str, now],
                )
                .map_err(|e| e.to_string())?;
                accepted += 1;
                *by_org.entry(org.to_string()).or_insert(0) += 1;
            } else {
                rejected.push(json!({ "index": idx, "reason": format!("unknown record type {rtype:?}") }));
            }
        }
        let rej_json = serde_json::to_string(&rejected).unwrap_or_else(|_| "[]".into());
        let by_org_json = serde_json::to_string(&by_org).unwrap_or_else(|_| "{}".into());
        let mut tiers_by_org = serde_json::Map::new();
        for o in by_org.keys() {
            let t = if m.tenant || joined_raw.contains(o) {
                json!(["typed", "raw"])
            } else {
                json!(["typed"])
            };
            tiers_by_org.insert(o.clone(), t);
        }
        let tiers_json = serde_json::to_string(&Value::Object(tiers_by_org)).unwrap_or_else(|_| "{}".into());
        tx.execute(
            "INSERT INTO batches (batch_id, machine_id, body_sha, state, accepted, rejected, by_org,
              created_at, committed_at, attempts, tiers, duplicates)
             VALUES (?1, ?2, ?3, 'committed', ?4, ?5, ?6, ?7, ?7, 1, ?8, ?9)",
            params![batch_id, m.machine_id, body_sha, accepted, rej_json, by_org_json, now_s, tiers_json, duplicates],
        )
        .map_err(|e| e.to_string())?;
        // Opportunistic prune of coord older than retention
        let _ = tx.execute("DELETE FROM coord WHERE added < ?1", params![now - COORD_RETENTION_S]);
        tx.commit().map_err(|e| e.to_string())?;

        Ok((
            StatusCode::ACCEPTED,
            json!({
                "batch_id": batch_id,
                "state": "committed",
                "accepted": accepted,
                "duplicates": duplicates,
                "rejected": rejected,
                "by_org": by_org,
            }),
            coord_added,
        ))
    })
    .await;

    match res {
        Ok(Ok((code, body, wake))) => {
            if wake {
                coord_notify.notify_waiters();
            }
            (code, Json(body))
        }
        Ok(Err(e)) => problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", e),
        Err(e) => problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

#[derive(Deserialize)]
struct AfterQuery {
    #[serde(default)]
    after: i64,
}

async fn handle_get_receipts(
    State(st): State<Arc<CoordState>>,
    headers: HeaderMap,
    Query(q): Query<AfterQuery>,
) -> (StatusCode, Json<Value>) {
    let Some(m) = auth_machine(&st.db, &headers) else {
        return problem(StatusCode::UNAUTHORIZED, "unauthorized", "missing or expired token");
    };
    let db = Arc::clone(&st.db);
    let after = q.after;
    let out = tokio::task::spawn_blocking(move || -> Vec<Value> {
        let conn = db.lock().unwrap();
        let Ok(mut stmt) = conn.prepare(
            "SELECT seq, batch_id, state, accepted, rejected, by_org, created_at, committed_at, tiers
             FROM batches WHERE machine_id = ?1 AND seq > ?2 ORDER BY seq LIMIT 1000",
        ) else {
            return vec![];
        };
        stmt.query_map(params![m.machine_id, after], |r| {
            let rej_s: String = r.get(4)?;
            let rej_len = serde_json::from_str::<Vec<Value>>(&rej_s).map(|v| v.len()).unwrap_or(0);
            let by_org_s: String = r.get(5)?;
            let tiers_s: Option<String> = r.get(8)?;
            Ok(json!({
                "seq": r.get::<_, i64>(0)?,
                "batch_id": r.get::<_, String>(1)?,
                "state": r.get::<_, String>(2)?,
                "accepted": r.get::<_, i64>(3)?,
                "rejected": rej_len,
                "by_org": serde_json::from_str::<Value>(&by_org_s).unwrap_or_else(|_| json!({})),
                "created_at": r.get::<_, Option<String>>(6)?,
                "committed_at": r.get::<_, Option<String>>(7)?,
                "tiers": serde_json::from_str::<Value>(tiers_s.as_deref().unwrap_or("{}")).unwrap_or_else(|_| json!({})),
            }))
        })
        .ok()
        .map(|it| it.filter_map(|x| x.ok()).collect())
        .unwrap_or_default()
    })
    .await
    .unwrap_or_default();
    (StatusCode::OK, Json(json!({ "receipts": out })))
}

#[derive(Deserialize)]
struct CoordQuery {
    #[serde(default)]
    org: String,
    #[serde(default)]
    after: i64,
    #[serde(default)]
    wait: f64,
}

async fn handle_get_coord(
    State(st): State<Arc<CoordState>>,
    headers: HeaderMap,
    Query(q): Query<CoordQuery>,
) -> (StatusCode, Json<Value>) {
    let Some(m) = auth_machine(&st.db, &headers) else {
        return problem(StatusCode::UNAUTHORIZED, "unauthorized", "missing or expired token");
    };
    if q.org.is_empty() {
        return problem(StatusCode::BAD_REQUEST, "bad_request", "org is required");
    }
    if !m.tenant && !m.orgs.iter().any(|o| o == &q.org) {
        return problem(
            StatusCode::FORBIDDEN,
            "forbidden",
            format!("organization {} not joined by this machine", q.org),
        );
    }
    let after = q.after.max(0);
    let wait = if q.wait.is_finite() { q.wait.clamp(0.0, MAX_WAIT_S) } else { 0.0 };
    let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(wait);

    loop {
        let notified = st.coord_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let db = Arc::clone(&st.db);
        let org = q.org.clone();
        let (events, next_seq, last_seq) = tokio::task::spawn_blocking(move || -> (Vec<Value>, i64, i64) {
            let conn = db.lock().unwrap();
            let last: i64 = conn
                .query_row("SELECT COALESCE(max(seq), 0) FROM coord WHERE org = ?1", params![org], |r| r.get(0))
                .unwrap_or(0);
            let Ok(mut stmt) = conn.prepare(
                "SELECT seq, event_id, name, ts, host_id, record FROM coord
                 WHERE org = ?1 AND seq > ?2 ORDER BY seq LIMIT 500",
            ) else {
                return (vec![], after, last);
            };
            let rows: Vec<Value> = stmt
                .query_map(params![org, after], |r| {
                    let rec_s: String = r.get(5)?;
                    Ok(json!({
                        "seq": r.get::<_, i64>(0)?,
                        "event_id": r.get::<_, String>(1)?,
                        "name": r.get::<_, Option<String>>(2)?,
                        "ts": r.get::<_, Option<String>>(3)?,
                        "host_id": r.get::<_, Option<String>>(4)?,
                        "record": serde_json::from_str::<Value>(&rec_s).unwrap_or_else(|_| json!({})),
                    }))
                })
                .ok()
                .map(|it| it.filter_map(|x| x.ok()).collect())
                .unwrap_or_default();
            let next = rows
                .last()
                .and_then(|v| v.get("seq").and_then(|s| s.as_i64()))
                .unwrap_or(after);
            (rows, next, last)
        })
        .await
        .unwrap_or((vec![], after, 0));

        if !events.is_empty() || after > last_seq || tokio::time::Instant::now() >= deadline {
            return (
                StatusCode::OK,
                Json(json!({ "events": events, "next": next_seq, "last": last_seq })),
            );
        }
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return (
                StatusCode::OK,
                Json(json!({ "events": events, "next": next_seq, "last": last_seq })),
            );
        }
        let _ = tokio::time::timeout(rem, notified).await;
    }
}

async fn handle_post_card_refs(
    State(st): State<Arc<CoordState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let Some(m) = auth_machine(&st.db, &headers) else {
        return problem(StatusCode::UNAUTHORIZED, "unauthorized", "missing or expired token");
    };
    let org = body.get("org").and_then(|v| v.as_str()).unwrap_or("");
    let prefix = body.get("prefix").and_then(|v| v.as_str()).unwrap_or("");
    let eid = body.get("event_id").and_then(|v| v.as_str()).unwrap_or("");
    let floor = body.get("floor").and_then(|v| v.as_i64()).unwrap_or(0);
    if !valid_org_name(org) || !valid_card_prefix(prefix) || !valid_card_event(eid) || !(0..=CARD_FLOOR_MAX).contains(&floor) {
        return problem(StatusCode::BAD_REQUEST, "bad_request", "invalid org, prefix, event_id, or floor");
    }
    if !m.tenant && !m.orgs.iter().any(|o| o == org) {
        return problem(StatusCode::FORBIDDEN, "forbidden", "organization not joined by this machine");
    }
    let db = Arc::clone(&st.db);
    let org_s = org.to_string();
    let pre_s = prefix.to_string();
    let eid_s = eid.to_string();
    let mid = m.machine_id.clone();

    let res = tokio::task::spawn_blocking(move || -> (StatusCode, Value) {
        let mut conn = db.lock().unwrap();
        let Ok(tx) = conn.transaction_with_behavior(TransactionBehavior::Immediate) else {
            return (StatusCode::INTERNAL_SERVER_ERROR, json!({ "type": "internal", "status": 500, "title": "tx failed" }));
        };
        if let Ok(Some((h_org, h_pre, h_num))) = tx
            .query_row(
                "SELECT org, prefix, number FROM card_refs WHERE event_id = ?1",
                params![eid_s],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)),
            )
            .optional()
        {
            if h_org != org_s || h_pre != pre_s {
                return (
                    StatusCode::CONFLICT,
                    json!({ "type": "conflict", "status": 409, "title": "event_id already has a card id under another org/prefix" }),
                );
            }
            return (StatusCode::OK, json!({ "ref": format!("{pre_s}-{h_num}"), "already": true }));
        }
        let known: Vec<i64> = tx
            .prepare("SELECT highest FROM card_seeds WHERE org = ?1 AND prefix IN (?2, '*') AND highest IS NOT NULL")
            .ok()
            .and_then(|mut s| {
                s.query_map(params![org_s, pre_s], |r| r.get::<_, i64>(0))
                    .ok()
                    .map(|it| it.filter_map(|x| x.ok()).collect())
            })
            .unwrap_or_default();
        if known.is_empty() {
            return (
                StatusCode::CONFLICT,
                json!({ "type": "not_seeded", "status": 409, "title": format!("card ids for {org_s} {pre_s} are not seeded on this server") }),
            );
        }
        let top: i64 = tx
            .query_row(
                "SELECT COALESCE(max(number), 0) FROM card_refs WHERE org = ?1 AND prefix = ?2",
                params![org_s, pre_s],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let max_seed = known.into_iter().max().unwrap_or(0);
        let number = top.max(floor).max(max_seed) + 1;
        if let Err(e) = tx.execute(
            "INSERT INTO card_refs (event_id, org, prefix, number, machine_id, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![eid_s, org_s, pre_s, number, mid, now_iso()],
        ) {
            return (StatusCode::INTERNAL_SERVER_ERROR, json!({ "type": "internal", "status": 500, "title": e.to_string() }));
        }
        let _ = tx.commit();
        (StatusCode::OK, json!({ "ref": format!("{pre_s}-{number}") }))
    })
    .await
    .unwrap_or((StatusCode::INTERNAL_SERVER_ERROR, json!({ "type": "internal", "status": 500, "title": "join error" })));
    (res.0, Json(res.1))
}

async fn handle_put_presence(
    State(st): State<Arc<CoordState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let Some(m) = auth_machine(&st.db, &headers) else {
        return problem(StatusCode::UNAUTHORIZED, "unauthorized", "missing or expired token");
    };
    let Some(holders) = body.get("holders").and_then(|v| v.as_array()).cloned() else {
        return problem(StatusCode::BAD_REQUEST, "bad_request", "holders must be a list");
    };
    let merge = body.get("merge").and_then(|v| v.as_bool()).unwrap_or(false);
    let served = st.served.clone();
    let db = Arc::clone(&st.db);
    let msg_notify = Arc::clone(&st.msg_notify);

    let res = tokio::task::spawn_blocking(move || -> std::result::Result<Value, (StatusCode, Json<Value>)> {
        let joined: HashSet<String> = m.orgs.iter().cloned().collect();
        let now = now_epoch();
        let mut rows: Vec<(String, String, String, String, String, String, String, f64, Vec<String>)> = Vec::new();
        for h in &holders {
            let org = h.get("org").and_then(|v| v.as_str()).unwrap_or("");
            let pos = h.get("position").and_then(|v| v.as_str()).unwrap_or("");
            if org.is_empty() || pos.is_empty() {
                return Err(problem(StatusCode::BAD_REQUEST, "bad_request", "each holder needs org and position"));
            }
            let org_known = served.as_ref().map(|s| s.contains(org)).unwrap_or(true);
            if !m.tenant && !joined.contains(org) && org_known {
                return Err(problem(
                    StatusCode::FORBIDDEN,
                    "forbidden",
                    format!("organization {org} not joined by this machine"),
                ));
            }
            let kind = h.get("kind").and_then(|v| v.as_str()).unwrap_or("agent");
            if !matches!(kind, "agent" | "human") {
                return Err(problem(StatusCode::BAD_REQUEST, "bad_request", "kind must be agent or human"));
            }
            let aliases: Vec<String> = h
                .get("aliases")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default();
            rows.push((
                m.machine_id.clone(),
                org.to_string(),
                pos.to_string(),
                h.get("session_id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                h.get("state").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                h.get("pane").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                kind.to_string(),
                now,
                aliases,
            ));
        }

        let mut conn = db.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?;
        if !merge {
            let _ = tx.execute("DELETE FROM presence WHERE machine_id = ?1", params![m.machine_id]);
        }
        let live_cutoff = now - PRESENCE_TTL_S;
        for r in &rows {
            if merge && r.3.is_empty() {
                let exists: bool = tx
                    .query_row(
                        "SELECT 1 FROM presence WHERE machine_id = ?1 AND org = ?2 AND position = ?3 AND updated > ?4",
                        params![r.0, r.1, r.2, live_cutoff],
                        |_| Ok(true),
                    )
                    .optional()
                    .unwrap_or(None)
                    .unwrap_or(false);
                if exists {
                    continue;
                }
            }
            let _ = tx.execute(
                "INSERT OR REPLACE INTO presence VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                params![r.0, r.1, r.2, r.3, r.4, r.5, r.6, r.7],
            );
            let _ = tx.execute("INSERT OR REPLACE INTO presented VALUES (?1,?2,?3)", params![r.1, r.2, r.7]);
            let _ = tx.execute("DELETE FROM position_aliases WHERE org = ?1 AND alias = ?2", params![r.1, r.2]);
        }

        // Update position aliases safely
        for r in &rows {
            if !r.8.is_empty() && (m.tenant || joined.contains(&r.1)) {
                for alias in &r.8 {
                    if !valid_pos_name(alias) || alias == &r.2 {
                        continue;
                    }
                    let is_pres: bool = tx
                        .query_row(
                            "SELECT 1 FROM presented WHERE org = ?1 AND position = ?2 AND last_seen > ?3",
                            params![r.1, alias, now - ALIAS_QUIET_S],
                            |_| Ok(true),
                        )
                        .optional()
                        .unwrap_or(None)
                        .unwrap_or(false);
                    if is_pres {
                        continue;
                    }
                    let _ = tx.execute(
                        "INSERT OR REPLACE INTO position_aliases VALUES (?1,?2,?3,?4,?5)",
                        params![r.1, alias, r.2, m.machine_id, now],
                    );
                    let _ = tx.execute(
                        "UPDATE messages SET to_position = ?1, reason = COALESCE(reason, ?2)
                         WHERE to_org = ?3 AND to_position = ?4 AND state = 'queued'",
                        params![r.2, format!("sent to {alias}, an alias of {}", r.2), r.1, alias],
                    );
                }
            }
        }
        tx.commit().map_err(|e| problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?;

        // Build queued & unsent maps
        let mut queued_map = serde_json::Map::new();
        let mut unsent_map = serde_json::Map::new();
        let mut seen_keys = HashSet::new();
        for r in &rows {
            let key = format!("{}:{}", r.1, r.2);
            if !seen_keys.insert(key.clone()) {
                continue;
            }
            if let Ok((n, oldest)) = conn.query_row(
                "SELECT count(*), min(created_at) FROM messages
                 WHERE to_org = ?1 AND to_position = ?2 AND state IN ('queued','leased')",
                params![r.1, r.2],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
            ) {
                if n > 0 {
                    queued_map.insert(key.clone(), json!({ "n": n, "oldest": oldest }));
                }
            }
            if let Ok(un_n) = conn.query_row(
                "SELECT count(*) FROM messages
                 WHERE from_org = ?1 AND from_position = ?2 AND state IN ('queued','leased')
                   AND COALESCE(priority,'normal') != 'fyi'",
                params![r.1, r.2],
                |row| row.get::<_, i64>(0),
            ) {
                if un_n > 0 {
                    let mut items = Vec::new();
                    if let Ok(mut stmt) = conn.prepare(
                        "SELECT msg_id, to_org, to_position, created_at, priority, state, reason, lease_until
                         FROM messages
                         WHERE from_org = ?1 AND from_position = ?2 AND state IN ('queued','leased')
                           AND COALESCE(priority,'normal') != 'fyi'
                         ORDER BY seq LIMIT ?3",
                    ) {
                        if let Ok(iter) = stmt.query_map(params![r.1, r.2, UNSENT_ITEMS], |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                                row.get::<_, Option<String>>(3)?,
                                row.get::<_, Option<String>>(4)?,
                                row.get::<_, String>(5)?,
                                row.get::<_, Option<String>>(6)?,
                                row.get::<_, Option<f64>>(7)?,
                            ))
                        }) {
                            for item in iter.flatten() {
                                let present: bool = conn
                                    .query_row(
                                        "SELECT 1 FROM presence WHERE org = ?1 AND position = ?2 AND updated > ?3",
                                        params![item.1, item.2, now - PRESENCE_TTL_S],
                                        |_| Ok(true),
                                    )
                                    .optional()
                                    .unwrap_or(None)
                                    .unwrap_or(false);
                                let next_at = if item.5 == "queued" {
                                    item.7.filter(|t| *t > now).map(iso_from_epoch)
                                } else {
                                    None
                                };
                                items.push(json!({
                                    "msg_id": item.0,
                                    "to": format!("{}:{}", item.1, item.2),
                                    "created_at": item.3,
                                    "priority": item.4.unwrap_or_else(|| "normal".into()),
                                    "state": item.5,
                                    "reason": item.6.unwrap_or_default(),
                                    "next_at": next_at,
                                    "present": present,
                                }));
                            }
                        }
                    }
                    unsent_map.insert(key, json!({ "n": un_n, "items": items }));
                }
            }
        }
        Ok(json!({
            "holders": rows.len(),
            "ttl": PRESENCE_TTL_S as i64,
            "queued": Value::Object(queued_map),
            "unsent": Value::Object(unsent_map),
        }))
    })
    .await;

    match res {
        Ok(Ok(val)) => {
            msg_notify.notify_waiters();
            (StatusCode::OK, Json(val))
        }
        Ok(Err(e)) => e,
        Err(e) => problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

#[derive(Deserialize)]
struct OrgQuery {
    #[serde(default)]
    org: String,
}

async fn handle_get_presence(
    State(st): State<Arc<CoordState>>,
    headers: HeaderMap,
    Query(q): Query<OrgQuery>,
) -> (StatusCode, Json<Value>) {
    let Some(m) = auth_machine(&st.db, &headers) else {
        return problem(StatusCode::UNAUTHORIZED, "unauthorized", "missing or expired token");
    };
    if q.org.is_empty() {
        return problem(StatusCode::BAD_REQUEST, "bad_request", "org is required");
    }
    if !m.tenant && !m.orgs.iter().any(|o| o == &q.org) {
        return problem(
            StatusCode::FORBIDDEN,
            "forbidden",
            format!("organization {} not joined by this machine", q.org),
        );
    }
    let db = Arc::clone(&st.db);
    let org = q.org;
    let holders = tokio::task::spawn_blocking(move || -> Vec<Value> {
        let conn = db.lock().unwrap();
        let now = now_epoch();
        let Ok(mut stmt) = conn.prepare(
            "SELECT p.machine_id, p.org, p.position, p.session_id, p.state, p.pane, p.kind, p.updated, m.person
             FROM presence p JOIN machines m ON m.machine_id = p.machine_id
             WHERE p.org = ?1 AND p.updated > ?2 AND m.revoked_at IS NULL ORDER BY p.position",
        ) else {
            return vec![];
        };
        stmt.query_map(params![org, now - PRESENCE_TTL_S], |r| {
            let upd: f64 = r.get(7)?;
            Ok(json!({
                "machine_id": r.get::<_, String>(0)?,
                "org": r.get::<_, String>(1)?,
                "position": r.get::<_, String>(2)?,
                "session_id": r.get::<_, String>(3)?,
                "state": r.get::<_, String>(4)?,
                "pane": r.get::<_, String>(5)?,
                "kind": r.get::<_, String>(6)?,
                "age_s": ((now - upd) * 10.0).round() / 10.0,
                "person": r.get::<_, Option<String>>(8)?,
            }))
        })
        .ok()
        .map(|it| it.filter_map(|x| x.ok()).collect())
        .unwrap_or_default()
    })
    .await
    .unwrap_or_default();
    (StatusCode::OK, Json(json!({ "holders": holders })))
}

fn verify_cross_org_grant(
    cfg: &CoordConfig,
    to_org: &str,
    from_org: &str,
    from_pos: &str,
    to_pos: &str,
    grant_id: &str,
) -> Option<(String, String)> {
    let org_cfg = cfg.orgs.as_ref()?.get(to_org)?;
    let grants_path = org_cfg
        .get("grants_file")
        .or_else(|| org_cfg.get("grants"))
        .and_then(|v| v.as_str())
        .map(expand_home)?;
    let owner_key = org_cfg
        .get("owner_key")
        .or_else(|| org_cfg.get("grant_pubkey"))
        .and_then(|v| v.as_str())?;
    let raw = fs::read_to_string(&grants_path).ok()?;
    let yv: serde_yaml::Value = serde_yaml::from_str(&raw).ok()?;
    let jv: Value = serde_json::to_value(yv).ok()?;
    let grants = jv.get("grants").and_then(|v| v.as_array())?;
    for g in grants {
        if g.get("id").and_then(|v| v.as_str()) != Some(grant_id) {
            continue;
        }
        if g.get("effect").and_then(|v| v.as_str()).unwrap_or("allow") == "deny" {
            return None;
        }
        if !of_lua_core::grants::is_grant_currently_active(g, Utc::now()).unwrap_or(false) {
            return None;
        }
        if !of_lua_core::grants::verify_grant_signature(g, &[owner_key.to_string()]).unwrap_or(false) {
            return None;
        }
        let scope = g.get("scope")?;
        let org_ok = scope
            .get("from_org")
            .and_then(|v| v.as_str())
            .map(|s| s == from_org || s == "*")
            .unwrap_or(false);
        let from_ok = scope
            .get("from_positions")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().any(|x| x.as_str() == Some(from_pos) || x.as_str() == Some("*")))
            .unwrap_or(false);
        let to_ok = scope
            .get("to_positions")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().any(|x| x.as_str() == Some(to_pos) || x.as_str() == Some("*")))
            .unwrap_or(false);
        if org_ok && from_ok && to_ok {
            return Some(("grant".to_string(), format!("verified grant {grant_id}")));
        }
    }
    None
}

async fn handle_post_messages(
    State(st): State<Arc<CoordState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let Some(m) = auth_machine(&st.db, &headers) else {
        return problem(StatusCode::UNAUTHORIZED, "unauthorized", "missing or expired token");
    };
    let msg_id = match body.get("msg_id").and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => return problem(StatusCode::BAD_REQUEST, "bad_request", "msg_id and text are required"),
    };
    let Some(text) = body.get("text").and_then(|v| v.as_str()).map(String::from) else {
        return problem(StatusCode::BAD_REQUEST, "bad_request", "msg_id and text are required");
    };
    if text.len() > MAX_TEXT_BYTES {
        return problem(StatusCode::PAYLOAD_TOO_LARGE, "too_large", "text over 64 KiB");
    }
    let (to_org, raw_to_pos) = match parse_address(body.get("to").and_then(|v| v.as_str()).unwrap_or("")) {
        Ok(x) => x,
        Err(e) => return e,
    };
    let (from_org, from_pos) = match parse_address(body.get("from").and_then(|v| v.as_str()).unwrap_or("")) {
        Ok(x) => x,
        Err(e) => return e,
    };
    let priority = body.get("priority").and_then(|v| v.as_str()).unwrap_or("normal").to_string();
    if !matches!(priority.as_str(), "normal" | "urgent" | "fyi") {
        return problem(StatusCode::BAD_REQUEST, "bad_request", "priority must be normal, urgent, or fyi");
    }
    if !valid_pos_name(&raw_to_pos) {
        return problem(StatusCode::BAD_REQUEST, "bad_position", "invalid recipient position name");
    }
    let body_sha = sha256_hex(serde_json::to_string(&body).unwrap_or_default().as_bytes());
    let reply_to = body.get("reply_to").and_then(|v| v.as_str()).map(String::from);
    let grant_id = body.get("grant_id").and_then(|v| v.as_str()).map(String::from);
    let served = st.served.clone();
    let cfg_c = st.cfg.clone();
    let db = Arc::clone(&st.db);
    let msg_notify = Arc::clone(&st.msg_notify);

    let res = tokio::task::spawn_blocking(move || -> std::result::Result<(StatusCode, Value, bool), (StatusCode, Json<Value>)> {
        let conn = db.lock().unwrap();
        if let Ok(Some((old_sha, state, auth, o_to_org, o_to_pos))) = conn
            .query_row(
                "SELECT body_sha, state, authority, to_org, to_position FROM messages WHERE msg_id = ?1",
                params![msg_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                },
            )
            .optional()
        {
            if old_sha != body_sha {
                return Err(problem(StatusCode::CONFLICT, "conflict", "msg_id reused with a different body"));
            }
            return Ok((
                StatusCode::ACCEPTED,
                json!({ "msg_id": msg_id, "state": state, "authority": auth, "to": format!("{o_to_org}:{o_to_pos}") }),
                false,
            ));
        }
        if let Some(ref srv) = served {
            if !srv.contains(&to_org) {
                return Err(problem(
                    StatusCode::NOT_FOUND,
                    "unknown_org",
                    format!("organization {to_org} is not served here"),
                ));
            }
        }
        let joined: HashSet<String> = m.orgs.iter().cloned().collect();
        if !m.tenant && !joined.contains(&from_org) {
            return Err(problem(
                StatusCode::FORBIDDEN,
                "forbidden",
                format!("organization {from_org} not joined by this machine"),
            ));
        }
        // Resolve alias if not recently presented directly
        let now = now_epoch();
        let to_pos = {
            let is_pres: bool = conn
                .query_row(
                    "SELECT 1 FROM presented WHERE org = ?1 AND position = ?2 AND last_seen > ?3",
                    params![to_org, raw_to_pos, now - ALIAS_QUIET_S],
                    |_| Ok(true),
                )
                .optional()
                .unwrap_or(None)
                .unwrap_or(false);
            if is_pres {
                raw_to_pos
            } else {
                conn.query_row(
                    "SELECT position FROM position_aliases WHERE org = ?1 AND alias = ?2 AND updated > ?3",
                    params![to_org, raw_to_pos, now - ALIAS_TTL_S],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .unwrap_or(None)
                .unwrap_or(raw_to_pos)
            }
        };

        let (authority, authority_reason, conn) = if from_org != to_org {
            // 1. Valid reply_to: allow reply back ONLY between the exact two positions of the prior message.
            let valid_reply = if let Some(ref rt_id) = reply_to {
                conn.query_row(
                    "SELECT 1 FROM messages
                     WHERE msg_id = ?1 AND from_org = ?2 AND to_org = ?3
                       AND to_position = ?4 AND from_position = ?5",
                    params![rt_id, to_org, from_org, from_pos, to_pos],
                    |_| Ok(true),
                )
                .optional()
                .unwrap_or(None)
                .unwrap_or(false)
            } else {
                false
            };

            if valid_reply {
                ("reply".to_string(), "authorized by reply_to".to_string(), conn)
            } else {
                // 2. Verified grant: run ssh-keygen outside db.lock() so other requests never stall.
                drop(conn);
                let verified_grant: Option<(String, String)> = if let Some(ref gid) = grant_id {
                    verify_cross_org_grant(&cfg_c, &to_org, &from_org, &from_pos, &to_pos, gid)
                } else {
                    None
                };
                let Some((auth, reason)) = verified_grant else {
                    return Err(problem(
                        StatusCode::FORBIDDEN,
                        "forbidden",
                        "cross-organization message requires a verified grant or matching reply_to",
                    ));
                };
                let conn = db.lock().unwrap();
                // Re-check msg_id idempotency after re-acquiring db lock.
                if let Ok(Some((old_sha, state, old_auth, o_to_org, o_to_pos))) = conn
                    .query_row(
                        "SELECT body_sha, state, authority, to_org, to_position FROM messages WHERE msg_id = ?1",
                        params![msg_id],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                                r.get::<_, String>(4)?,
                            ))
                        },
                    )
                    .optional()
                {
                    if old_sha != body_sha {
                        return Err(problem(StatusCode::CONFLICT, "conflict", "msg_id reused with a different body"));
                    }
                    return Ok((
                        StatusCode::ACCEPTED,
                        json!({ "msg_id": msg_id, "state": state, "authority": old_auth, "to": format!("{o_to_org}:{o_to_pos}") }),
                        false,
                    ));
                }
                (auth, reason, conn)
            }
        } else if grant_id.is_some() {
            ("unverified_claim".to_string(), "same-org grant not checked".to_string(), conn)
        } else {
            ("none".to_string(), "no grant".to_string(), conn)
        };

        conn.execute(
            "INSERT INTO messages (msg_id, body_sha, to_org, to_position, from_org, from_position, text,
              reply_to, grant_id, authority, authority_reason, sender_machine, sender_person, created_at,
              created, state, priority)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,'queued',?16)",
            params![
                msg_id,
                body_sha,
                to_org,
                to_pos,
                from_org,
                from_pos,
                text,
                reply_to,
                grant_id,
                authority,
                authority_reason,
                m.machine_id,
                m.person,
                now_iso(),
                now,
                priority,
            ],
        )
        .map_err(|e| problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?;

        Ok((
            StatusCode::ACCEPTED,
            json!({
                "msg_id": msg_id,
                "state": "queued",
                "authority": authority,
                "authority_reason": authority_reason,
                "priority": priority,
                "to": format!("{to_org}:{to_pos}"),
            }),
            true,
        ))
    })
    .await;

    match res {
        Ok(Ok((code, val, wake))) => {
            if wake {
                msg_notify.notify_waiters();
            }
            (code, Json(val))
        }
        Ok(Err(e)) => e,
        Err(e) => problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

#[derive(Deserialize)]
struct PollQuery {
    #[serde(default)]
    wait: f64,
}

async fn handle_poll_messages(
    State(st): State<Arc<CoordState>>,
    headers: HeaderMap,
    Query(q): Query<PollQuery>,
) -> (StatusCode, Json<Value>) {
    let Some(m) = auth_machine(&st.db, &headers) else {
        return problem(StatusCode::UNAUTHORIZED, "unauthorized", "missing or expired token");
    };
    let wait = if q.wait.is_finite() { q.wait.clamp(0.0, MAX_WAIT_S) } else { 0.0 };
    let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(wait);

    loop {
        let notified = st.msg_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let db = Arc::clone(&st.db);
        let mid = m.machine_id.clone();
        let msgs = tokio::task::spawn_blocking(move || -> Vec<Value> {
            let mut conn = db.lock().unwrap();
            let now = now_epoch();
            let Ok(tx) = conn.transaction_with_behavior(TransactionBehavior::Immediate) else {
                return vec![];
            };
            let sql = "SELECT m.seq, m.msg_id, m.to_org, m.to_position, m.from_org, m.from_position, m.text, m.reply_to,
                              m.authority, m.authority_reason, m.grant_id, m.sender_machine, m.sender_person, m.created_at,
                              m.attempts, p.kind, m.priority, m.moved_from, m.moved_by
                       FROM messages m JOIN presence p ON p.org = m.to_org AND p.position = m.to_position
                       WHERE p.machine_id = ?1 AND p.updated > ?2 AND m.state IN ('queued','leased')
                         AND (COALESCE(m.priority,'normal') != 'fyi' OR p.kind = 'human')
                         AND (m.lease_until IS NULL OR m.lease_until < ?3 OR m.leased_to = ?1)
                       ORDER BY m.seq LIMIT 100";
            let rows: Vec<(i64, Value)> = tx
                .prepare(sql)
                .ok()
                .and_then(|mut stmt| {
                    stmt.query_map(params![mid, now - PRESENCE_TTL_S, now], |r| {
                        let seq: i64 = r.get(0)?;
                        let to_org: String = r.get(2)?;
                        let to_pos: String = r.get(3)?;
                        let from_org: String = r.get(4)?;
                        let from_pos: String = r.get(5)?;
                        let attempts: i64 = r.get::<_, Option<i64>>(14)?.unwrap_or(0);
                        Ok((
                            seq,
                            json!({
                                "msg_id": r.get::<_, String>(1)?,
                                "to": format!("{to_org}:{to_pos}"),
                                "from": format!("{from_org}:{from_pos}"),
                                "text": r.get::<_, String>(6)?,
                                "reply_to": r.get::<_, Option<String>>(7)?,
                                "authority": r.get::<_, Option<String>>(8)?,
                                "authority_reason": r.get::<_, Option<String>>(9)?,
                                "grant_id": r.get::<_, Option<String>>(10)?,
                                "sender_machine": r.get::<_, Option<String>>(11)?,
                                "sender_person": r.get::<_, Option<String>>(12)?,
                                "created_at": r.get::<_, Option<String>>(13)?,
                                "attempt": attempts + 1,
                                "kind": r.get::<_, Option<String>>(15)?,
                                "priority": r.get::<_, Option<String>>(16)?.unwrap_or_else(|| "normal".into()),
                                "moved_from": r.get::<_, Option<String>>(17)?,
                                "moved_by": r.get::<_, Option<String>>(18)?,
                            }),
                        ))
                    })
                    .ok()
                    .map(|it| it.filter_map(|x| x.ok()).collect())
                })
                .unwrap_or_default();
            for (seq, _) in &rows {
                let _ = tx.execute(
                    "UPDATE messages SET state = 'leased', leased_to = ?1, lease_until = ?2, attempts = attempts + 1
                     WHERE seq = ?3",
                    params![mid, now + LEASE_S, seq],
                );
            }
            let _ = tx.commit();
            rows.into_iter().map(|(_, v)| v).collect()
        })
        .await
        .unwrap_or_default();

        if !msgs.is_empty() || tokio::time::Instant::now() >= deadline {
            return (StatusCode::OK, Json(json!({ "messages": msgs })));
        }
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return (StatusCode::OK, Json(json!({ "messages": msgs })));
        }
        let _ = tokio::time::timeout(rem.min(Duration::from_secs(5)), notified).await;
    }
}

fn check_holder_session(conn: &Connection, machine_id: &str, org: &str, pos: &str, session: &str) -> std::result::Result<(), (StatusCode, Json<Value>)> {
    let now = now_epoch();
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT session_id, kind FROM presence WHERE machine_id = ?1 AND org = ?2 AND position = ?3 AND updated > ?4",
            params![machine_id, org, pos, now - PRESENCE_TTL_S],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .unwrap_or(None);
    let Some((pres_sid, kind)) = row else {
        return Err(problem(
            StatusCode::FORBIDDEN,
            "not_holder",
            "sender not holder: this machine does not present the position",
        ));
    };
    if kind == "human" {
        return Err(problem(
            StatusCode::FORBIDDEN,
            "not_holder",
            "a person's position keeps its local inbox (of inbox)",
        ));
    }
    if !session.is_empty() && pres_sid != session && !pres_sid.starts_with("pane:") {
        return Err(problem(
            StatusCode::FORBIDDEN,
            "not_holder",
            "not holder: this machine presents the position with another session",
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
struct QueuedQuery {
    #[serde(default)]
    to: String,
    #[serde(default)]
    session: String,
    #[serde(default)]
    newest: String,
}

async fn handle_queued_messages(
    State(st): State<Arc<CoordState>>,
    headers: HeaderMap,
    Query(q): Query<QueuedQuery>,
) -> (StatusCode, Json<Value>) {
    let Some(m) = auth_machine(&st.db, &headers) else {
        return problem(StatusCode::UNAUTHORIZED, "unauthorized", "missing or expired token");
    };
    let (org, pos) = match parse_address(&q.to) {
        Ok(x) => x,
        Err(e) => return e,
    };
    let newest = q.newest == "1";
    let db = Arc::clone(&st.db);
    let res = tokio::task::spawn_blocking(move || -> std::result::Result<Value, (StatusCode, Json<Value>)> {
        let conn = db.lock().unwrap();
        check_holder_session(&conn, &m.machine_id, &org, &pos, &q.session)?;
        let (total, urgent): (i64, i64) = conn
            .query_row(
                "SELECT count(*), COALESCE(sum(priority = 'urgent'), 0)
                 FROM messages WHERE to_org = ?1 AND to_position = ?2 AND state IN ('queued','leased')",
                params![org, pos],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap_or((0, 0));
        let order = if newest { "seq DESC" } else { "seq ASC" };
        let sql = format!(
            "SELECT msg_id, to_org, to_position, from_org, from_position, text, reply_to, authority,
                    authority_reason, grant_id, sender_machine, sender_person, created_at, priority,
                    state, moved_from, moved_by
             FROM messages
             WHERE to_org = ?1 AND to_position = ?2 AND state IN ('queued','leased')
             ORDER BY COALESCE(priority,'normal') = 'urgent' DESC, {order} LIMIT ?3"
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?;
        let msgs: Vec<Value> = stmt
            .query_map(params![org, pos, QUEUED_LIMIT], |r| {
                let to_o: String = r.get(1)?;
                let to_p: String = r.get(2)?;
                let fr_o: String = r.get(3)?;
                let fr_p: String = r.get(4)?;
                Ok(json!({
                    "msg_id": r.get::<_, String>(0)?,
                    "to": format!("{to_o}:{to_p}"),
                    "from": format!("{fr_o}:{fr_p}"),
                    "text": r.get::<_, String>(5)?,
                    "reply_to": r.get::<_, Option<String>>(6)?,
                    "authority": r.get::<_, Option<String>>(7)?,
                    "authority_reason": r.get::<_, Option<String>>(8)?,
                    "grant_id": r.get::<_, Option<String>>(9)?,
                    "sender_machine": r.get::<_, Option<String>>(10)?,
                    "sender_person": r.get::<_, Option<String>>(11)?,
                    "created_at": r.get::<_, Option<String>>(12)?,
                    "priority": r.get::<_, Option<String>>(13)?.unwrap_or_else(|| "normal".into()),
                    "state": r.get::<_, String>(14)?,
                    "moved_from": r.get::<_, Option<String>>(15)?,
                    "moved_by": r.get::<_, Option<String>>(16)?,
                }))
            })
            .ok()
            .map(|it| it.filter_map(|x| x.ok()).collect())
            .unwrap_or_default();
        Ok(json!({ "messages": msgs, "total": total, "urgent": urgent }))
    })
    .await;

    match res {
        Ok(Ok(v)) => (StatusCode::OK, Json(v)),
        Ok(Err(e)) => e,
        Err(e) => problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

async fn handle_take_message(
    State(st): State<Arc<CoordState>>,
    headers: HeaderMap,
    AxumPath(msg_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let Some(m) = auth_machine(&st.db, &headers) else {
        return problem(StatusCode::UNAUTHORIZED, "unauthorized", "missing or expired token");
    };
    let session = body.get("session").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let req_to = body.get("to").and_then(|v| v.as_str()).map(String::from);
    let db = Arc::clone(&st.db);

    let res = tokio::task::spawn_blocking(move || -> std::result::Result<Value, (StatusCode, Json<Value>)> {
        let mut conn = db.lock().unwrap();
        let target: Option<(String, String)> = conn
            .query_row(
                "SELECT to_org, to_position FROM messages WHERE msg_id = ?1",
                params![msg_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .unwrap_or(None);
        let Some((org, pos)) = target else {
            return Err(problem(StatusCode::NOT_FOUND, "not_found", "unknown message"));
        };
        let full_to = format!("{org}:{pos}");
        if let Some(ref rt) = req_to {
            if rt != &full_to {
                return Err(problem(StatusCode::BAD_REQUEST, "bad_request", "message not addressed to that position"));
            }
        }
        check_holder_session(&conn, &m.machine_id, &org, &pos, &session)?;
        let now = now_epoch();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?;
        let row: Option<(String, String, String, Option<f64>, String, String)> = tx
            .query_row(
                "SELECT from_org, from_position, text, lease_until, state, created_at
                 FROM messages WHERE msg_id = ?1 AND to_org = ?2 AND to_position = ?3",
                params![msg_id, org, pos],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .optional()
            .unwrap_or(None);
        let Some((fr_o, fr_p, text, lease_until, state, created_at)) = row else {
            return Err(problem(StatusCode::CONFLICT, "moved", "message moved to another position"));
        };
        if matches!(state.as_str(), "delivered" | "dead" | "expired") {
            return Ok(json!({
                "msg_id": msg_id, "to": full_to, "from": format!("{fr_o}:{fr_p}"),
                "text": text, "created_at": created_at, "state": state, "already": true,
            }));
        }
        if state == "leased" && lease_until.unwrap_or(0.0) > now {
            let left = ((lease_until.unwrap_or(now) - now).ceil() as i64).max(1);
            return Err(problem_extra(
                StatusCode::CONFLICT,
                "leased",
                "the relay is delivering this message into the pane now",
                json!({ "retry_after": left }),
            ));
        }
        let _ = tx.execute(
            "UPDATE messages SET state = 'delivered', leased_to = ?1, lease_until = NULL, reason = 'taken', done_at = ?2
             WHERE msg_id = ?3",
            params![m.machine_id, now_iso(), msg_id],
        );
        let _ = tx.commit();
        Ok(json!({
            "msg_id": msg_id, "to": full_to, "from": format!("{fr_o}:{fr_p}"),
            "text": text, "created_at": created_at, "state": "delivered", "already": false,
        }))
    })
    .await;

    match res {
        Ok(Ok(v)) => (StatusCode::OK, Json(v)),
        Ok(Err(e)) => e,
        Err(e) => problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

async fn handle_ack_message(
    State(st): State<Arc<CoordState>>,
    headers: HeaderMap,
    AxumPath(msg_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let Some(m) = auth_machine(&st.db, &headers) else {
        return problem(StatusCode::UNAUTHORIZED, "unauthorized", "missing or expired token");
    };
    let status = body.get("status").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if !matches!(status.as_str(), "delivered" | "failed" | "deferred") {
        return problem(StatusCode::BAD_REQUEST, "bad_request", "status must be delivered, failed or deferred");
    }
    let reason: String = body
        .get("reason")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .chars()
        .take(300)
        .collect();
    let retry_after = body.get("retry_after").and_then(|v| v.as_f64()).unwrap_or(BACKOFF_S);
    let db = Arc::clone(&st.db);

    let res = tokio::task::spawn_blocking(move || -> std::result::Result<Value, (StatusCode, Json<Value>)> {
        let conn = db.lock().unwrap();
        let row: Option<(Option<String>, String, i64)> = conn
            .query_row(
                "SELECT leased_to, state, failures FROM messages WHERE msg_id = ?1",
                params![msg_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .unwrap_or(None);
        let Some((leased_to, cur_state, mut failures)) = row else {
            return Err(problem(StatusCode::NOT_FOUND, "not_found", "unknown message"));
        };
        if matches!(cur_state.as_str(), "delivered" | "dead" | "expired") {
            return Ok(json!({ "msg_id": msg_id, "state": cur_state }));
        }
        if leased_to.as_deref() != Some(m.machine_id.as_str()) {
            return Err(problem(StatusCode::CONFLICT, "conflict", "the message is not leased to this machine"));
        }
        let now = now_epoch();
        if status == "deferred" {
            let until = now + retry_after.clamp(5.0, BACKOFF_MAX_S);
            let rsn = if reason.is_empty() { "busy".to_string() } else { reason };
            let _ = conn.execute(
                "UPDATE messages SET state = 'queued', leased_to = NULL, lease_until = ?1, reason = ?2 WHERE msg_id = ?3",
                params![until, rsn, msg_id],
            );
            return Ok(json!({ "msg_id": msg_id, "state": "queued" }));
        }
        let new_state = if status == "delivered" {
            "delivered"
        } else {
            failures += 1;
            if failures >= MAX_FAILURES { "dead" } else { "queued" }
        };
        let retry_at = if new_state == "queued" {
            Some(now + (BACKOFF_S * 2f64.powi((failures - 1) as i32)).min(BACKOFF_MAX_S))
        } else {
            None
        };
        let done_at = if matches!(new_state, "delivered" | "dead") {
            Some(now_iso())
        } else {
            None
        };
        let next_leased = if new_state == "queued" { None } else { leased_to };
        let _ = conn.execute(
            "UPDATE messages SET state = ?1, failures = ?2, reason = ?3, lease_until = ?4, leased_to = ?5,
              done_at = COALESCE(?6, done_at) WHERE msg_id = ?7",
            params![new_state, failures, reason, retry_at, next_leased, done_at, msg_id],
        );
        Ok(json!({ "msg_id": msg_id, "state": new_state }))
    })
    .await;

    match res {
        Ok(Ok(v)) => (StatusCode::OK, Json(v)),
        Ok(Err(e)) => e,
        Err(e) => problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

async fn handle_sent_header(
    State(st): State<Arc<CoordState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let Some(m) = auth_machine(&st.db, &headers) else {
        return problem(StatusCode::UNAUTHORIZED, "unauthorized", "missing or expired token");
    };
    let Some(msg_id) = body.get("msg_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty() && s.len() <= 64) else {
        return problem(StatusCode::BAD_REQUEST, "bad_request", "msg_id is required");
    };
    let (to_org, to_pos) = match parse_address(body.get("to").and_then(|v| v.as_str()).unwrap_or("")) {
        Ok(x) => x,
        Err(e) => return e,
    };
    let (from_org, from_pos) = match parse_address(body.get("from").and_then(|v| v.as_str()).unwrap_or("")) {
        Ok(x) => x,
        Err(e) => return e,
    };
    if from_org == to_org {
        return problem(StatusCode::BAD_REQUEST, "bad_request", "header kept only for cross-org messages");
    }
    if let Some(ref srv) = st.served {
        if !srv.contains(&from_org) {
            return problem(StatusCode::NOT_FOUND, "unknown_org", format!("organization {from_org} is not served here"));
        }
    }
    let db = Arc::clone(&st.db);
    let mid_s = msg_id.to_string();
    let _ = tokio::task::spawn_blocking(move || {
        let conn = db.lock().unwrap();
        let _ = conn.execute(
            "INSERT OR IGNORE INTO sent_across VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![mid_s, from_org, from_pos, to_org, to_pos, m.machine_id, now_epoch()],
        );
    })
    .await;
    (StatusCode::OK, Json(json!({ "msg_id": msg_id, "kept": true })))
}

async fn handle_post_invites(
    State(st): State<Arc<CoordState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let Some(m) = auth_machine(&st.db, &headers) else {
        return problem(StatusCode::UNAUTHORIZED, "unauthorized", "missing or expired token");
    };
    if !m.tenant {
        return problem(StatusCode::FORBIDDEN, "forbidden", "tenant only");
    }
    let orgs: Vec<String> = body
        .get("orgs")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    if orgs.is_empty() {
        return problem(StatusCode::BAD_REQUEST, "bad_request", "an invite names at least one organization");
    }
    let raw_allowed: Vec<String> = body
        .get("raw_allowed")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let ttl_s = body.get("ttl_s").and_then(|v| v.as_f64()).unwrap_or(72.0 * 3600.0);
    let person = body.get("person").and_then(|v| v.as_str()).map(String::from);
    let note = body.get("note").and_then(|v| v.as_str()).map(String::from);
    let Ok(code) = random_token_urlsafe() else {
        return problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", "rng failed");
    };
    let csha = sha256_hex(code.as_bytes());
    let expires = now_epoch() + ttl_s;
    let db = Arc::clone(&st.db);
    let orgs_c = orgs.clone();
    let raw_c = raw_allowed.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let conn = db.lock().unwrap();
        let _ = conn.execute(
            "INSERT INTO invites (code_sha, orgs, raw_allowed, person, note, created_by, created_at, expires)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                csha,
                serde_json::to_string(&orgs_c).unwrap_or_else(|_| "[]".into()),
                serde_json::to_string(&raw_c).unwrap_or_else(|_| "[]".into()),
                person,
                note,
                m.machine_id,
                now_iso(),
                expires,
            ],
        );
    })
    .await;
    (
        StatusCode::OK,
        Json(json!({ "code": code, "orgs": orgs, "raw_allowed": raw_allowed, "expires": iso_from_epoch(expires) })),
    )
}

fn validate_enroll_consent(
    consent: &Value,
    orgs: &[String],
    raw_allowed: &[String],
) -> std::result::Result<(Value, Vec<String>), (StatusCode, Json<Value>)> {
    let Some(map) = consent.as_object() else {
        return Err(problem(
            StatusCode::BAD_REQUEST,
            "consent",
            format!("consent must name exactly the organizations {:?}", orgs),
        ));
    };
    let expected_orgs: HashSet<&str> = orgs.iter().map(String::as_str).collect();
    let got_orgs: HashSet<&str> = map.keys().map(String::as_str).collect();
    if got_orgs != expected_orgs {
        return Err(problem(
            StatusCode::BAD_REQUEST,
            "consent",
            format!("consent must name exactly the organizations {:?}", orgs),
        ));
    }
    let allowed_raw_set: HashSet<&str> = raw_allowed.iter().map(String::as_str).collect();
    let mut normalized = serde_json::Map::new();
    let mut selected_raw: Vec<String> = Vec::new();
    let ts = now_iso();

    for org in orgs {
        let Some(entry) = map.get(org).and_then(|v| v.as_object()) else {
            return Err(problem(
                StatusCode::BAD_REQUEST,
                "consent",
                format!("{org}: consent entry must be an object with tiers and terms"),
            ));
        };
        let tiers_arr = entry
            .get("tiers")
            .and_then(|v| v.as_array())
            .ok_or_else(|| {
                problem(
                    StatusCode::BAD_REQUEST,
                    "consent",
                    format!("{org}: tiers must include typed and only [\"typed\", \"raw\"]"),
                )
            })?;
        let mut has_typed = false;
        let mut has_raw = false;
        for t in tiers_arr {
            match t.as_str() {
                Some("typed") => has_typed = true,
                Some("raw") => has_raw = true,
                _ => {
                    return Err(problem(
                        StatusCode::BAD_REQUEST,
                        "consent",
                        format!("{org}: tiers must include typed and only [\"typed\", \"raw\"]"),
                    ));
                }
            }
        }
        if !has_typed {
            return Err(problem(
                StatusCode::BAD_REQUEST,
                "consent",
                format!("{org}: tiers must include typed and only [\"typed\", \"raw\"]"),
            ));
        }
        if has_raw && !allowed_raw_set.contains(org.as_str()) {
            return Err(problem(
                StatusCode::FORBIDDEN,
                "consent",
                format!("{org}: the raw tier is not offered by this invite"),
            ));
        }
        let terms = entry
            .get("terms")
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .unwrap_or("");
        if terms != "v1" {
            return Err(problem(
                StatusCode::BAD_REQUEST,
                "terms",
                format!("{org}: unknown terms version {terms:?}"),
            ));
        }
        let canonical_tiers: Vec<&str> = if has_raw {
            selected_raw.push(org.clone());
            vec!["typed", "raw"]
        } else {
            vec!["typed"]
        };
        normalized.insert(
            org.clone(),
            json!({
                "tiers": canonical_tiers,
                "terms": terms,
                "at": ts,
            }),
        );
    }
    selected_raw.sort();
    Ok((Value::Object(normalized), selected_raw))
}

async fn handle_post_enroll(
    State(st): State<Arc<CoordState>>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let code = body.get("code").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let mid = body.get("machine_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let pubkey = body.get("pubkey").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if code.is_empty() || mid.is_empty() || pubkey.is_empty() {
        return problem(StatusCode::BAD_REQUEST, "bad_request", "code, machine_id, and pubkey are required");
    }
    let consent = body.get("consent").cloned().unwrap_or_else(|| json!({}));
    let db = Arc::clone(&st.db);
    let res = tokio::task::spawn_blocking(move || -> std::result::Result<Value, (StatusCode, Json<Value>)> {
        let mut conn = db.lock().unwrap();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?;
        let csha = sha256_hex(code.as_bytes());
        let inv: Option<(String, String, Option<String>, f64, Option<String>)> = tx
            .query_row(
                "SELECT orgs, raw_allowed, person, expires, used_at FROM invites WHERE code_sha = ?1",
                params![csha],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .unwrap_or(None);
        let Some((orgs_s, raw_s, person, expires, used_at)) = inv else {
            return Err(problem(StatusCode::NOT_FOUND, "not_found", "unknown invite code"));
        };
        if used_at.is_some() || expires < now_epoch() {
            return Err(problem(StatusCode::GONE, "used_code", "the invite was used or has expired"));
        }
        let exists: bool = tx
            .query_row("SELECT 1 FROM machines WHERE machine_id = ?1", params![mid], |_| Ok(true))
            .optional()
            .map_err(|e| problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?
            .unwrap_or(false);
        if exists {
            return Err(problem(
                StatusCode::CONFLICT,
                "conflict",
                format!("machine_id {mid:?} is already enrolled"),
            ));
        }
        let orgs: Vec<String> = serde_json::from_str(&orgs_s).unwrap_or_default();
        let raw_allowed: Vec<String> = serde_json::from_str(&raw_s).unwrap_or_default();
        let (norm_consent, selected_raw_orgs) = validate_enroll_consent(&consent, &orgs, &raw_allowed)?;
        let changed = tx
            .execute(
                "UPDATE invites SET used_at = ?1, used_by = ?2 WHERE code_sha = ?3 AND used_at IS NULL",
                params![now_iso(), mid, csha],
            )
            .map_err(|e| problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?;
        if changed != 1 {
            return Err(problem(StatusCode::GONE, "used_code", "the invite was used or has expired"));
        }
        let selected_raw_s = serde_json::to_string(&selected_raw_orgs).unwrap_or_else(|_| "[]".into());
        tx.execute(
            "INSERT INTO machines (machine_id, pubkey, orgs, raw_orgs, tenant, enrolled_at, revoked_at, person, allowed_raw, consent)
             VALUES (?1,?2,?3,?4,0,?5,NULL,?6,?7,?8)",
            params![
                mid,
                pubkey,
                orgs_s,
                selected_raw_s,
                now_iso(),
                person,
                serde_json::to_string(&raw_allowed).unwrap_or_else(|_| "[]".into()),
                serde_json::to_string(&norm_consent).unwrap_or_else(|_| "{}".into()),
            ],
        )
        .map_err(|e| problem(StatusCode::CONFLICT, "conflict", format!("enroll failed: {e}")))?;
        tx.commit()
            .map_err(|e| problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", format!("commit failed: {e}")))?;
        Ok(json!({ "machine_id": mid, "orgs": orgs, "raw_orgs": selected_raw_orgs, "person": person }))
    })
    .await;

    match res {
        Ok(Ok(v)) => (StatusCode::OK, Json(v)),
        Ok(Err(e)) => e,
        Err(e) => problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()),
    }
}

async fn handle_delete_machine(
    State(st): State<Arc<CoordState>>,
    headers: HeaderMap,
    AxumPath(target_id): AxumPath<String>,
) -> (StatusCode, Json<Value>) {
    let Some(m) = auth_machine(&st.db, &headers) else {
        return problem(StatusCode::UNAUTHORIZED, "unauthorized", "missing or expired token");
    };
    if !m.tenant {
        return problem(StatusCode::FORBIDDEN, "forbidden", "tenant only");
    }
    let db = Arc::clone(&st.db);
    let done = tokio::task::spawn_blocking(move || -> Vec<String> {
        let conn = db.lock().unwrap();
        let changed = conn
            .execute(
                "UPDATE machines SET revoked_at = ?1 WHERE machine_id = ?2 AND revoked_at IS NULL",
                params![now_iso(), target_id],
            )
            .unwrap_or(0);
        let _ = conn.execute("DELETE FROM tokens WHERE machine_id = ?1", params![target_id]);
        if changed > 0 { vec![target_id] } else { vec![] }
    })
    .await
    .unwrap_or_default();
    (StatusCode::OK, Json(json!({ "revoked": done })))
}

async fn handle_metrics(
    State(st): State<Arc<CoordState>>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    let Some(m) = auth_machine(&st.db, &headers) else {
        return problem(StatusCode::UNAUTHORIZED, "unauthorized", "missing or expired token");
    };
    if !m.tenant {
        return problem(StatusCode::FORBIDDEN, "forbidden", "tenant only");
    }
    let db = Arc::clone(&st.db);
    let val = tokio::task::spawn_blocking(move || -> Value {
        let conn = db.lock().unwrap();
        let mut by_state = serde_json::Map::new();
        if let Ok(mut stmt) = conn.prepare("SELECT state, count(*) FROM batches GROUP BY state") {
            if let Ok(iter) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) {
                for (k, v) in iter.flatten() {
                    by_state.insert(k, json!(v));
                }
            }
        }
        let oldest: Option<String> = conn
            .query_row("SELECT min(created_at) FROM batches WHERE state = 'queued'", [], |r| r.get(0))
            .optional()
            .unwrap_or(None)
            .flatten();
        json!({ "batches": Value::Object(by_state), "oldest_queued": oldest, "writer_error": null })
    })
    .await
    .unwrap_or_else(|_| json!({}));
    (StatusCode::OK, Json(val))
}

fn load_tls_acceptor(cert_path: &Path, key_path: &Path) -> Result<TlsAcceptor> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cert_bytes = fs::read(cert_path).with_context(|| format!("reading TLS cert {}", cert_path.display()))?;
    let key_bytes = fs::read(key_path).with_context(|| format!("reading TLS key {}", key_path.display()))?;
    let certs: Vec<_> = rustls_pemfile::certs(&mut Cursor::new(&cert_bytes))
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("parsing TLS certs")?;
    let key = rustls_pemfile::private_key(&mut Cursor::new(&key_bytes))
        .context("parsing TLS private key")?
        .ok_or_else(|| anyhow!("no private key found in {}", key_path.display()))?;
    let cfg = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("building rustls ServerConfig")?;
    Ok(TlsAcceptor::from(Arc::new(cfg)))
}

async fn serve_stream_http1<S>(io: S, router: Router)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let svc = TowerToHyperService::new(router);
    let _ = http1::Builder::new()
        .keep_alive(true)
        .serve_connection(TokioIo::new(io), svc)
        .await;
}

pub async fn run_from_config(config_path: Option<PathBuf>) -> Result<()> {
    let cfg_path = config_path.unwrap_or_else(|| {
        if let Ok(d) = std::env::var("OF_CONFIG_DIR") {
            PathBuf::from(d).join("server.yaml")
        } else {
            expand_home("~/.config/of/server.yaml")
        }
    });
    let raw = fs::read_to_string(&cfg_path)
        .with_context(|| format!("reading server config {}", cfg_path.display()))?;
    let cfg: CoordConfig = serde_yaml::from_str(&raw)
        .with_context(|| format!("parsing server config {}", cfg_path.display()))?;

    let state_dir = expand_home(&cfg.state_dir);
    let conn = open_server_db(&state_dir)?;
    let served: Option<HashSet<String>> = cfg
        .orgs
        .as_ref()
        .map(|m| m.keys().cloned().collect());

    let state = Arc::new(CoordState {
        cfg: cfg.clone(),
        served,
        db: Arc::new(Mutex::new(conn)),
        coord_notify: Arc::new(Notify::new()),
        msg_notify: Arc::new(Notify::new()),
    });
    let app = build_coord_router(Arc::clone(&state));
    let mut handles = Vec::new();

    if let Some(ref sock_str) = cfg.socket {
        let sock_path = expand_home(sock_str);
        let listener = bind_private_unix_socket(&sock_path)?;
        eprintln!("of-coord-rs: plain HTTP Unix socket listening on {}", sock_path.display());
        let app_c = app.clone();
        handles.push(tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { continue };
                let r = app_c.clone();
                tokio::spawn(async move { serve_stream_http1(stream, r).await });
            }
        }));
    }

    if let Some(ref tls) = cfg.tls {
        let cert_s = tls
            .cert
            .as_deref()
            .ok_or_else(|| anyhow!("tls configured without tls.cert"))?;
        let key_s = tls
            .key
            .as_deref()
            .ok_or_else(|| anyhow!("tls configured without tls.key"))?;
        let acceptor = load_tls_acceptor(&expand_home(cert_s), &expand_home(key_s))
            .with_context(|| format!("loading TLS cert/key ({cert_s}, {key_s})"))?;
        let mut tls_bound = false;
        if let Some(ref sock_s) = tls.socket {
            let sock_path = expand_home(sock_s);
            let listener = bind_private_unix_socket(&sock_path)?;
            eprintln!("of-coord-rs: TLS Unix socket listening on {}", sock_path.display());
            let app_c = app.clone();
            let acc_c = acceptor.clone();
            handles.push(tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else { continue };
                    let acc = acc_c.clone();
                    let r = app_c.clone();
                    tokio::spawn(async move {
                        if let Ok(tls_stream) = acc.accept(stream).await {
                            serve_stream_http1(tls_stream, r).await;
                        }
                    });
                }
            }));
            tls_bound = true;
        }
        if let Some(port) = tls.port {
            let host = tls.host.as_deref().or(cfg.host.as_deref()).unwrap_or("0.0.0.0");
            let addr: SocketAddr = format!("{host}:{port}")
                .parse()
                .with_context(|| format!("invalid TLS bind address {host}:{port}"))?;
            let listener = tokio::net::TcpListener::bind(addr)
                .await
                .with_context(|| format!("binding TLS TCP listener on {addr}"))?;
            eprintln!("of-coord-rs: TLS TCP listening on {addr}");
            let app_c = app.clone();
            let acc_c = acceptor.clone();
            handles.push(tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else { continue };
                    let acc = acc_c.clone();
                    let r = app_c.clone();
                    tokio::spawn(async move {
                        if let Ok(tls_stream) = acc.accept(stream).await {
                            serve_stream_http1(tls_stream, r).await;
                        }
                    });
                }
            }));
            tls_bound = true;
        }
        if !tls_bound {
            return Err(anyhow!("tls configured in server.yaml without tls.socket or tls.port"));
        }
    }

    if handles.is_empty() {
        let host = cfg.host.as_deref().unwrap_or("127.0.0.1");
        let port = cfg.port.unwrap_or(18200);
        let addr: SocketAddr = format!("{host}:{port}").parse()?;
        let listener = tokio::net::TcpListener::bind(addr).await?;
        eprintln!("of-coord-rs: TCP HTTP listening on {addr}");
        axum::serve(listener, app).await?;
        return Ok(());
    }

    for h in handles {
        let _ = h.await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn test_state() -> (Arc<CoordState>, String, PathBuf) {
        let tmp = std::env::temp_dir().join(format!("of-coord-test-{}", Uuid::now_v7()));
        let conn = open_server_db(&tmp).unwrap();
        let tok = "test-bearer-token-123";
        conn.execute(
            "INSERT INTO machines (machine_id, pubkey, orgs, raw_orgs, tenant, enrolled_at)
             VALUES ('m1', 'ssh-ed25519 AAAA', '[\"acme\"]', '[\"acme\"]', 1, '2026-11-28T00:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tokens (token_sha, machine_id, expires) VALUES (?1, 'm1', ?2)",
            params![sha256_hex(tok.as_bytes()), now_epoch() + 3600.0],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO card_seeds (org, prefix, highest, at, by) VALUES ('acme', 'AC', 40, '2026-11-28T00:00:00Z', 'test')",
            [],
        )
        .unwrap();
        let mut served = HashSet::new();
        served.insert("acme".into());
        let st = Arc::new(CoordState {
            cfg: CoordConfig {
                state_dir: tmp.display().to_string(),
                socket: None,
                tls: None,
                host: None,
                port: None,
                orgs: None,
                health_detail: false,
                token_ttl: 3600.0,
                challenge_ttl: 60.0,
                max_body: 1024 * 1024,
            },
            served: Some(served),
            db: Arc::new(Mutex::new(conn)),
            coord_notify: Arc::new(Notify::new()),
            msg_notify: Arc::new(Notify::new()),
        });
        (st, tok.into(), tmp)
    }

    async fn read_json(resp: axum::response::Response) -> (StatusCode, Value) {
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn batches_zstd_writes_coord_and_card_refs_are_monotonic() {
        let (st, tok, tmp) = test_state();
        let app = build_coord_router(Arc::clone(&st));

        // 1. Card ref monotonic + idempotent
        let req = Request::builder()
            .method("POST")
            .uri("/v1/card-refs")
            .header("authorization", format!("Bearer {tok}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "org": "acme", "prefix": "AC", "event_id": "ev-1", "floor": 45 }).to_string(),
            ))
            .unwrap();
        let (code, body) = read_json(app.clone().oneshot(req).await.unwrap()).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body["ref"], "AC-46");

        // Idempotent replay returns same AC-46
        let req2 = Request::builder()
            .method("POST")
            .uri("/v1/card-refs")
            .header("authorization", format!("Bearer {tok}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "org": "acme", "prefix": "AC", "event_id": "ev-1", "floor": 45 }).to_string(),
            ))
            .unwrap();
        let (code2, body2) = read_json(app.clone().oneshot(req2).await.unwrap()).await;
        assert_eq!(code2, StatusCode::OK);
        assert_eq!(body2["ref"], "AC-46");
        assert_eq!(body2["already"], true);

        // 2. zstd-compressed POST /v1/batches writes directly to coord
        let ev_rec = json!({
            "of.schema": 1,
            "of.event.id": "ev-1",
            "timestamp": "2026-11-28T18:00:00Z",
            "event.name": "of.agent_question",
            "host.id": "m1",
            "of.org": "acme",
            "of.payload": { "ref": "AC-46" }
        });
        let batch_json = json!({
            "batch_id": "b-1",
            "machine_id": "m1",
            "schema": 1,
            "records": [{
                "type": "event",
                "data": {
                    "org_id": "acme",
                    "event_id": "ev-1",
                    "ts": "2026-11-28T18:00:00Z",
                    "name": "of.agent_question",
                    "host_id": "m1",
                    "record": ev_rec.to_string()
                }
            }]
        })
        .to_string();
        let compressed = zstd::stream::encode_all(Cursor::new(batch_json.as_bytes()), 3).unwrap();
        let breq = Request::builder()
            .method("POST")
            .uri("/v1/batches")
            .header("authorization", format!("Bearer {tok}"))
            .header("content-type", "application/json")
            .header("content-encoding", "zstd")
            .body(Body::from(compressed))
            .unwrap();
        let (bcode, bbody) = read_json(app.clone().oneshot(breq).await.unwrap()).await;
        assert_eq!(bcode, StatusCode::ACCEPTED);
        assert_eq!(bbody["accepted"], 1);
        assert_eq!(bbody["state"], "committed");

        // 3. GET /v1/coord returns the event immediately
        let creq = Request::builder()
            .method("GET")
            .uri("/v1/coord?org=acme&after=0&wait=0")
            .header("authorization", format!("Bearer {tok}"))
            .body(Body::empty())
            .unwrap();
        let (ccode, cbody) = read_json(app.clone().oneshot(creq).await.unwrap()).await;
        assert_eq!(ccode, StatusCode::OK);
        assert_eq!(cbody["events"].as_array().unwrap().len(), 1);
        assert_eq!(cbody["events"][0]["event_id"], "ev-1");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn presence_messages_poll_ack_and_unknown_org() {
        let (st, tok, tmp) = test_state();
        let app = build_coord_router(Arc::clone(&st));

        // 1. Register presence for acme:ops_keeper
        let preq = Request::builder()
            .method("PUT")
            .uri("/v1/presence")
            .header("authorization", format!("Bearer {tok}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "holders": [{ "org": "acme", "position": "ops_keeper", "session_id": "s-1", "state": "idle", "kind": "agent" }] }).to_string(),
            ))
            .unwrap();
        let (pcode, pbody) = read_json(app.clone().oneshot(preq).await.unwrap()).await;
        assert_eq!(pcode, StatusCode::OK);
        assert_eq!(pbody["holders"], 1);

        // 2. Send message to unserved org -> 404 unknown_org
        let bad_req = Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", format!("Bearer {tok}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "msg_id": "m-bad", "to": "other:keeper", "from": "acme:ops_keeper", "text": "hi" }).to_string(),
            ))
            .unwrap();
        let (bad_code, bad_body) = read_json(app.clone().oneshot(bad_req).await.unwrap()).await;
        assert_eq!(bad_code, StatusCode::NOT_FOUND);
        assert_eq!(bad_body["type"], "unknown_org");

        // 3. Send message within acme -> poll leases it -> ack delivered
        let mreq = Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", format!("Bearer {tok}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "msg_id": "m-1", "to": "acme:ops_keeper", "from": "acme:ops_keeper", "text": "hello" }).to_string(),
            ))
            .unwrap();
        let (mcode, mbody) = read_json(app.clone().oneshot(mreq).await.unwrap()).await;
        assert_eq!(mcode, StatusCode::ACCEPTED);
        assert_eq!(mbody["state"], "queued");

        let poll_req = Request::builder()
            .method("GET")
            .uri("/v1/messages?wait=0")
            .header("authorization", format!("Bearer {tok}"))
            .body(Body::empty())
            .unwrap();
        let (lcode, lbody) = read_json(app.clone().oneshot(poll_req).await.unwrap()).await;
        assert_eq!(lcode, StatusCode::OK);
        assert_eq!(lbody["messages"].as_array().unwrap().len(), 1);
        assert_eq!(lbody["messages"][0]["msg_id"], "m-1");

        let ack_req = Request::builder()
            .method("POST")
            .uri("/v1/messages/m-1/ack")
            .header("authorization", format!("Bearer {tok}"))
            .header("content-type", "application/json")
            .body(Body::from(json!({ "status": "delivered" }).to_string()))
            .unwrap();
        let (acode, abody) = read_json(app.clone().oneshot(ack_req).await.unwrap()).await;
        assert_eq!(acode, StatusCode::OK);
        assert_eq!(abody["state"], "delivered");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn enroll_conflict_cross_org_reply_and_spoof_guards() {
        let (st, tok, tmp) = test_state();
        {
            let conn = st.db.lock().unwrap();
            // Enroll a non-tenant machine in org_a only, plus a revoked machine m_victim
            conn.execute(
                "INSERT INTO machines (machine_id, pubkey, orgs, raw_orgs, tenant, enrolled_at)
                 VALUES ('m_non_tenant', 'ssh-ed25519 BBBB', '[\"acme\"]', '[]', 0, '2026-11-28T00:00:00Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO tokens (token_sha, machine_id, expires) VALUES (?1, 'm_non_tenant', ?2)",
                params![sha256_hex(b"nt-tok"), now_epoch() + 3600.0],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO machines (machine_id, pubkey, orgs, raw_orgs, tenant, enrolled_at, revoked_at)
                 VALUES ('m_victim', 'ssh-ed25519 ORIG', '[\"acme\"]', '[]', 0, '2026-11-28T00:00:00Z', '2026-11-28T01:00:00Z')",
                [],
            )
            .unwrap();
            // Seed a valid invite code
            conn.execute(
                "INSERT INTO invites (code_sha, orgs, raw_allowed, person, expires, created_at)
                 VALUES (?1, '[\"acme\"]', '[]', 'alice', ?2, '2026-11-28T00:00:00Z')",
                params![sha256_hex(b"inv-123"), now_epoch() + 3600.0],
            )
            .unwrap();
            // Seed a prior cross-org message from beta:alice -> acme:bob
            conn.execute(
                "INSERT INTO messages (msg_id, body_sha, to_org, to_position, from_org, from_position, text,
                  authority, authority_reason, created_at, created, state, priority)
                 VALUES ('prior-1', 'sha', 'acme', 'bob', 'beta', 'alice', 'hi', 'grant', 'ok',
                  '2026-11-28T00:00:00Z', ?1, 'delivered', 'normal')",
                params![now_epoch()],
            )
            .unwrap();
        }
        // Serve both acme and beta
        let st_two = Arc::new(CoordState {
            cfg: st.cfg.clone(),
            served: Some(HashSet::from(["acme".to_string(), "beta".to_string()])),
            db: Arc::clone(&st.db),
            coord_notify: Arc::clone(&st.coord_notify),
            msg_notify: Arc::clone(&st.msg_notify),
        });
        let app = build_coord_router(Arc::clone(&st_two));

        // 1. Re-enrolling existing machine_id m_victim MUST return 409 Conflict (never overwrite!)
        let enr = Request::builder()
            .method("POST")
            .uri("/v1/enroll")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "code": "inv-123",
                    "machine_id": "m_victim",
                    "pubkey": "ssh-ed25519 ATTACKER"
                })
                .to_string(),
            ))
            .unwrap();
        let (ecode, _) = read_json(app.clone().oneshot(enr).await.unwrap()).await;
        assert_eq!(ecode, StatusCode::CONFLICT);
        {
            let conn = st_two.db.lock().unwrap();
            let (pk, rev): (String, Option<String>) = conn
                .query_row(
                    "SELECT pubkey, revoked_at FROM machines WHERE machine_id = 'm_victim'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(pk, "ssh-ed25519 ORIG");
            assert!(rev.is_some());
        }

        // 2. Non-tenant machine in acme CANNOT spoof from_org = beta
        let spoof = Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", "Bearer nt-tok")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "msg_id": "m-spoof", "from": "beta:ceo", "to": "acme:bob", "text": "wire funds" }).to_string(),
            ))
            .unwrap();
        let (scode, _) = read_json(app.clone().oneshot(spoof).await.unwrap()).await;
        assert_eq!(scode, StatusCode::FORBIDDEN);

        // 3. Cross-org reply_to with wrong position (acme:charlie replying to prior-1) MUST fail (AND, not OR)
        let bad_reply = Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", "Bearer nt-tok")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "msg_id": "m-bad-reply",
                    "from": "acme:charlie",
                    "to": "beta:alice",
                    "reply_to": "prior-1",
                    "text": "hijack"
                })
                .to_string(),
            ))
            .unwrap();
        let (brcode, _) = read_json(app.clone().oneshot(bad_reply).await.unwrap()).await;
        assert_eq!(brcode, StatusCode::FORBIDDEN);

        // 4. Exact matching reply_to (acme:bob -> beta:alice) succeeds
        let ok_reply = Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("authorization", "Bearer nt-tok")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "msg_id": "m-ok-reply",
                    "from": "acme:bob",
                    "to": "beta:alice",
                    "reply_to": "prior-1",
                    "text": "replying"
                })
                .to_string(),
            ))
            .unwrap();
        let (orcode, orbody) = read_json(app.clone().oneshot(ok_reply).await.unwrap()).await;
        assert_eq!(orcode, StatusCode::ACCEPTED);
        assert_eq!(orbody["authority"], "reply");

        // 5. ?wait=NaN does not panic
        let nan_req = Request::builder()
            .method("GET")
            .uri("/v1/coord?org=acme&after=0&wait=NaN")
            .header("authorization", format!("Bearer {tok}"))
            .body(Body::empty())
            .unwrap();
        let (ncode, _) = read_json(app.clone().oneshot(nan_req).await.unwrap()).await;
        assert_eq!(ncode, StatusCode::OK);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn enroll_validates_consent_tiers_and_batch_enforces_raw_consent() {
        let (st, tok, tmp) = test_state();
        let app = build_coord_router(Arc::clone(&st));

        // Create invite allowing raw for acme, typed-only for beta
        let inv_req = Request::builder()
            .method("POST")
            .uri("/v1/invites")
            .header("authorization", format!("Bearer {tok}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "orgs": ["acme"],
                    "raw_allowed": [],
                    "person": "alice"
                })
                .to_string(),
            ))
            .unwrap();
        let (icode, ibody) = read_json(app.clone().oneshot(inv_req).await.unwrap()).await;
        assert_eq!(icode, StatusCode::OK);
        let code_typed_only = ibody["code"].as_str().unwrap().to_string();

        // 1. Empty consent MUST fail 400 and NOT burn the invite
        let bad_empty = Request::builder()
            .method("POST")
            .uri("/v1/enroll")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "code": code_typed_only,
                    "machine_id": "m_typed",
                    "pubkey": "ssh-ed25519 AAAA_TYPED",
                    "consent": {}
                })
                .to_string(),
            ))
            .unwrap();
        let (c1, _) = read_json(app.clone().oneshot(bad_empty).await.unwrap()).await;
        assert_eq!(c1, StatusCode::BAD_REQUEST);

        // 2. Escalating to raw when invite does not allow raw MUST fail 403 and NOT burn invite
        let bad_raw = Request::builder()
            .method("POST")
            .uri("/v1/enroll")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "code": code_typed_only,
                    "machine_id": "m_typed",
                    "pubkey": "ssh-ed25519 AAAA_TYPED",
                    "consent": { "acme": { "tiers": ["typed", "raw"], "terms": "v1" } }
                })
                .to_string(),
            ))
            .unwrap();
        let (c2, _) = read_json(app.clone().oneshot(bad_raw).await.unwrap()).await;
        assert_eq!(c2, StatusCode::FORBIDDEN);

        // 3. Valid typed-only consent succeeds and sets raw_orgs = []
        let ok_typed = Request::builder()
            .method("POST")
            .uri("/v1/enroll")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "code": code_typed_only,
                    "machine_id": "m_typed",
                    "pubkey": "ssh-ed25519 AAAA_TYPED",
                    "consent": { "acme": { "tiers": ["typed"], "terms": "v1" } }
                })
                .to_string(),
            ))
            .unwrap();
        let (c3, b3) = read_json(app.clone().oneshot(ok_typed).await.unwrap()).await;
        assert_eq!(c3, StatusCode::OK);
        assert_eq!(b3["raw_orgs"], json!([]));

        // 4. Invite offering raw_allowed=["acme"] where client chooses typed-only MUST store raw_orgs=[]
        let inv2_req = Request::builder()
            .method("POST")
            .uri("/v1/invites")
            .header("authorization", format!("Bearer {tok}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "orgs": ["acme"],
                    "raw_allowed": ["acme"],
                    "person": "bob"
                })
                .to_string(),
            ))
            .unwrap();
        let (_, i2body) = read_json(app.clone().oneshot(inv2_req).await.unwrap()).await;
        let code_raw_opt = i2body["code"].as_str().unwrap().to_string();

        let opt_out = Request::builder()
            .method("POST")
            .uri("/v1/enroll")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "code": code_raw_opt,
                    "machine_id": "m_optout",
                    "pubkey": "ssh-ed25519 AAAA_OPTOUT",
                    "consent": { "acme": { "tiers": ["typed"], "terms": "v1" } }
                })
                .to_string(),
            ))
            .unwrap();
        let (c4, b4) = read_json(app.clone().oneshot(opt_out).await.unwrap()).await;
        assert_eq!(c4, StatusCode::OK);
        assert_eq!(b4["raw_orgs"], json!([]));

        // 5. Invite offering raw_allowed=["acme"] where client opts into raw stores raw_orgs=["acme"]
        let inv3_req = Request::builder()
            .method("POST")
            .uri("/v1/invites")
            .header("authorization", format!("Bearer {tok}"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "orgs": ["acme"],
                    "raw_allowed": ["acme"],
                    "person": "carol"
                })
                .to_string(),
            ))
            .unwrap();
        let (_, i3body) = read_json(app.clone().oneshot(inv3_req).await.unwrap()).await;
        let code_raw_in = i3body["code"].as_str().unwrap().to_string();

        let opt_in = Request::builder()
            .method("POST")
            .uri("/v1/enroll")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "code": code_raw_in,
                    "machine_id": "m_raw",
                    "pubkey": "ssh-ed25519 AAAA_RAW",
                    "consent": { "acme": { "tiers": ["typed", "raw"], "terms": "v1" } }
                })
                .to_string(),
            ))
            .unwrap();
        let (c5, b5) = read_json(app.clone().oneshot(opt_in).await.unwrap()).await;
        assert_eq!(c5, StatusCode::OK);
        assert_eq!(b5["raw_orgs"], json!(["acme"]));

        // Mint bearer tokens for m_optout (no raw consent) and m_raw (raw consented)
        {
            let conn = st.db.lock().unwrap();
            conn.execute(
                "INSERT INTO tokens (token_sha, machine_id, expires) VALUES (?1, 'm_optout', ?2)",
                params![sha256_hex(b"tok-optout"), now_epoch() + 3600.0],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO tokens (token_sha, machine_id, expires) VALUES (?1, 'm_raw', ?2)",
                params![sha256_hex(b"tok-raw"), now_epoch() + 3600.0],
            )
            .unwrap();
        }

        // 6. Unconsented machine sending transcript_record, blob, and hook_record with raw:
        //    transcript_record + blob MUST be rejected; hook_record MUST have raw stripped.
        let batch_denied = Request::builder()
            .method("POST")
            .uri("/v1/batches")
            .header("authorization", "Bearer tok-optout")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "batch_id": "b-raw-check-1",
                    "machine_id": "m_optout",
                    "records": [
                        { "type": "transcript_record", "data": { "org_id": "acme", "record_id": "tr-1", "raw": "secret transcript" } },
                        { "type": "blob", "data": { "org_id": "acme", "sha256": "deadbeef", "raw": "secret blob" } },
                        { "type": "hook_record", "data": { "org_id": "acme", "record_id": "hk-1", "raw": "strip-me" } }
                    ]
                })
                .to_string(),
            ))
            .unwrap();
        let (bcode1, bbody1) = read_json(app.clone().oneshot(batch_denied).await.unwrap()).await;
        assert_eq!(bcode1, StatusCode::ACCEPTED);
        assert_eq!(bbody1["accepted"], 1);
        assert_eq!(bbody1["rejected"].as_array().unwrap().len(), 2);
        {
            let conn = st.db.lock().unwrap();
            let raw_cnt: i64 = conn
                .query_row(
                    "SELECT count(*) FROM records WHERE record_type IN ('transcript_record', 'blob')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(raw_cnt, 0);
            let hk_body: String = conn
                .query_row(
                    "SELECT body FROM records WHERE record_type = 'hook_record' AND record_id = 'hk-1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let hk_val: Value = serde_json::from_str(&hk_body).unwrap();
            assert_eq!(hk_val["raw"], "");
        }

        // 7. Raw-consented machine sending transcript_record and blob succeeds
        let batch_allowed = Request::builder()
            .method("POST")
            .uri("/v1/batches")
            .header("authorization", "Bearer tok-raw")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "batch_id": "b-raw-check-2",
                    "machine_id": "m_raw",
                    "records": [
                        { "type": "transcript_record", "data": { "org_id": "acme", "record_id": "tr-2", "raw": "ok transcript" } },
                        { "type": "blob", "data": { "org_id": "acme", "sha256": "cafebabe", "raw": "ok blob" } }
                    ]
                })
                .to_string(),
            ))
            .unwrap();
        let (bcode2, bbody2) = read_json(app.clone().oneshot(batch_allowed).await.unwrap()).await;
        assert_eq!(bcode2, StatusCode::ACCEPTED);
        assert_eq!(bbody2["accepted"], 2);
        assert_eq!(bbody2["rejected"].as_array().unwrap().len(), 0);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn check_holder_session_allows_empty_or_pane_bound_local_holder_and_blocks_others() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(DDL).unwrap();
        let now = now_epoch();
        conn.execute(
            "INSERT INTO presence (machine_id, org, position, pane, session_id, state, kind, updated)
             VALUES (?1, 'acme', 'ops_keeper', 'w1:p2', 'sess-live', 'done', 'agent', ?2)",
            params!["m1", now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO presence (machine_id, org, position, pane, session_id, state, kind, updated)
             VALUES (?1, 'acme', 'fresh_keeper', 'w1:p3', 'pane:w1:p3', 'done', 'agent', ?2)",
            params!["m1", now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO presence (machine_id, org, position, pane, session_id, state, kind, updated)
             VALUES (?1, 'acme', 'founder', '', '', 'human', 'human', ?2)",
            params!["m1", now],
        )
        .unwrap();

        // Exact match and empty-session local holder succeed
        assert!(check_holder_session(&conn, "m1", "acme", "ops_keeper", "sess-live").is_ok());
        assert!(check_holder_session(&conn, "m1", "acme", "ops_keeper", "").is_ok());
        // Pane-bound presence succeeds for both empty and stale registry session on the holder machine
        assert!(check_holder_session(&conn, "m1", "acme", "fresh_keeper", "").is_ok());
        assert!(check_holder_session(&conn, "m1", "acme", "fresh_keeper", "sess-stale").is_ok());
        // Mismatched session against a canonical live session is still denied
        let err_mismatch = check_holder_session(&conn, "m1", "acme", "ops_keeper", "sess-other").unwrap_err();
        assert_eq!(err_mismatch.0, StatusCode::FORBIDDEN);
        // Different machine is denied even with empty session
        let err_machine = check_holder_session(&conn, "m2", "acme", "fresh_keeper", "").unwrap_err();
        assert_eq!(err_machine.0, StatusCode::FORBIDDEN);
        // Human inbox stays denied
        let err_human = check_holder_session(&conn, "m1", "acme", "founder", "").unwrap_err();
        assert_eq!(err_human.0, StatusCode::FORBIDDEN);
    }
}
