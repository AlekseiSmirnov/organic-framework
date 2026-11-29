//! Built-in read-only Studio dashboard & JSON API served directly by `of-supervisor` (`of-rs up`).
//!
//! 100% zero-opinion, zero external frontend assets, Bearer-token authenticated (header or `?token=`).
//! Replaces heavy standalone web UI processes with a single embedded HTML page + SQLite RO queries.

use crate::supervisor::SupervisorState;
use axum::{
    extract::{Path as AxumPath, Query, State},
    http::{
        header::{AUTHORIZATION, CONTENT_TYPE},
        HeaderMap, StatusCode, Uri,
    },
    response::{Html, IntoResponse, Response},
    Json,
};
use of_lua_core::{locked_package_dir, safe_join_rel};
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct MountedWebapp {
    pub name: String,
    pub package: String,
    pub mount: String,
    pub pkg_dir: PathBuf,
    pub web_dir_rel: String,
    pub index: String,
    pub locked_files: HashMap<String, String>,
}

/// Discover every Bench package `webapp` declared in `Benchfile.lock` (100% package-agnostic).
pub fn discover_webapps(project: &Path, lock: &Value) -> Vec<MountedWebapp> {
    let mut out = Vec::new();
    let Some(pkgs) = lock.as_object() else {
        return out;
    };
    for (pkg, entry) in pkgs {
        let Some(arr) = entry.get("webapps").and_then(|v| v.as_array()) else {
            continue;
        };
        let Ok(pkg_dir) = locked_package_dir(project, lock, pkg) else {
            continue;
        };
        let locked_files: HashMap<String, String> = entry
            .get("files")
            .and_then(|v| v.as_object())
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        for w in arr {
            let name = w.get("name").and_then(|v| v.as_str()).unwrap_or(pkg).to_string();
            let mount = w
                .get("mount")
                .and_then(|v| v.as_str())
                .unwrap_or("/ui")
                .trim_end_matches('/')
                .to_string();
            let web_dir_rel = w
                .get("dir")
                .and_then(|v| v.as_str())
                .unwrap_or("web")
                .trim_matches('/')
                .to_string();
            let index = w
                .get("index")
                .and_then(|v| v.as_str())
                .unwrap_or("index.html")
                .to_string();
            out.push(MountedWebapp {
                name,
                package: pkg.clone(),
                mount,
                pkg_dir: pkg_dir.clone(),
                web_dir_rel,
                index,
                locked_files: locked_files.clone(),
            });
        }
    }
    out
}

fn content_type_for(rel: &str) -> &'static str {
    match rel.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "ico" => "image/x-icon",
        "wasm" => "application/wasm",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn sha256_prefixed(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("sha256:{}", hex::encode(h.finalize()))
}

fn find_webapp_for_uri<'a>(webapps: &'a [MountedWebapp], uri_path: &str) -> Option<&'a MountedWebapp> {
    webapps.iter().find(|w| {
        uri_path == w.mount
            || uri_path == format!("{}/", w.mount)
            || uri_path.starts_with(&format!("{}/", w.mount))
    })
}

fn serve_locked_file(app: &MountedWebapp, sub_rel: &str) -> Response {
    let cleaned = sub_rel.trim_start_matches('/');
    let rel_in_pkg = if cleaned.is_empty() {
        format!("{}/{}", app.web_dir_rel, app.index)
    } else {
        format!("{}/{}", app.web_dir_rel, cleaned)
    };
    let Some(expected_digest) = app.locked_files.get(&rel_in_pkg) else {
        return (StatusCode::NOT_FOUND, "not found in locked Bench package").into_response();
    };
    let Ok(full_path) = safe_join_rel(&app.pkg_dir, &rel_in_pkg) else {
        return (StatusCode::FORBIDDEN, "invalid asset path").into_response();
    };
    let Ok(bytes) = fs::read(&full_path) else {
        return (StatusCode::NOT_FOUND, "asset missing").into_response();
    };
    let actual = sha256_prefixed(&bytes);
    if actual != *expected_digest && format!("sha256:{actual}") != *expected_digest && actual.trim_start_matches("sha256:") != expected_digest.trim_start_matches("sha256:") {
        return (StatusCode::CONFLICT, "asset digest drift detected; run `of-rs bench install`").into_response();
    }
    let ct = content_type_for(&rel_in_pkg);
    ([(CONTENT_TYPE, ct)], bytes).into_response()
}

pub async fn webapp_index(
    State(st): State<Arc<SupervisorState>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    uri: Uri,
) -> Response {
    if !authorized(&headers, &q, &st.auth_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Html("<h1>401 Unauthorized</h1><p>Pass <code>?token=&lt;org-token&gt;</code> or <code>Authorization: Bearer &lt;token&gt;</code>.</p>"),
        )
            .into_response();
    }
    let Some(app) = find_webapp_for_uri(&st.webapps, uri.path()) else {
        return (StatusCode::NOT_FOUND, "no Bench webapp mounted here").into_response();
    };
    serve_locked_file(app, "")
}

pub async fn webapp_asset(
    State(st): State<Arc<SupervisorState>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    uri: Uri,
    AxumPath(asset): AxumPath<String>,
) -> Response {
    if !authorized(&headers, &q, &st.auth_token) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let Some(app) = find_webapp_for_uri(&st.webapps, uri.path()) else {
        return (StatusCode::NOT_FOUND, "no Bench webapp mounted here").into_response();
    };
    serve_locked_file(app, &asset)
}

#[derive(Deserialize, Default)]
pub struct AuthQuery {
    pub token: Option<String>,
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn authorized(headers: &HeaderMap, query: &AuthQuery, expected: &str) -> bool {
    if let Some(val) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        if let Some(tok) = val.strip_prefix("Bearer ") {
            if ct_eq(tok.as_bytes(), expected.as_bytes()) {
                return true;
            }
        }
    }
    if let Some(ref tok) = query.token {
        if ct_eq(tok.as_bytes(), expected.as_bytes()) {
            return true;
        }
    }
    false
}

fn open_ro(path: &Path) -> Option<Connection> {
    if !path.is_file() {
        return None;
    }
    if let Ok(c) = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        let _ = c.busy_timeout(Duration::from_secs(2));
        if c.execute_batch("PRAGMA query_only = 1;").is_ok() {
            return Some(c);
        }
    }
    let uri = format!("file:{}?mode=ro&immutable=1", path.display());
    let c = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .ok()?;
    let _ = c.execute_batch("PRAGMA query_only = 1;");
    Some(c)
}

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn collect_asks(state_dir: &Path, org: &str) -> Value {
    let Some(conn) = open_ro(&state_dir.join("of.db")) else {
        return json!({ "open": [], "groups": [] });
    };
    let mut open = Vec::new();
    let mut org_ask_pos: HashMap<String, String> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT event_id, ts, COALESCE(org,''), COALESCE(position,''), COALESCE(kind,''), \
         COALESCE(state,''), COALESCE(to_,''), COALESCE(text,''), \
         COALESCE(json_extract(ask, '$.ref'), substr(event_id, -8)), \
         COALESCE(json_extract(ask, '$.options'), '[]') \
         FROM view_asks WHERE state IN ('open','escalated','claimed') AND COALESCE(org,'') = ?1 \
         ORDER BY ts ASC LIMIT 200",
    ) {
        if let Ok(iter) = stmt.query_map(rusqlite::params![org], |r| {
            let eid: String = r.get(0)?;
            let pos: String = r.get(3)?;
            let opts_s: String = r.get(9)?;
            let opts: Value = serde_json::from_str(&opts_s).unwrap_or_else(|_| json!([]));
            Ok((
                eid.clone(),
                pos.clone(),
                json!({
                    "event_id": eid,
                    "ts": r.get::<_, String>(1)?,
                    "org": r.get::<_, String>(2)?,
                    "position": pos,
                    "kind": r.get::<_, String>(4)?,
                    "state": r.get::<_, String>(5)?,
                    "to": r.get::<_, String>(6)?,
                    "text": r.get::<_, String>(7)?,
                    "ref": r.get::<_, String>(8)?,
                    "options": opts,
                }),
            ))
        }) {
            for (eid, pos, card) in iter.flatten() {
                org_ask_pos.insert(eid, pos);
                open.push(card);
            }
        }
    }
    let mut groups = Vec::new();
    if !org_ask_pos.is_empty() {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT n, since, kind, text, who, ask_ids FROM view_ask_groups ORDER BY n LIMIT 100",
        ) {
            if let Ok(iter) = stmt.query_map([], |r| {
                let ids_s: String = r.get(5)?;
                let ids_val = serde_json::from_str::<Value>(&ids_s).unwrap_or_else(|_| json!([]));
                let mut scoped_ids: Vec<Value> = Vec::new();
                let mut scoped_who: Vec<String> = Vec::new();
                for id in ids_val.as_array().into_iter().flatten() {
                    if let Some(s) = id.as_str() {
                        if let Some(pos) = org_ask_pos.get(s) {
                            scoped_ids.push(id.clone());
                            if !pos.is_empty() && !scoped_who.contains(pos) {
                                scoped_who.push(pos.clone());
                            }
                        }
                    }
                }
                if scoped_ids.is_empty() {
                    return Ok(None);
                }
                Ok(Some(json!({
                    "n": r.get::<_, i64>(0)?,
                    "since": r.get::<_, String>(1)?,
                    "kind": r.get::<_, String>(2)?,
                    "text": r.get::<_, String>(3)?,
                    "who": scoped_who,
                    "ask_ids": scoped_ids,
                })))
            }) {
                groups = iter.flatten().flatten().collect();
            }
        }
    }
    json!({ "open": open, "groups": groups })
}

fn collect_who(project: &Path, org: &str, state_dir: &Path) -> Value {
    let lock_raw = fs::read_to_string(project.join("Benchfile.lock")).unwrap_or_default();
    let lock_doc: Value = serde_json::from_str(&lock_raw).unwrap_or(Value::Null);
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

    let mut presence: HashMap<String, (String, String)> = HashMap::new();
    if let Some(sconn) = open_ro(&state_dir.join("server").join("server.db")) {
        let cutoff = now_epoch() - 180.0;
        if let Ok(mut stmt) = sconn.prepare(
            "SELECT position, state, COALESCE(pane,'') FROM presence WHERE org = ?1 AND updated > ?2",
        ) {
            if let Ok(iter) = stmt.query_map(rusqlite::params![org, cutoff], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            }) {
                for (pos, st, pane) in iter.flatten() {
                    presence.insert(pos, (pane, st));
                }
            }
        }
    }

    let mut declared: HashMap<String, (String, String)> = HashMap::new();
    if let Some(conn) = open_ro(&state_dir.join("of.db")) {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT position, COALESCE(json_extract(payload, '$.state'),''), \
             COALESCE(json_extract(payload, '$.waiting_on'), json_extract(payload, '$.on'), '') \
             FROM event WHERE name = 'of.state_declared' AND position IS NOT NULL AND COALESCE(org,'') = ?1 ORDER BY rowid ASC",
        ) {
            if let Ok(iter) = stmt.query_map(rusqlite::params![org], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            }) {
                for (pos, st, on) in iter.flatten() {
                    declared.insert(pos, (st, on));
                }
            }
        }
    }

    let mut rows = Vec::new();
    let mut items: Vec<(String, &Value)> = Vec::new();
    if let Some(Value::Array(arr)) = positions_val {
        for v in arr {
            if let Some(n) = v.get("name").and_then(|x| x.as_str()) {
                items.push((n.to_string(), v));
            }
        }
    } else if let Some(Value::Object(map)) = positions_val {
        for (k, v) in map {
            let n = v.get("name").and_then(|x| x.as_str()).unwrap_or(k).to_string();
            items.push((n, v));
        }
    }
    items.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, v) in items {
        let status = v.get("status").and_then(|x| x.as_str()).unwrap_or("active");
        if status == "finished" {
            continue;
        }
        let (pane, pstate) = presence.get(&name).cloned().unwrap_or_default();
        let (dstate, won) = declared
            .get(&name)
            .cloned()
            .unwrap_or_else(|| (pstate, String::new()));
        rows.push(json!({
            "name": name,
            "unit": v.get("unit").and_then(|x| x.as_str()).unwrap_or(""),
            "system": v.get("system").and_then(|x| x.as_str()).unwrap_or(""),
            "status": status,
            "state": dstate,
            "waiting_on": won,
            "pane": pane,
            "summary": v.get("summary").and_then(|x| x.as_str()).unwrap_or(""),
        }));
    }
    json!({ "org": org, "live_presence": presence.len(), "positions": rows })
}

fn collect_health(state_dir: &Path) -> Value {
    let now = now_epoch();
    let mut hb_age: Option<f64> = None;
    let mut folds = Vec::new();
    let mut top_rowid: i64 = 0;

    if let Some(conn) = open_ro(&state_dir.join("of.db")) {
        top_rowid = conn
            .query_row("SELECT COALESCE(MAX(rowid), 0) FROM event", [], |r| r.get(0))
            .unwrap_or(0);
        if let Ok(s) = conn.query_row(
            "SELECT value FROM listener_meta WHERE key = 'heartbeat'",
            [],
            |r| r.get::<_, String>(0),
        ) {
            if let Ok(t) = s.parse::<f64>() {
                hb_age = Some((now - t).max(0.0));
            }
        }
        if let Ok(mut stmt) =
            conn.prepare("SELECT view, version, cursor, at FROM view_fold_meta ORDER BY view")
        {
            if let Ok(iter) = stmt.query_map([], |r| {
                Ok(json!({
                    "view": r.get::<_, String>(0)?,
                    "version": r.get::<_, String>(1)?,
                    "cursor": r.get::<_, i64>(2)?,
                    "at": r.get::<_, f64>(3)?,
                }))
            }) {
                folds = iter.flatten().collect();
            }
        }
    }

    let relay_hb: Value = fs::read_to_string(state_dir.join("relay-heartbeat.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
    let views_seq: u64 = fs::read_to_string(state_dir.join("views.seq"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);

    json!({
        "top_rowid": top_rowid,
        "views_seq": views_seq,
        "listener_heartbeat_age_s": hb_age,
        "listener_fresh": hb_age.map(|a| a < 120.0).unwrap_or(false),
        "relay_heartbeat": relay_hb,
        "folds": folds,
    })
}

fn state_dir_of(st: &SupervisorState) -> PathBuf {
    st.state_dir.clone()
}

pub async fn api_overview(
    State(st): State<Arc<SupervisorState>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> impl IntoResponse {
    if !authorized(&headers, &q, &st.auth_token) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" })));
    }
    let sd = state_dir_of(&st);
    let proj = st.project.clone();
    let org = st.org.clone();
    let doors = st.active_doors.clone();
    let stores = Arc::clone(&st.stores);
    let body = tokio::task::spawn_blocking(move || {
        let asks = collect_asks(&sd, &org);
        let who = collect_who(&proj, &org, &sd);
        let health = collect_health(&sd);
        let recent_events = stores.causal_timeline(&org, 40).unwrap_or_default();
        json!({
            "org": org,
            "doors": doors,
            "asks": asks,
            "who": who,
            "health": health,
            "recent_events": recent_events,
        })
    })
    .await
    .unwrap_or_else(|e| json!({ "error": e.to_string() }));
    (StatusCode::OK, Json(body))
}

pub async fn api_asks(
    State(st): State<Arc<SupervisorState>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> impl IntoResponse {
    if !authorized(&headers, &q, &st.auth_token) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" })));
    }
    let sd = state_dir_of(&st);
    let org = st.org.clone();
    let body = tokio::task::spawn_blocking(move || collect_asks(&sd, &org))
        .await
        .unwrap_or_else(|e| json!({ "error": e.to_string() }));
    (StatusCode::OK, Json(body))
}

pub async fn api_who(
    State(st): State<Arc<SupervisorState>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> impl IntoResponse {
    if !authorized(&headers, &q, &st.auth_token) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" })));
    }
    let sd = state_dir_of(&st);
    let proj = st.project.clone();
    let org = st.org.clone();
    let body = tokio::task::spawn_blocking(move || collect_who(&proj, &org, &sd))
        .await
        .unwrap_or_else(|e| json!({ "error": e.to_string() }));
    (StatusCode::OK, Json(body))
}

pub async fn api_doors(
    State(st): State<Arc<SupervisorState>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> impl IntoResponse {
    if !authorized(&headers, &q, &st.auth_token) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" })));
    }
    let doors = st.active_doors.clone();
    let org = st.org.clone();
    let stores = Arc::clone(&st.stores);
    let body = tokio::task::spawn_blocking(move || {
        let events = stores.causal_timeline(&org, 60).unwrap_or_default();
        json!({ "org": org, "doors": doors, "events": events })
    })
    .await
    .unwrap_or_else(|e| json!({ "error": e.to_string() }));
    (StatusCode::OK, Json(body))
}

#[derive(Deserialize)]
pub struct AnswerReq {
    #[serde(default)]
    pub ask_id: Option<String>,
    #[serde(rename = "ref", default)]
    pub card_ref: Option<String>,
    pub answer: String,
    #[serde(default)]
    pub by: Option<String>,
}

#[derive(Deserialize)]
pub struct StudioSendReq {
    pub to: String,
    pub text: String,
    #[serde(default)]
    pub fyi: bool,
    #[serde(default)]
    pub from: Option<String>,
}

pub async fn api_asks_answer(
    State(st): State<Arc<SupervisorState>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    Json(req): Json<AnswerReq>,
) -> impl IntoResponse {
    if !authorized(&headers, &q, &st.auth_token) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" })));
    }
    let target = req
        .ask_id
        .as_deref()
        .or(req.card_ref.as_deref())
        .unwrap_or("")
        .trim()
        .to_string();
    let answer = req.answer.trim().to_string();
    if target.is_empty() || answer.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "ask_id/ref and answer are required" })),
        );
    }
    let by = req
        .by
        .as_deref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("founder")
        .to_string();
    let sd = state_dir_of(&st);
    match crate::cli_ops::answer_card_via_coord(&st.org, &sd, &target, &answer, &by).await {
        Ok(eid) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "event_id": eid, "target": target })),
        ),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "ok": false, "error": e.to_string() })),
        ),
    }
}

pub async fn api_send(
    State(st): State<Arc<SupervisorState>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    Json(req): Json<StudioSendReq>,
) -> impl IntoResponse {
    if !authorized(&headers, &q, &st.auth_token) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" })));
    }
    let to = req.to.trim().to_string();
    let text = req.text.trim().to_string();
    if to.is_empty() || text.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "to and text are required" })),
        );
    }
    let from = req
        .from
        .as_deref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("founder")
        .to_string();
    let sd = state_dir_of(&st);
    match crate::cli_ops::send_msg_via_coord(&st.org, &sd, &from, &to, &text, req.fyi).await {
        Ok(msg_id) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "msg_id": msg_id, "to": to })),
        ),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "ok": false, "error": e.to_string() })),
        ),
    }
}

pub async fn api_health(
    State(st): State<Arc<SupervisorState>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> impl IntoResponse {
    if !authorized(&headers, &q, &st.auth_token) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" })));
    }
    let sd = state_dir_of(&st);
    let body = tokio::task::spawn_blocking(move || collect_health(&sd))
        .await
        .unwrap_or_else(|e| json!({ "error": e.to_string() }));
    (StatusCode::OK, Json(body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decisions::StoreDir;
    use crate::supervisor::build_router;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    #[tokio::test]
    async fn bench_webapp_and_api_enforce_token_and_locked_sha256() {
        let dir = std::env::temp_dir().join(format!("of-studio-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("pkg/web")).unwrap();
        let html = b"<h1>Hello Bench Webapp</h1>";
        fs::write(dir.join("pkg/web/index.html"), html).unwrap();
        let mut locked = HashMap::new();
        locked.insert("web/index.html".into(), sha256_prefixed(html));

        let stores = Arc::new(StoreDir::new(&dir).unwrap());
        let st = Arc::new(SupervisorState {
            org: "acme".into(),
            project: dir.clone(),
            state_dir: dir.clone(),
            stores,
            rules: HashMap::new(),
            auth_token: "secret-studio-tok".into(),
            active_doors: vec!["http:demo".into()],
            webapps: vec![MountedWebapp {
                name: "demo-ui".into(),
                package: "demo-pkg".into(),
                mount: "/ui".into(),
                pkg_dir: dir.join("pkg"),
                web_dir_rel: "web".into(),
                index: "index.html".into(),
                locked_files: locked,
            }],
        });
        let app = build_router(st);

        // Unauthorized rejected
        let r1 = app
            .clone()
            .oneshot(Request::builder().uri("/api/overview").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::UNAUTHORIZED);

        // Authorized API succeeds
        let r2 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/overview")
                    .header("authorization", "Bearer secret-studio-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::OK);

        // Mounted Bench webapp index served with query token
        let r3 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/ui?token=secret-studio-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r3.status(), StatusCode::OK);

        // Tampering with locked asset triggers 409 Conflict (fail-closed)
        fs::write(dir.join("pkg/web/index.html"), b"<h1>Tampered</h1>").unwrap();
        let r4 = app
            .oneshot(
                Request::builder()
                    .uri("/ui?token=secret-studio-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r4.status(), StatusCode::CONFLICT);

        let _ = fs::remove_dir_all(&dir);
    }
}
