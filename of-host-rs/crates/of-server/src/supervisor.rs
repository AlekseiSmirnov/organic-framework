//! Single-process Org Supervisor (`of-rs up` — authenticated, non-blocking, org-isolated).
//!
//! Owns:
//! 1. Per-org SQLite WAL (`stores/<org>.db`, pooled connection, all DB ops on `spawn_blocking`).
//! 2. Bearer-token authenticated `/v2/decide`, `/v2/events`, `/v2/timeline` (`0o600` token file).
//! 3. `0o700`/`0o600` Unix-socket hook door (`hook.sock`) loading trusted grants from `<project>/registry/grants.yaml`
//!    (never accepting grants from clients!) and logging audit write errors explicitly.

use crate::decisions::{DecideRequest, OrgRules, StoreDir};
use anyhow::{Context, Result};
use axum::{
    extract::{Query, State},
    http::{header::AUTHORIZATION, HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use of_lua_core::{hooks::eval_hook, read_lock};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use uuid::Uuid;

const MAX_HOOK_LINE_BYTES: u64 = 1024 * 1024;

pub struct SupervisorState {
    pub org: String,
    pub project: PathBuf,
    pub state_dir: PathBuf,
    pub stores: Arc<StoreDir>,
    pub rules: HashMap<String, OrgRules>,
    pub auth_token: String,
    pub active_doors: Vec<String>,
    pub webapps: Vec<crate::studio::MountedWebapp>,
}

#[derive(Deserialize)]
struct EventsQuery {
    org: Option<String>,
    #[serde(default = "default_limit")]
    limit: i64,
}
fn default_limit() -> i64 {
    100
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

fn check_auth(headers: &HeaderMap, expected: &str) -> bool {
    let Some(val) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(tok) = val.strip_prefix("Bearer ") else {
        return false;
    };
    ct_eq(tok.as_bytes(), expected.as_bytes())
}

/// Load or auto-generate a `0o600` per-org bearer token at `<state_dir>/tokens/<org>.token`.
pub fn load_or_create_token(state_dir: &Path, org: &str) -> Result<(String, PathBuf)> {
    let dir = state_dir.join("tokens");
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let path = dir.join(format!("{org}.token"));
    if let Ok(env_tok) = std::env::var("OF_SERVER_TOKEN") {
        if !env_tok.trim().is_empty() {
            std::fs::write(&path, env_tok.trim())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            }
            return Ok((env_tok.trim().to_string(), path));
        }
    }
    if path.is_file() {
        let tok = std::fs::read_to_string(&path)?.trim().to_string();
        if !tok.is_empty() {
            return Ok((tok, path));
        }
    }
    let tok = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
    std::fs::write(&path, &tok)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok((tok, path))
}

pub fn build_router(state: Arc<SupervisorState>) -> Router {
    let mut router = Router::new()
        .route("/health", get(health))
        .route("/v2/decide", post(decide_handler))
        .route("/v2/events", get(events_handler))
        .route("/v2/timeline", get(events_handler))
        .route("/api/overview", get(crate::studio::api_overview))
        .route("/api/asks", get(crate::studio::api_asks))
        .route("/api/asks/answer", post(crate::studio::api_asks_answer))
        .route("/api/send", post(crate::studio::api_send))
        .route("/api/who", get(crate::studio::api_who))
        .route("/api/doors", get(crate::studio::api_doors))
        .route("/api/health", get(crate::studio::api_health));
    for app in &state.webapps {
        let m = app.mount.trim_end_matches('/');
        if !m.is_empty() && m.starts_with('/') {
            router = router
                .route(m, get(crate::studio::webapp_index))
                .route(&format!("{m}/"), get(crate::studio::webapp_index))
                .route(&format!("{m}/*asset"), get(crate::studio::webapp_asset));
        }
    }
    router.with_state(state)
}

async fn health(State(st): State<Arc<SupervisorState>>) -> Json<Value> {
    Json(json!({
        "ok": true,
        "engine": "of-supervisor-rs",
        "org": st.org,
        "auth": "bearer",
        "lua_on_server_decisions": false,
        "doors": st.active_doors,
    }))
}

async fn decide_handler(
    State(st): State<Arc<SupervisorState>>,
    headers: HeaderMap,
    Json(req): Json<DecideRequest>,
) -> (StatusCode, Json<Value>) {
    if !check_auth(&headers, &st.auth_token) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "accepted": false, "reason": "missing or invalid Bearer token" })));
    }
    if req.org != st.org {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "accepted": false, "reason": format!("org {:?} rejected by {:?} supervisor", req.org, st.org) })),
        );
    }
    let stores = Arc::clone(&st.stores);
    let org_rules = st.rules.get(&req.org).cloned();
    match tokio::task::spawn_blocking(move || stores.decide(&req, org_rules.as_ref())).await {
        Ok(Ok(out)) => {
            let code = if out.accepted { StatusCode::OK } else { StatusCode::CONFLICT };
            (code, Json(serde_json::to_value(out).unwrap_or_else(|_| json!({}))))
        }
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(json!({ "accepted": false, "reason": e.to_string() }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "accepted": false, "reason": e.to_string() }))),
    }
}

async fn events_handler(
    State(st): State<Arc<SupervisorState>>,
    headers: HeaderMap,
    Query(q): Query<EventsQuery>,
) -> (StatusCode, Json<Value>) {
    if !check_auth(&headers, &st.auth_token) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "missing or invalid Bearer token" })));
    }
    let org = q.org.unwrap_or_else(|| st.org.clone());
    if org != st.org {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": format!("org {:?} rejected by {:?} supervisor", org, st.org) })),
        );
    }
    let stores = Arc::clone(&st.stores);
    let org_c = org.clone();
    match tokio::task::spawn_blocking(move || stores.causal_timeline(&org_c, q.limit)).await {
        Ok(Ok(rows)) => (StatusCode::OK, Json(json!({ "org": org, "events": rows }))),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e.to_string() }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

pub fn bind_private_unix_socket(sock_path: &PathBuf) -> Result<UnixListener> {
    if let Some(parent) = sock_path.parent() {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let sticky = std::fs::metadata(parent)
                .map(|m| (m.permissions().mode() & 0o1000) != 0)
                .unwrap_or(false);
            if !sticky {
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
            }
        }
    }
    if let Ok(meta) = std::fs::symlink_metadata(sock_path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            if !meta.file_type().is_socket() {
                anyhow::bail!(
                    "refusing to unlink non-socket path {}; fix socket path configuration",
                    sock_path.display()
                );
            }
            // Only unlink a provably stale socket (ConnectionRefused/NotFound); refuse on live or EAGAIN/EACCES.
            match std::os::unix::net::UnixStream::connect(sock_path) {
                Ok(_) => anyhow::bail!(
                    "refusing to replace live Unix socket {}; another daemon is already listening",
                    sock_path.display()
                ),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    ) => {}
                Err(e) => anyhow::bail!(
                    "refusing to unlink Unix socket {} after inconclusive connect probe: {e}",
                    sock_path.display()
                ),
            }
        }
        std::fs::remove_file(sock_path)?;
    }
    let listener = UnixListener::bind(sock_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(sock_path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(listener)
}

pub async fn run_org_supervisor(
    project: PathBuf,
    org: String,
    state_dir: PathBuf,
    bind: SocketAddr,
    hook_socket: Option<PathBuf>,
) -> Result<()> {
    let stores = Arc::new(StoreDir::new(&state_dir)?);
    let _ = stores.conn_for_org(&org)?; // Initialize SQLite WAL & schema once at startup
    let lock = read_lock(&project)
        .with_context(|| format!("failed to load Benchfile.lock in {}", project.display()))?;
    let mut rules = HashMap::new();
    rules.insert(org.clone(), OrgRules::from_lock(&lock));
    let (auth_token, token_path) = load_or_create_token(&state_dir, &org)?;
    eprintln!("of-supervisor: org={org} bind={bind} token={}", token_path.display());

    let active_doors = crate::doors::start_declared_doors(&project, &org, &state_dir, &lock, Arc::clone(&stores)).await;
    let webapps = crate::studio::discover_webapps(&project, &lock);
    for w in &webapps {
        eprintln!(
            "of-supervisor: mounted Bench webapp '{}' from package '{}' at {} ({} verified files)",
            w.name,
            w.package,
            w.mount,
            w.locked_files.len()
        );
    }
    let state = Arc::new(SupervisorState {
        org: org.clone(),
        project: project.clone(),
        state_dir: state_dir.clone(),
        stores,
        rules,
        auth_token,
        active_doors,
        webapps,
    });

    let app = build_router(Arc::clone(&state));
    let http_listener = tokio::net::TcpListener::bind(bind).await?;

    if let Some(sock_path) = hook_socket {
        let unix_listener = bind_private_unix_socket(&sock_path)?;
        let st_hook = Arc::clone(&state);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else { continue };
                let st_conn = Arc::clone(&st_hook);
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    loop {
                        let mut line = String::new();
                        let n = match (&mut reader).take(MAX_HOOK_LINE_BYTES).read_line(&mut line).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        if n as u64 >= MAX_HOOK_LINE_BYTES && !line.ends_with('\n') {
                            let err_out = json!({ "decision": "deny", "by": "hook_bus", "rule": "payload_too_large", "reason": "hook payload exceeds 1 MiB cap" });
                            let _ = w.write_all((err_out.to_string() + "\n").as_bytes()).await;
                            break;
                        }
                        let verdict = match serde_json::from_str::<Value>(&line) {
                            Err(e) => json!({ "decision": "deny", "by": "hook_bus", "rule": "invalid_payload", "reason": format!("malformed JSON: {e}") }),
                            Ok(req) => {
                                let ev = req.get("event").and_then(|v| v.as_str()).unwrap_or("PreToolUse").to_string();
                                let harness = req.get("harness").and_then(|v| v.as_str()).unwrap_or("").to_string();
                                let payload = req.get("payload").cloned().unwrap_or(Value::Null);
                                let proj = st_conn.project.clone();
                                let req_proj = req
                                    .get("project")
                                    .and_then(|v| v.as_str())
                                    .map(|s| s.trim())
                                    .filter(|s| !s.is_empty())
                                    .map(PathBuf::from);
                                let mismatch = req_proj.as_ref().is_some_and(|rp| {
                                    let a = std::fs::canonicalize(rp).unwrap_or_else(|_| rp.clone());
                                    let b = std::fs::canonicalize(&proj).unwrap_or_else(|_| proj.clone());
                                    a != b
                                });
                                if mismatch {
                                    json!({
                                        "decision": "deny",
                                        "by": "hook_bus",
                                        "rule": "project_mismatch",
                                        "reason": "hook.sock belongs to a different organization project",
                                    })
                                } else {
                                    // Never accept client-supplied grants: eval_hook loads trusted registry/grants.yaml!
                                    tokio::task::spawn_blocking(move || eval_hook(&proj, &ev, &harness, payload))
                                        .await
                                        .unwrap_or_else(|e| json!({ "decision": "deny", "by": "hook_bus", "rule": "runtime_error", "reason": e.to_string() }))
                                }
                            }
                        };

                        let is_deny = verdict.get("decision").and_then(|v| v.as_str()) == Some("deny");
                        let has_warn = verdict.get("warnings").and_then(|v| v.as_array()).map(|a| !a.is_empty()).unwrap_or(false);
                        let has_rec = verdict.get("records").and_then(|v| v.as_array()).map(|a| !a.is_empty()).unwrap_or(false);
                        if is_deny || has_warn || has_rec {
                            let actor = verdict.pointer("/event/position").and_then(|v| v.as_str()).unwrap_or("agent").to_string();
                            let sess = verdict.pointer("/event/session").and_then(|v| v.as_str()).unwrap_or("").to_string();
                            let stores_c = Arc::clone(&st_conn.stores);
                            let org_c = st_conn.org.clone();
                            let v_c = verdict.clone();
                            match tokio::task::spawn_blocking(move || stores_c.record_hook_verdict(&org_c, &actor, &sess, &v_c)).await {
                                Ok(Ok(_)) => {}
                                Ok(Err(e)) => eprintln!("of-supervisor: failed to persist hook verdict: {e}"),
                                Err(e) => eprintln!("of-supervisor: hook verdict task panicked: {e}"),
                            }
                        }

                        let mut out = serde_json::to_string(&verdict).unwrap_or_else(|_| "{}".into());
                        out.push('\n');
                        if w.write_all(out.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
    }

    axum::serve(http_listener, app).await?;
    Ok(())
}
