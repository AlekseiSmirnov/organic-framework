//! Event Store v2 per-org SQLite (`stores/<org>.db`) + strict table-driven decision engine.
//!
//! Zero Lua on the server:
//! - Single initialized `Arc<Mutex<Connection>>` per org (WAL + DDL executed ONCE, zero per-call DDL contention).
//! - Pins `(package, object)` on every stream (prevents cross-object state confusion).
//! - Requires `package`, `object`, `transition`, mandatory `actor_role` RBAC, and `cur_state.is_none()` on creation.
//! - Orders timeline by UUIDv7 primary key `id DESC` (index scan, deterministic sub-ms order).

use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use rusqlite::{params, Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

#[derive(Debug, Clone, Deserialize)]
pub struct DecideRequest {
    pub org: String,
    pub stream_id: String,
    pub kind: String,
    pub actor: String,
    #[serde(default)]
    pub actor_role: Option<String>,
    #[serde(default)]
    pub expected_version: Option<i64>,
    #[serde(default)]
    pub transition: Option<String>,
    #[serde(default)]
    pub object: Option<String>,
    #[serde(default)]
    pub package: Option<String>,
    #[serde(default)]
    pub payload: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct DecideOutcome {
    pub accepted: bool,
    pub event_id: Option<String>,
    pub version: i64,
    pub state: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TransitionRule {
    pub from: Vec<String>,
    pub to: String,
    pub by: Vec<String>,
}

#[derive(Debug, Default, Clone)]
pub struct OrgRules {
    pub transitions: HashMap<(String, String, String), TransitionRule>,
}

impl OrgRules {
    pub fn from_lock(lock: &Value) -> Self {
        let mut out = Self::default();
        let Some(pkgs) = lock.as_object() else { return out };
        for (pkg, entry) in pkgs {
            let Some(objs) = entry.get("objects").and_then(|v| v.as_object()) else { continue };
            for (obj_name, obj) in objs {
                let Some(trs) = obj.get("transitions").and_then(|v| v.as_object()) else { continue };
                for (tname, tval) in trs {
                    let from = tval
                        .get("from")
                        .and_then(|v| v.as_array())
                        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                        .unwrap_or_default();
                    let to = tval.get("to").and_then(|v| v.as_str()).unwrap_or("same").to_string();
                    let by = tval
                        .get("by")
                        .and_then(|v| v.as_array())
                        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                        .unwrap_or_default();
                    out.transitions.insert(
                        (pkg.clone(), obj_name.clone(), tname.clone()),
                        TransitionRule { from, to, by },
                    );
                }
            }
        }
        out
    }
}

pub struct StoreDir {
    root: PathBuf,
    conns: Mutex<HashMap<String, Arc<Mutex<Connection>>>>,
}

impl StoreDir {
    pub fn new(state_dir: &Path) -> Result<Self> {
        let root = state_dir.join("stores");
        fs::create_dir_all(&root)?;
        Ok(Self {
            root,
            conns: Mutex::new(HashMap::new()),
        })
    }

    /// Open and initialize an org's SQLite connection ONCE, returning a cached mutex handle.
    pub fn conn_for_org(&self, org: &str) -> Result<Arc<Mutex<Connection>>> {
        if org.is_empty() || !org.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            return Err(anyhow!("invalid org name: {org:?}"));
        }
        let mut map = self.conns.lock().unwrap();
        if let Some(existing) = map.get(org) {
            return Ok(Arc::clone(existing));
        }
        let db = self.root.join(format!("{org}.db"));
        let conn = Connection::open(&db).with_context(|| format!("opening {}", db.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA busy_timeout=5000;
             CREATE TABLE IF NOT EXISTS streams (
               stream_id TEXT PRIMARY KEY,
               version   INTEGER NOT NULL DEFAULT 0,
               state     TEXT,
               package   TEXT,
               object    TEXT
             );
             CREATE TABLE IF NOT EXISTS events (
               id         TEXT PRIMARY KEY,
               ts         TEXT NOT NULL,
               org        TEXT NOT NULL,
               stream_id  TEXT NOT NULL,
               version    INTEGER NOT NULL,
               kind       TEXT NOT NULL,
               actor      TEXT NOT NULL,
               payload    TEXT NOT NULL,
               UNIQUE(stream_id, version)
             );
             CREATE INDEX IF NOT EXISTS idx_events_stream ON events(stream_id, version);",
        )?;
        // Safe schema upgrade for existing DBs created before (package, object) stream pinning
        let existing_cols: std::collections::HashSet<String> = {
            let mut stmt = conn.prepare("PRAGMA table_info(streams)")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
            rows.filter_map(|r| r.ok()).collect()
        };
        if !existing_cols.contains("package") {
            conn.execute("ALTER TABLE streams ADD COLUMN package TEXT", [])?;
        }
        if !existing_cols.contains("object") {
            conn.execute("ALTER TABLE streams ADD COLUMN object TEXT", [])?;
        }
        let handle = Arc::new(Mutex::new(conn));
        map.insert(org.to_string(), Arc::clone(&handle));
        Ok(handle)
    }

    pub fn decide(&self, req: &DecideRequest, rules: Option<&OrgRules>) -> Result<DecideOutcome> {
        let conn_arc = self.conn_for_org(&req.org)?;
        let mut conn = conn_arc.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let (cur_ver, cur_state, cur_pkg, cur_obj): (i64, Option<String>, Option<String>, Option<String>) =
            match tx.query_row(
                "SELECT version, state, package, object FROM streams WHERE stream_id = ?1",
                params![req.stream_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            ) {
                Ok(v) => v,
                Err(rusqlite::Error::QueryReturnedNoRows) => (0, None, None, None),
                Err(e) => return Err(e.into()),
            };

        if let Some(exp) = req.expected_version {
            if exp != cur_ver {
                return Ok(DecideOutcome {
                    accepted: false,
                    event_id: None,
                    version: cur_ver,
                    state: cur_state,
                    reason: Some(format!("version conflict: expected {exp}, actual {cur_ver}")),
                });
            }
        }

        // Every /v2/decide call MUST name a valid locked (package, object, transition)
        let (Some(pkg), Some(obj), Some(tname)) = (
            req.package.as_deref(),
            req.object.as_deref(),
            req.transition.as_deref(),
        ) else {
            return Ok(DecideOutcome {
                accepted: false,
                event_id: None,
                version: cur_ver,
                state: cur_state,
                reason: Some("decision requires package, object, and transition".into()),
            });
        };

        // Prevent cross-object stream confusion: once a stream is pinned to (pkg, obj), refuse any other type!
        if let (Some(ref pp), Some(ref po)) = (&cur_pkg, &cur_obj) {
            if pp != pkg || po != obj {
                let msg = format!("stream pinned to {pp}.{po}, cannot apply {pkg}.{obj}.{tname}");
                return Ok(DecideOutcome {
                    accepted: false,
                    event_id: None,
                    version: cur_ver,
                    state: cur_state,
                    reason: Some(msg),
                });
            }
        }

        let Some(org_rules) = rules else {
            return Ok(DecideOutcome {
                accepted: false,
                event_id: None,
                version: cur_ver,
                state: cur_state,
                reason: Some(format!("no locked transition rules loaded for org {:?}", req.org)),
            });
        };
        let key = (pkg.to_string(), obj.to_string(), tname.to_string());
        let Some(rule) = org_rules.transitions.get(&key) else {
            return Ok(DecideOutcome {
                accepted: false,
                event_id: None,
                version: cur_ver,
                state: cur_state,
                reason: Some(format!("unknown transition {pkg}.{obj}.{tname}")),
            });
        };

        if rule.from.is_empty() {
            if cur_state.is_some() {
                return Ok(DecideOutcome {
                    accepted: false,
                    event_id: None,
                    version: cur_ver,
                    state: cur_state,
                    reason: Some(format!("creation transition {tname} cannot run on existing stream")),
                });
            }
        } else {
            match cur_state.as_deref() {
                Some(s) if rule.from.iter().any(|f| f == s) => {}
                other => {
                    let msg = format!("transition {tname} disallowed from state {other:?}");
                    return Ok(DecideOutcome {
                        accepted: false,
                        event_id: None,
                        version: cur_ver,
                        state: cur_state,
                        reason: Some(msg),
                    });
                }
            }
        }

        if !rule.by.is_empty() {
            match req.actor_role.as_deref() {
                Some(role) if rule.by.iter().any(|r| r == role) => {}
                other => {
                    let msg = format!("role {other:?} may not perform {tname} (allowed: {:?})", rule.by);
                    return Ok(DecideOutcome {
                        accepted: false,
                        event_id: None,
                        version: cur_ver,
                        state: cur_state,
                        reason: Some(msg),
                    });
                }
            }
        }

        let next_state = if rule.to == "same" { cur_state.clone() } else { Some(rule.to.clone()) };
        let new_ver = cur_ver + 1;
        let event_id = Uuid::now_v7().to_string();
        let ts = Utc::now().to_rfc3339();
        let payload_str = serde_json::to_string(&req.payload)?;

        tx.execute(
            "INSERT INTO streams(stream_id, version, state, package, object) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(stream_id) DO UPDATE SET version = excluded.version, state = excluded.state",
            params![req.stream_id, new_ver, next_state, pkg, obj],
        )?;
        tx.execute(
            "INSERT INTO events(id, ts, org, stream_id, version, kind, actor, payload)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![event_id, ts, req.org, req.stream_id, new_ver, req.kind, req.actor, payload_str],
        )?;
        tx.commit()?;

        Ok(DecideOutcome {
            accepted: true,
            event_id: Some(event_id),
            version: new_ver,
            state: next_state,
            reason: None,
        })
    }

    pub fn list_events(&self, org: &str, limit: i64) -> Result<Vec<Value>> {
        let conn_arc = self.conn_for_org(org)?;
        let conn = conn_arc.lock().unwrap();
        // Order by UUIDv7 primary key `id DESC` (PK index scan, deterministic sub-ms ordering)
        let mut stmt = conn.prepare(
            "SELECT id, ts, org, stream_id, version, kind, actor, payload
             FROM events ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit.clamp(1, 5000)], |r| {
            let payload_raw: String = r.get(7)?;
            let payload: Value = serde_json::from_str(&payload_raw).unwrap_or_else(|_| json!({}));
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "ts": r.get::<_, String>(1)?,
                "org": r.get::<_, String>(2)?,
                "stream_id": r.get::<_, String>(3)?,
                "version": r.get::<_, i64>(4)?,
                "kind": r.get::<_, String>(5)?,
                "actor": r.get::<_, String>(6)?,
                "payload": payload,
            }))
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    pub fn record_hook_verdict(&self, org: &str, actor: &str, session: &str, verdict: &Value) -> Result<String> {
        let conn_arc = self.conn_for_org(org)?;
        let mut conn = conn_arc.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stream_id = format!("hook:{}", if session.is_empty() { actor } else { session });
        let cur_ver: i64 = match tx.query_row(
            "SELECT version FROM streams WHERE stream_id = ?1",
            params![stream_id],
            |r| r.get(0),
        ) {
            Ok(v) => v,
            Err(rusqlite::Error::QueryReturnedNoRows) => 0,
            Err(e) => return Err(e.into()),
        };
        let new_ver = cur_ver + 1;
        let id = Uuid::now_v7().to_string();
        let ts = Utc::now().to_rfc3339();
        tx.execute(
            "INSERT INTO streams(stream_id, version, state, package, object) VALUES (?1, ?2, NULL, 'hook', 'verdict')
             ON CONFLICT(stream_id) DO UPDATE SET version = excluded.version",
            params![stream_id, new_ver],
        )?;
        tx.execute(
            "INSERT INTO events(id, ts, org, stream_id, version, kind, actor, payload)
             VALUES (?1, ?2, ?3, ?4, ?5, 'of.hook_verdict', ?6, ?7)",
            params![id, ts, org, stream_id, new_ver, actor, serde_json::to_string(verdict)?],
        )?;
        tx.commit()?;
        Ok(id)
    }

    pub fn record_audit_event(
        &self,
        org: &str,
        stream_id: &str,
        kind: &str,
        actor: &str,
        payload: &Value,
    ) -> Result<String> {
        let conn_arc = self.conn_for_org(org)?;
        let mut conn = conn_arc.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let cur_ver: i64 = match tx.query_row(
            "SELECT version FROM streams WHERE stream_id = ?1",
            params![stream_id],
            |r| r.get(0),
        ) {
            Ok(v) => v,
            Err(rusqlite::Error::QueryReturnedNoRows) => 0,
            Err(e) => return Err(e.into()),
        };
        let new_ver = cur_ver + 1;
        let id = Uuid::now_v7().to_string();
        let ts = Utc::now().to_rfc3339();
        tx.execute(
            "INSERT INTO streams(stream_id, version, state, package, object) VALUES (?1, ?2, NULL, 'door', 'audit')
             ON CONFLICT(stream_id) DO UPDATE SET version = excluded.version",
            params![stream_id, new_ver],
        )?;
        tx.execute(
            "INSERT INTO events(id, ts, org, stream_id, version, kind, actor, payload)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![id, ts, org, stream_id, new_ver, kind, actor, serde_json::to_string(payload)?],
        )?;
        tx.commit()?;
        Ok(id)
    }

    pub fn causal_timeline(&self, org: &str, limit: i64) -> Result<Vec<Value>> {
        self.list_events(org, limit)
    }
}
