//! Native Rust Relay Client (zero-opinion drop-in replacement for Python `of relay run`).
//!
//! Runs three lightweight async Tokio loops in a single process (~8 MB RSS):
//! 1. Presence publisher: reads each org's locked `Benchfile.lock` positions + live panes from the
//!    configured terminal binary (`--terminal-bin` / `OF_TERMINAL_BIN`), publishes `PUT /v1/presence`,
//!    and atomically updates `relay-queues.json` and `relay-heartbeat.json`.
//! 2. Coordination feed puller: one long-poll task per `(server, org)` calling `GET /v1/coord?wait=30`,
//!    inserting new events into local `of.db` (`event` + `event_fts`) with `raw_ref = "coord:<org>:<seq>"`,
//!    and persisting `coord-cursor.json`.
//! 3. Message delivery poller: one long-poll task per server calling `GET /v1/messages?wait=30`,
//!    deduplicating via `relay-seen.jsonl`, neutralizing `@` file mentions (`＠`), formatting the
//!    standard relay frame, delivering to idle panes via the configured terminal binary, and acking.

use anyhow::{anyhow, Context, Result};
use chrono::{SecondsFormat, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Cursor, Write as _};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};
use tokio::process::Command as TokioCommand;
use tokio_rustls::TlsConnector;
use uuid::Uuid;

const PRESENCE_CHECK_S: u64 = 5;
const PRESENCE_REFRESH_S: f64 = 60.0;
const DELIVER_WAIT_MS: u64 = 5_000;
const DEFER_RETRY_S: u64 = 30;
const WORKING_AFTER_S: f64 = 300.0;

#[derive(Debug, Clone)]
pub struct RelayOpts {
    pub terminal_bin: Option<String>,
    pub orgs_file: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
    pub config_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
struct OrgsDoc {
    #[serde(default)]
    orgs: Vec<OrgEntry>,
}

#[derive(Debug, Clone, Deserialize)]
struct OrgEntry {
    name: Option<String>,
    path: Option<String>,
    server: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct ShipDoc {
    server_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PositionSpec {
    pub org: String,
    pub name: String,
    pub session_id: String,
    pub runtime: String,
    pub machine: String,
    pub aliases: Vec<String>,
    pub status: String,
    pub redirect_to: String,
}

#[derive(Debug, Clone)]
pub struct LiveAgent {
    pub pane_id: String,
    pub session_id: String,
    pub status: String,
    pub label: String,
}

#[derive(Debug, Clone)]
pub struct LocalHolder {
    pub org: String,
    pub position: String,
    pub kind: String,
    pub pane: Option<String>,
    pub session_id: Option<String>,
    pub state: String,
    pub aliases: Vec<String>,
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

fn sha256_hex(b: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(b);
    hex::encode(h.finalize())
}

fn atomic_write_0600(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let fname = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".into());
    let tmp = path.with_file_name(format!(".{fname}.tmp.{}.{}", std::process::id(), Uuid::now_v7()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path)?;
    Ok(())
}

fn append_line_0600(path: &Path, line: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut opts = fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    f.write_all(line.as_bytes())?;
    f.write_all(b"\n")?;
    Ok(())
}

/// Neutralize every `@` that could trigger a harness file mention (keeping e-mail addresses intact).
pub fn neutralize_mentions(text: &str) -> (String, usize) {
    let mut out = String::with_capacity(text.len());
    let mut count = 0usize;
    let mut prev: Option<char> = None;
    for ch in text.chars() {
        if ch == '@' {
            let keep = prev
                .map(|p| p.is_alphanumeric() || matches!(p, '_' | '.' | '+' | '-'))
                .unwrap_or(false);
            if keep {
                out.push('@');
            } else {
                out.push('\u{ff20}');
                count += 1;
            }
        } else {
            out.push(ch);
        }
        prev = Some(ch);
    }
    (out, count)
}

/// Format the exact standard relay frame (never presenting peer messages as owner input).
pub fn format_relay_frame(m: &Value) -> String {
    let from = m.get("from").and_then(|v| v.as_str()).unwrap_or("?");
    let mut auth = m
        .get("authority")
        .and_then(|v| v.as_str())
        .unwrap_or("none")
        .to_string();
    if let Some(rsn) = m
        .get("authority_reason")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        auth.push_str(": ");
        auth.push_str(rsn);
    }
    let sm = m.get("sender_machine").and_then(|v| v.as_str()).unwrap_or("?");
    let mut who = format!("machine {sm}");
    if let Some(person) = m
        .get("sender_person")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        who.push_str(", person ");
        who.push_str(person);
    }
    let mid = m.get("msg_id").and_then(|v| v.as_str()).unwrap_or("?");
    let mut mref = format!("msg {mid}");
    if let Some(mf) = m
        .get("moved_from")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        let mb = m.get("moved_by").and_then(|v| v.as_str()).unwrap_or("?");
        mref.push_str(&format!(", sent to {mf} and moved here by {mb}"));
    }
    if let Some(rt) = m
        .get("reply_to")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        mref.push_str(&format!(", reply to {rt}"));
    }
    let text = m.get("text").and_then(|v| v.as_str()).unwrap_or("");
    format!(
        "Message from {from} (via relay, authority: {auth}; {who}; {mref})\n{text}\n[reply: of send {from} --reply-to {mid} \"…\"]"
    )
}

/// Bind registry positions to live terminal panes by canonical session ID,
/// falling back to unclaimed live agent panes whose pane label matches the
/// position name or an alias when a fresh pane has no bound harness session yet.
pub fn bind_holders(
    positions: &[PositionSpec],
    agents: &[LiveAgent],
    machine_id: &str,
) -> HashMap<String, LocalHolder> {
    let mut by_session: HashMap<&str, &LiveAgent> = HashMap::new();
    for a in agents {
        if !a.session_id.is_empty() {
            by_session.insert(a.session_id.as_str(), a);
        }
    }
    let mut out = HashMap::new();
    let mut claimed_panes: std::collections::HashSet<&str> = std::collections::HashSet::new();

    // Pass 1: humans on this machine + exact canonical session ID matches.
    for p in positions {
        let key = format!("{}:{}", p.org, p.name);
        if p.runtime == "human" && p.machine == machine_id {
            out.insert(
                key,
                LocalHolder {
                    org: p.org.clone(),
                    position: p.name.clone(),
                    kind: "human".into(),
                    pane: None,
                    session_id: None,
                    state: "human".into(),
                    aliases: p.aliases.clone(),
                },
            );
            continue;
        }
        if !p.session_id.is_empty() {
            if let Some(a) = by_session.get(p.session_id.as_str()) {
                claimed_panes.insert(a.pane_id.as_str());
                out.insert(
                    key,
                    LocalHolder {
                        org: p.org.clone(),
                        position: p.name.clone(),
                        kind: "agent".into(),
                        pane: Some(a.pane_id.clone()),
                        session_id: Some(a.session_id.clone()),
                        state: a.status.clone(),
                        aliases: p.aliases.clone(),
                    },
                );
            }
        }
    }

    // Pass 2: label fallback for unbound agent positions on this machine
    // (e.g. fresh or restarted panes before the harness reports a session ID).
    for p in positions {
        if p.runtime == "human" {
            continue;
        }
        if !p.machine.is_empty() && p.machine != machine_id {
            continue;
        }
        let key = format!("{}:{}", p.org, p.name);
        if out.contains_key(&key) {
            continue;
        }
        let matched = agents
            .iter()
            .filter(|a| !claimed_panes.contains(a.pane_id.as_str()))
            .filter(|a| {
                let lbl = a.label.trim();
                !lbl.is_empty() && (lbl == p.name || p.aliases.iter().any(|al| al == lbl))
            })
            .max_by_key(|a| if a.session_id.is_empty() { 0u8 } else { 1u8 });
        if let Some(a) = matched {
            claimed_panes.insert(a.pane_id.as_str());
            let sid = if !a.session_id.is_empty() {
                a.session_id.clone()
            } else {
                format!("pane:{}", a.pane_id)
            };
            out.insert(
                key,
                LocalHolder {
                    org: p.org.clone(),
                    position: p.name.clone(),
                    kind: "agent".into(),
                    pane: Some(a.pane_id.clone()),
                    session_id: Some(sid),
                    state: a.status.clone(),
                    aliases: p.aliases.clone(),
                },
            );
        }
    }
    out
}

/// Read positions from an org's verified `Benchfile.lock` (`config/organization.lua` cached JSON).
pub(crate) fn load_positions_from_lock(org: &str, org_root: &Path) -> Vec<PositionSpec> {
    let lock_path = org_root.join("Benchfile.lock");
    let Ok(raw) = fs::read_to_string(&lock_path) else {
        return Vec::new();
    };
    let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let pkgs = doc.get("packages").and_then(|v| v.as_object()).or_else(|| doc.as_object());
    let Some(pkgs) = pkgs else {
        return Vec::new();
    };
    let mut org_cfg: Option<&Value> = None;
    for entry in pkgs.values() {
        if let Some(item) = entry
            .get("configs")
            .and_then(|c| c.get("config/organization.lua"))
            .and_then(|c| c.get("values"))
        {
            org_cfg = Some(item);
            break;
        }
    }
    let Some(cfg) = org_cfg else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let parse_pos = |name_fallback: Option<&str>, v: &Value| -> Option<PositionSpec> {
        let obj = v.as_object()?;
        let name = obj
            .get("name")
            .and_then(|x| x.as_str())
            .or(name_fallback)?
            .to_string();
        let holder = obj.get("holder").and_then(|x| x.as_object());
        let session_id = holder
            .and_then(|h| h.get("session"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let runtime = holder
            .and_then(|h| h.get("runtime"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let machine = holder
            .and_then(|h| h.get("machine"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let aliases = obj
            .get("aliases")
            .and_then(|x| x.as_array())
            .map(|a| a.iter().filter_map(|i| i.as_str().map(String::from)).collect())
            .unwrap_or_default();
        let status = obj
            .get("status")
            .and_then(|x| x.as_str())
            .unwrap_or("active")
            .trim()
            .to_ascii_lowercase();
        let redirect_to = obj
            .get("redirect_to")
            .or_else(|| obj.get("absorbed_by"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        Some(PositionSpec {
            org: org.to_string(),
            name,
            session_id,
            runtime,
            machine,
            aliases,
            status,
            redirect_to,
        })
    };
    if let Some(arr) = cfg.get("positions").and_then(|v| v.as_array()) {
        for v in arr {
            if let Some(p) = parse_pos(None, v) {
                out.push(p);
            }
        }
    } else if let Some(map) = cfg.get("positions").and_then(|v| v.as_object()) {
        for (k, v) in map {
            if let Some(p) = parse_pos(Some(k), v) {
                out.push(p);
            }
        }
    }
    out
}

async fn query_live_agents(terminal_bin: &str) -> Vec<LiveAgent> {
    if terminal_bin.is_empty() {
        return Vec::new();
    }
    // Prefer `pane list` because it includes pane `label` alongside agent state and session,
    // enabling unbound-session fallback; fall back to `agent list` for adapters without `pane list`.
    if let Some(panes) = run_terminal_list(terminal_bin, &["pane", "list"]).await {
        let arr = panes
            .pointer("/result/panes")
            .or_else(|| panes.get("panes"))
            .and_then(|v| v.as_array())
            .or_else(|| panes.as_array());
        if let Some(arr) = arr {
            let live: Vec<LiveAgent> = arr
                .iter()
                .filter_map(|item| {
                    let has_agent = item
                        .get("agent")
                        .and_then(|v| v.as_str())
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false);
                    let session_id = item
                        .pointer("/agent_session/value")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if !has_agent && session_id.is_empty() {
                        return None;
                    }
                    let pane_id = item.get("pane_id").and_then(|v| v.as_str())?.to_string();
                    let status = item
                        .get("agent_status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown")
                        .to_string();
                    let label = item
                        .get("label")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    Some(LiveAgent {
                        pane_id,
                        session_id,
                        status,
                        label,
                    })
                })
                .collect();
            if !live.is_empty() {
                return live;
            }
        }
    }
    let Some(val) = run_terminal_list(terminal_bin, &["agent", "list"]).await else {
        return Vec::new();
    };
    let arr = val
        .pointer("/result/agents")
        .or_else(|| val.get("agents"))
        .and_then(|v| v.as_array())
        .or_else(|| val.as_array());
    let Some(arr) = arr else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let pane_id = item.get("pane_id").and_then(|v| v.as_str())?.to_string();
            let session_id = item
                .pointer("/agent_session/value")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let status = item
                .get("agent_status")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            let label = item
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            Some(LiveAgent {
                pane_id,
                session_id,
                status,
                label,
            })
        })
        .collect()
}

async fn run_terminal_list(terminal_bin: &str, args: &[&str]) -> Option<Value> {
    let out = TokioCommand::new(terminal_bin)
        .args(args)
        .env("OF_AUTOMATION", "1")
        .env("SSH_AUTH_SOCK", "")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice::<Value>(&out.stdout).ok()
}

struct ParsedUrl {
    https: bool,
    host: String,
    port: u16,
    base_path: String,
}

fn parse_base_url(url: &str) -> Result<ParsedUrl> {
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(anyhow!("unsupported server URL scheme: {url:?}"));
    };
    let (auth, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].trim_end_matches('/').to_string()),
        None => (rest, String::new()),
    };
    let (host, port) = match auth.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>()?),
        None => (auth.to_string(), if https { 443 } else { 80 }),
    };
    Ok(ParsedUrl {
        https,
        host,
        port,
        base_path: path,
    })
}

pub fn decode_http1_response(raw: &[u8]) -> Result<(u16, Vec<u8>)> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow!("malformed HTTP response (missing header terminator)"))?;
    let head = std::str::from_utf8(&raw[..split])?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().ok_or_else(|| anyhow!("empty HTTP status line"))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| anyhow!("missing HTTP status code"))?
        .parse()?;
    let mut chunked = false;
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            if k.eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }
    let body_raw = &raw[split + 4..];
    if !chunked {
        return Ok((status, body_raw.to_vec()));
    }
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < body_raw.len() {
        let Some(rel_end) = body_raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let sz_line = std::str::from_utf8(&body_raw[pos..pos + rel_end])?.trim();
        let sz_hex = sz_line.split(';').next().unwrap_or("").trim();
        let sz = usize::from_str_radix(sz_hex, 16)?;
        pos += rel_end + 2;
        if sz == 0 {
            break;
        }
        if pos + sz > body_raw.len() {
            out.extend_from_slice(&body_raw[pos..]);
            break;
        }
        out.extend_from_slice(&body_raw[pos..pos + sz]);
        pos += sz + 2;
    }
    Ok((status, out))
}

async fn http1_exchange_custom<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    method: &str,
    host_hdr: &str,
    path_and_query: &str,
    token: Option<&str>,
    content_type: Option<&str>,
    content_encoding: Option<&str>,
    body: Option<&[u8]>,
) -> Result<(u16, Vec<u8>)> {
    let mut req = format!(
        "{method} {path_and_query} HTTP/1.1\r\nHost: {host_hdr}\r\nConnection: close\r\n"
    );
    if let Some(t) = token {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    if let Some(b) = body {
        req.push_str(&format!(
            "Content-Type: {}\r\n",
            content_type.unwrap_or("application/json")
        ));
        if let Some(ce) = content_encoding {
            req.push_str(&format!("Content-Encoding: {ce}\r\n"));
        }
        req.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await?;
    if let Some(b) = body {
        stream.write_all(b).await?;
    }
    stream.flush().await?;

    let mut resp = Vec::new();
    match stream.read_to_end(&mut resp).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof && !resp.is_empty() => {}
        Err(e) => return Err(e.into()),
    }
    decode_http1_response(&resp)
}

async fn http1_exchange<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    method: &str,
    host_hdr: &str,
    path_and_query: &str,
    token: Option<&str>,
    body: Option<&[u8]>,
) -> Result<(u16, Vec<u8>)> {
    http1_exchange_custom(
        stream,
        method,
        host_hdr,
        path_and_query,
        token,
        Some("application/json"),
        None,
        body,
    )
    .await
}

#[derive(Clone)]
pub(crate) struct CoordHttpClient {
    base_url: String,
    config_dir: PathBuf,
    state_dir: PathBuf,
    machine_id: String,
    key_path: PathBuf,
    cached_token: Arc<Mutex<Option<(String, f64)>>>,
}

impl CoordHttpClient {
    pub(crate) fn new(base_url: String, config_dir: PathBuf, state_dir: PathBuf, machine_id: String) -> Self {
        let key_path = config_dir.join("machine_ed25519");
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            config_dir,
            state_dir,
            machine_id,
            key_path,
            cached_token: Arc::new(Mutex::new(None)),
        }
    }

    fn token_cache_path(&self) -> PathBuf {
        let tag = &sha256_hex(self.base_url.as_bytes())[..12];
        self.state_dir.join(format!("server-token-{tag}.json"))
    }

    fn tls_connector(&self, host: &str, port: u16) -> Result<TlsConnector> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let pem_path = self
            .config_dir
            .join("servers")
            .join(format!("{host}_{port}.pem"));
        let mut roots = RootCertStore::empty();
        if pem_path.is_file() {
            let bytes = fs::read(&pem_path)?;
            for c in rustls_pemfile::certs(&mut Cursor::new(&bytes)).flatten() {
                let _ = roots.add(c);
            }
        } else {
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        }
        let cfg = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(TlsConnector::from(Arc::new(cfg)))
    }

    pub(crate) async fn raw_request(
        &self,
        method: &str,
        path_and_query: &str,
        token: Option<&str>,
        body: Option<&Value>,
        timeout_s: u64,
    ) -> Result<(u16, Value)> {
        let parsed = parse_base_url(&self.base_url)?;
        let full_path = format!("{}{}", parsed.base_path, path_and_query);
        let host_hdr = format!("{}:{}", parsed.host, parsed.port);
        let body_bytes = body.map(|v| serde_json::to_vec(v).unwrap_or_default());

        let route_file = self
            .config_dir
            .join("servers")
            .join(format!("{}_{}.socket", parsed.host, parsed.port));
        let route = fs::read_to_string(&route_file)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let fut = async {
            let (status, resp_bytes) = if let Some(ref r) = route {
                if r.starts_with('/') {
                    let unix = UnixStream::connect(r)
                        .await
                        .with_context(|| format!("connect unix {r}"))?;
                    if parsed.https {
                        let conn = self.tls_connector(&parsed.host, parsed.port)?;
                        let sni = make_server_name(&parsed.host)?;
                        let tls = conn.connect(sni, unix).await?;
                        http1_exchange(tls, method, &host_hdr, &full_path, token, body_bytes.as_deref()).await?
                    } else {
                        http1_exchange(unix, method, &host_hdr, &full_path, token, body_bytes.as_deref()).await?
                    }
                } else if let Some(tcp_target) = r.strip_prefix("tcp:") {
                    let tcp = TcpStream::connect(tcp_target).await?;
                    if parsed.https {
                        let conn = self.tls_connector(&parsed.host, parsed.port)?;
                        let sni = make_server_name(&parsed.host)?;
                        let tls = conn.connect(sni, tcp).await?;
                        http1_exchange(tls, method, &host_hdr, &full_path, token, body_bytes.as_deref()).await?
                    } else {
                        http1_exchange(tcp, method, &host_hdr, &full_path, token, body_bytes.as_deref()).await?
                    }
                } else {
                    return Err(anyhow!("unsupported route {r:?}"));
                }
            } else {
                // Inside a network-sandboxed runtime (`SANDBOX_RUNTIME=1`), direct loopback TCP may be blocked
                // while an environment HTTP proxy allows local requests. Route plain HTTP loopback calls via
                // HTTP_PROXY/http_proxy in that case (ignoring NO_PROXY for this request).
                let is_loopback = matches!(parsed.host.as_str(), "127.0.0.1" | "localhost" | "::1");
                let sandbox_proxy = if !parsed.https
                    && is_loopback
                    && std::env::var("SANDBOX_RUNTIME").ok().as_deref() == Some("1")
                {
                    std::env::var("HTTP_PROXY")
                        .or_else(|_| std::env::var("http_proxy"))
                        .ok()
                        .and_then(|u| parse_base_url(&u).ok())
                } else {
                    None
                };
                if let Some(proxy) = sandbox_proxy {
                    let tcp = TcpStream::connect((proxy.host.as_str(), proxy.port)).await?;
                    let abs_uri = format!("http://{}:{}{}", parsed.host, parsed.port, full_path);
                    http1_exchange(tcp, method, &host_hdr, &abs_uri, token, body_bytes.as_deref()).await?
                } else {
                    let tcp = TcpStream::connect((parsed.host.as_str(), parsed.port)).await?;
                    if parsed.https {
                        let conn = self.tls_connector(&parsed.host, parsed.port)?;
                        let sni = make_server_name(&parsed.host)?;
                        let tls = conn.connect(sni, tcp).await?;
                        http1_exchange(tls, method, &host_hdr, &full_path, token, body_bytes.as_deref()).await?
                    } else {
                        http1_exchange(tcp, method, &host_hdr, &full_path, token, body_bytes.as_deref()).await?
                    }
                }
            };
            let val: Value = serde_json::from_slice(&resp_bytes).unwrap_or_else(|_| {
                json!({ "raw": String::from_utf8_lossy(&resp_bytes).to_string() })
            });
            Ok::<(u16, Value), anyhow::Error>((status, val))
        };
        tokio::time::timeout(Duration::from_secs(timeout_s), fut).await?
    }

    async fn sign_nonce(&self, nonce: &str) -> Result<String> {
        let mut child = TokioCommand::new("/usr/bin/ssh-keygen")
            .env("SSH_AUTH_SOCK", "")
            .env("OF_AUTOMATION", "1")
            .args(["-Y", "sign", "-f"])
            .arg(&self.key_path)
            .args(["-n", "of-server"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("spawning ssh-keygen -Y sign")?;
        if let Some(mut sin) = child.stdin.take() {
            sin.write_all(nonce.as_bytes()).await?;
        }
        let out = child.wait_with_output().await?;
        if !out.status.success() {
            return Err(anyhow!(
                "ssh-keygen sign failed: {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    }

    async fn get_token(&self, force_refresh: bool) -> Result<String> {
        let now = now_epoch();
        if !force_refresh {
            if let Some((ref t, exp)) = *self.cached_token.lock().unwrap() {
                if exp - now > 60.0 {
                    return Ok(t.clone());
                }
            }
            if let Ok(raw) = fs::read_to_string(self.token_cache_path()) {
                if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                    if let (Some(t), Some(exp)) = (
                        v.get("token").and_then(|x| x.as_str()),
                        v.get("expires").and_then(|x| x.as_f64()),
                    ) {
                        if exp - now > 60.0 {
                            *self.cached_token.lock().unwrap() = Some((t.to_string(), exp));
                            return Ok(t.to_string());
                        }
                    }
                }
            }
        }
        let (st, ch) = self
            .raw_request(
                "POST",
                "/v1/auth/challenge",
                None,
                Some(&json!({ "machine_id": self.machine_id })),
                15,
            )
            .await?;
        if st != 200 {
            return Err(anyhow!("challenge failed ({st}): {ch}"));
        }
        let nonce = ch
            .get("nonce")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing nonce"))?;
        let sig = self.sign_nonce(nonce).await?;
        let (st2, tok_v) = self
            .raw_request(
                "POST",
                "/v1/auth/token",
                None,
                Some(&json!({
                    "machine_id": self.machine_id,
                    "nonce": nonce,
                    "signature": sig,
                })),
                15,
            )
            .await?;
        if st2 != 200 {
            return Err(anyhow!("token exchange failed ({st2}): {tok_v}"));
        }
        let tok = tok_v
            .get("token")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing token"))?
            .to_string();
        let exp = tok_v
            .get("expires")
            .and_then(|v| v.as_f64())
            .unwrap_or(now + 3600.0);
        *self.cached_token.lock().unwrap() = Some((tok.clone(), exp));
        let _ = atomic_write_0600(
            &self.token_cache_path(),
            serde_json::to_string(&json!({ "token": tok, "expires": exp }))
                .unwrap_or_default()
                .as_bytes(),
        );
        Ok(tok)
    }

    pub(crate) async fn authed(
        &self,
        method: &str,
        path_and_query: &str,
        body: Option<&Value>,
        timeout_s: u64,
    ) -> Result<(u16, Value)> {
        let tok = self.get_token(false).await?;
        let (st, v) = self
            .raw_request(method, path_and_query, Some(&tok), body, timeout_s)
            .await?;
        if st == 401 {
            let tok2 = self.get_token(true).await?;
            return self
                .raw_request(method, path_and_query, Some(&tok2), body, timeout_s)
                .await;
        }
        Ok((st, v))
    }

    pub(crate) async fn post_batch_events(&self, org: &str, events: &[Value]) -> Result<(u16, Value)> {
        let wrapped: Vec<Value> = events
            .iter()
            .map(|ev| {
                let rec_str = serde_json::to_string(ev).unwrap_or_else(|_| "{}".into());
                let event_id = ev
                    .get("of.event.id")
                    .or_else(|| ev.get("event_id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let ts = ev
                    .get("timestamp")
                    .or_else(|| ev.get("ts"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let name = ev
                    .get("event.name")
                    .or_else(|| ev.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let ev_org = ev
                    .get("of.org")
                    .or_else(|| ev.get("org"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(org);
                let host_id = ev
                    .get("host.id")
                    .or_else(|| ev.get("host_id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(&self.machine_id);
                let pos = ev
                    .get("gen_ai.agent.name")
                    .or_else(|| ev.get("position"))
                    .and_then(|v| v.as_str());
                let src = ev
                    .get("of.source")
                    .or_else(|| ev.get("source"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("of");
                let pl_str = ev
                    .get("of.payload")
                    .or_else(|| ev.get("payload"))
                    .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "{}".into()))
                    .unwrap_or_else(|| "{}".into());
                json!({
                    "type": "event",
                    "data": {
                        "event_id": event_id,
                        "ts": ts,
                        "name": name,
                        "org": ev_org,
                        "host_id": host_id,
                        "position": pos,
                        "source": src,
                        "payload": pl_str,
                        "record": rec_str,
                    }
                })
            })
            .collect();
        let batch_body = json!({
            "batch_id": Uuid::now_v7().to_string(),
            "machine_id": self.machine_id,
            "org": org,
            "records": wrapped,
        });
        let raw_json = serde_json::to_vec(&batch_body)?;
        let compressed = zstd::stream::encode_all(raw_json.as_slice(), 3)?;
        let parsed = parse_base_url(&self.base_url)?;
        let query = format!("{}/v1/batches", parsed.base_path);
        let host_hdr = format!("{}:{}", parsed.host, parsed.port);
        let route_file = self
            .config_dir
            .join("servers")
            .join(format!("{}_{}.socket", parsed.host, parsed.port));
        let route = fs::read_to_string(&route_file)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        for attempt in 0..2 {
            let tok = self.get_token(attempt > 0).await?;
            let fut = async {
                let (st, resp_bytes) = if let Some(ref r) = route {
                    if r.starts_with('/') {
                        let unix = UnixStream::connect(r).await?;
                        if parsed.https {
                            let conn = self.tls_connector(&parsed.host, parsed.port)?;
                            let sni = make_server_name(&parsed.host)?;
                            let tls = conn.connect(sni, unix).await?;
                            http1_exchange_custom(
                                tls,
                                "POST",
                                &host_hdr,
                                &query,
                                Some(&tok),
                                Some("application/json"),
                                Some("zstd"),
                                Some(&compressed),
                            )
                            .await?
                        } else {
                            http1_exchange_custom(
                                unix,
                                "POST",
                                &host_hdr,
                                &query,
                                Some(&tok),
                                Some("application/json"),
                                Some("zstd"),
                                Some(&compressed),
                            )
                            .await?
                        }
                    } else if let Some(tcp_target) = r.strip_prefix("tcp:") {
                        let tcp = TcpStream::connect(tcp_target).await?;
                        if parsed.https {
                            let conn = self.tls_connector(&parsed.host, parsed.port)?;
                            let sni = make_server_name(&parsed.host)?;
                            let tls = conn.connect(sni, tcp).await?;
                            http1_exchange_custom(
                                tls,
                                "POST",
                                &host_hdr,
                                &query,
                                Some(&tok),
                                Some("application/json"),
                                Some("zstd"),
                                Some(&compressed),
                            )
                            .await?
                        } else {
                            http1_exchange_custom(
                                tcp,
                                "POST",
                                &host_hdr,
                                &query,
                                Some(&tok),
                                Some("application/json"),
                                Some("zstd"),
                                Some(&compressed),
                            )
                            .await?
                        }
                    } else {
                        return Err(anyhow!("unsupported route {r:?}"));
                    }
                } else {
                    let tcp = TcpStream::connect((parsed.host.as_str(), parsed.port)).await?;
                    if parsed.https {
                        let conn = self.tls_connector(&parsed.host, parsed.port)?;
                        let sni = make_server_name(&parsed.host)?;
                        let tls = conn.connect(sni, tcp).await?;
                        http1_exchange_custom(
                            tls,
                            "POST",
                            &host_hdr,
                            &query,
                            Some(&tok),
                            Some("application/json"),
                            Some("zstd"),
                            Some(&compressed),
                        )
                        .await?
                    } else {
                        http1_exchange_custom(
                            tcp,
                            "POST",
                            &host_hdr,
                            &query,
                            Some(&tok),
                            Some("application/json"),
                            Some("zstd"),
                            Some(&compressed),
                        )
                        .await?
                    }
                };
                let val: Value = serde_json::from_slice(&resp_bytes).unwrap_or_else(|_| {
                    json!({ "raw": String::from_utf8_lossy(&resp_bytes).to_string() })
                });
                Ok::<(u16, Value), anyhow::Error>((st, val))
            };
            let (st, v) = tokio::time::timeout(Duration::from_secs(15), fut).await??;
            if st == 401 && attempt == 0 {
                continue;
            }
            return Ok((st, v));
        }
        Err(anyhow!("batch post unauthorized after token refresh"))
    }
}

fn make_server_name(host: &str) -> Result<ServerName<'static>> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(ServerName::IpAddress(ip.into()));
    }
    Ok(ServerName::try_from(host.to_string())
        .map_err(|e| anyhow!("invalid TLS server name {host:?}: {e}"))?)
}

fn load_seen_ids(state_dir: &Path) -> HashSet<String> {
    let mut set = HashSet::new();
    if let Ok(raw) = fs::read_to_string(state_dir.join("relay-seen.jsonl")) {
        for line in raw.lines() {
            if let Ok(v) = serde_json::from_str::<Value>(line) {
                if let Some(id) = v.get("msg_id").and_then(|x| x.as_str()) {
                    set.insert(id.to_string());
                }
            }
        }
    }
    set
}

fn insert_coord_event_into_of_db(db_path: &Path, rec: &Value, raw_ref: &str) -> Result<bool> {
    let conn = Connection::open(db_path)?;
    conn.execute_batch("PRAGMA busy_timeout=10000;")?;
    let eid = rec
        .get("of.event.id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("missing of.event.id"))?;
    let exists: bool = conn
        .query_row(
            "SELECT 1 FROM event WHERE event_id = ?1",
            params![eid],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if exists {
        return Ok(false);
    }
    let jopt = |k: &str| -> Option<String> {
        rec.get(k)
            .filter(|v| !v.is_null())
            .map(|v| serde_json::to_string(v).unwrap_or_default())
    };
    let sopt = |k: &str| -> Option<&str> { rec.get(k).and_then(|v| v.as_str()) };
    let rec_str = serde_json::to_string(rec)?;
    let changed = conn.execute(
        "INSERT OR IGNORE INTO event VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)",
        params![
            eid,
            sopt("timestamp").unwrap_or(""),
            sopt("event.name").unwrap_or(""),
            rec.get("of.schema").and_then(|v| v.as_i64()).unwrap_or(1),
            sopt("host.id"),
            sopt("host.name"),
            sopt("gen_ai.conversation.id"),
            sopt("gen_ai.agent.name"),
            sopt("of.org"),
            sopt("of.source"),
            sopt("of.harness.name"),
            sopt("of.harness.version"),
            sopt("of.harness.config_dir"),
            sopt("gen_ai.request.model"),
            sopt("of.cwd"),
            jopt("of.workplace"),
            jopt("of.transcript"),
            jopt("of.payload"),
            raw_ref,
            rec_str,
        ],
    )?;
    if changed > 0 {
        // Also index text into event_fts if the table exists
        let mut texts = Vec::new();
        collect_strings(rec.get("of.payload"), &mut texts);
        if !texts.is_empty() {
            let joined = texts.join("\n");
            let _ = conn.execute("INSERT INTO event_fts VALUES (?1, ?2)", params![eid, joined]);
        }
    }
    Ok(changed > 0)
}

fn collect_strings(v: Option<&Value>, out: &mut Vec<String>) {
    match v {
        Some(Value::String(s)) if !s.trim().is_empty() => out.push(s.clone()),
        Some(Value::Array(a)) => {
            for item in a {
                collect_strings(Some(item), out);
            }
        }
        Some(Value::Object(m)) => {
            for val in m.values() {
                collect_strings(Some(val), out);
            }
        }
        _ => {}
    }
}

fn mark_relay_seen_db(db_path: &Path, msg_id: &str, outcome: &str) {
    if let Ok(conn) = Connection::open(db_path) {
        let _ = conn.execute_batch(
            "PRAGMA busy_timeout=5000;
             CREATE TABLE IF NOT EXISTS relay_seen (msg_id TEXT PRIMARY KEY, at TEXT, outcome TEXT);",
        );
        let _ = conn.execute(
            "INSERT OR IGNORE INTO relay_seen VALUES (?1, ?2, ?3)",
            params![msg_id, now_iso(), outcome],
        );
    }
}

fn read_coord_cursor(state_dir: &Path) -> HashMap<String, i64> {
    fs::read_to_string(state_dir.join("coord-cursor.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<HashMap<String, i64>>(&s).ok())
        .unwrap_or_default()
}

fn update_coord_cursor(state_dir: &Path, lock: &Mutex<()>, key: &str, seq: i64) {
    let _g = lock.lock().unwrap();
    let mut cur = read_coord_cursor(state_dir);
    cur.insert(key.to_string(), seq);
    if let Ok(bytes) = serde_json::to_vec(&cur) {
        let _ = atomic_write_0600(&state_dir.join("coord-cursor.json"), &bytes);
    }
}

fn update_heartbeat(state_dir: &Path, ticks: &Arc<Mutex<HashMap<String, f64>>>, loop_name: &str) {
    let snap = {
        let mut m = ticks.lock().unwrap();
        m.insert(loop_name.to_string(), now_epoch());
        m.clone()
    };
    let doc = json!({
        "ts": now_epoch(),
        "pid": std::process::id(),
        "loops": snap,
    });
    let _ = atomic_write_0600(
        &state_dir.join("relay-heartbeat.json"),
        serde_json::to_string(&doc).unwrap_or_default().as_bytes(),
    );
}

/// Load pull-only positions (`<state_dir>/relay-pull-only.json`) that must never be typed into.
/// Returns `Err` if the file exists but cannot be read or parsed (caller fails closed for safety).
fn load_pull_only(state_dir: &Path) -> Result<HashSet<String>> {
    let path = state_dir.join("relay-pull-only.json");
    if !path.exists() {
        return Ok(HashSet::new());
    }
    let raw = fs::read_to_string(&path)
        .with_context(|| format!("reading {}", path.display()))?;
    let v: Value = serde_json::from_str(&raw)
        .with_context(|| format!("parsing {}", path.display()))?;
    let mut out = HashSet::new();
    let arr = if let Some(a) = v.as_array() {
        a
    } else if let Some(a) = v.get("positions").and_then(|x| x.as_array()) {
        a
    } else {
        anyhow::bail!("relay-pull-only.json must be an array or object with 'positions' array");
    };
    for item in arr {
        if let Some(s) = item.as_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                out.insert(trimmed.to_string());
            }
        }
    }
    Ok(out)
}

/// Strip ANSI CSI/OSC escape sequences for terminal screen inspection.
fn strip_ansi_escapes(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'[' => {
                    i += 2;
                    while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                    continue;
                }
                b']' => {
                    i += 2;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                    continue;
                }
                _ => {
                    i += 2;
                    continue;
                }
            }
        }
        if let Some(ch) = input[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Detect active approval / confirmation dialogs in recent pane output so relay never types over them.
fn pane_has_blocking_dialog(plain: &str) -> bool {
    let lower = plain.to_ascii_lowercase();
    for needle in [
        "do you want to proceed?",
        "would you like to ",
        "allow once",
        "yes, allow",
        "esc to cancel",
        "enter to confirm",
        "press enter to confirm",
    ] {
        if lower.contains(needle) {
            return true;
        }
    }
    for line in plain.lines() {
        let t = line.trim_start();
        if let Some(rest) = t.strip_prefix("› ") {
            let mut chars = rest.chars().peekable();
            let mut has_digit = false;
            while matches!(chars.peek(), Some(c) if c.is_ascii_digit()) {
                has_digit = true;
                chars.next();
            }
            if has_digit && chars.next() == Some('.') && chars.next() == Some(' ') {
                return true;
            }
        }
    }
    false
}

/// Read the live bottom of a pane (`--source recent --lines 60 --format ansi`) before typing.
/// Fails closed (returns `Err`) if the pane cannot be read or is showing a blocking dialog.
async fn check_pane_ready(terminal_bin: &str, pane: &str) -> Result<(), String> {
    let read_res = TokioCommand::new(terminal_bin)
        .args(["pane", "read", pane, "--source", "recent", "--lines", "60", "--format", "ansi"])
        .env("OF_AUTOMATION", "1")
        .env("SSH_AUTH_SOCK", "")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await;
    let raw = match read_res {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).to_string(),
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            return Err(format!("pane cannot be read ({err})"));
        }
        Err(e) => return Err(format!("pane read spawn failed: {e}")),
    };
    let plain = strip_ansi_escapes(&raw);
    if plain.trim().is_empty() {
        return Err("pane cannot be read (empty output)".into());
    }
    if pane_has_blocking_dialog(&plain) {
        return Err("pane showing approval or confirmation dialog".into());
    }
    Ok(())
}

async fn deliver_to_pane(
    terminal_bin: &str,
    pane: &str,
    text: &str,
    session_id: &str,
    sender: &str,
    working_ok: bool,
    state_dir: &Path,
) -> (&'static str, String) {
    if terminal_bin.is_empty() {
        return ("failed", "no terminal binary configured".into());
    }
    let mut wait_args = vec![
        "agent".to_string(),
        "wait".to_string(),
        pane.to_string(),
        "--until".to_string(),
        "idle".to_string(),
        "--until".to_string(),
        "done".to_string(),
    ];
    if working_ok {
        wait_args.push("--until".into());
        wait_args.push("working".into());
    }
    wait_args.push("--timeout".into());
    wait_args.push(DELIVER_WAIT_MS.to_string());

    let wait_res = TokioCommand::new(terminal_bin)
        .args(&wait_args)
        .env("OF_AUTOMATION", "1")
        .env("SSH_AUTH_SOCK", "")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await;
    match wait_res {
        Ok(o) if o.status.success() => {}
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            let err_l = err.to_ascii_lowercase();
            if err.is_empty() || err_l.contains("timeout") || err_l.contains("timed out") {
                return ("deferred", "agent busy (not idle or done within 5s)".into());
            }
            return ("failed", format!("terminal wait failed: {err}"));
        }
        Err(e) => return ("failed", format!("terminal wait spawn failed: {e}")),
    }

    // Never type blindly into an unreadable pane or over an approval dialog.
    if let Err(reason) = check_pane_ready(terminal_bin, pane).await {
        return ("deferred", reason);
    }

    let (clean_text, _mentions) = neutralize_mentions(text);
    let digest = sha256_hex(clean_text.trim().as_bytes());
    let mark = json!({
        "ts": now_epoch(),
        "session": session_id,
        "sha256": digest,
        "injector": format!("of-relay:{sender}"),
    });
    let _ = append_line_0600(
        &state_dir.join("injections.jsonl"),
        &mark.to_string(),
    );

    let prompt_res = TokioCommand::new(terminal_bin)
        .args(["agent", "prompt", pane, &clean_text])
        .env("OF_AUTOMATION", "1")
        .env("SSH_AUTH_SOCK", "")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await;
    match prompt_res {
        Ok(o) if o.status.success() => ("delivered", "pane".into()),
        Ok(o) => (
            "failed",
            format!(
                "terminal prompt failed: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            ),
        ),
        Err(e) => ("failed", format!("terminal prompt spawn failed: {e}")),
    }
}

pub async fn run_relay(opts: RelayOpts) -> Result<()> {
    let config_dir = opts.config_dir.unwrap_or_else(|| {
        std::env::var("OF_CONFIG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| expand_home("~/.config/of"))
    });
    let state_dir = opts.state_dir.unwrap_or_else(|| {
        std::env::var("OF_STATE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| expand_home("~/.local/state/of"))
    });
    let orgs_file = opts.orgs_file.unwrap_or_else(|| {
        std::env::var("OF_ORGS")
            .map(PathBuf::from)
            .unwrap_or_else(|_| config_dir.join("orgs.yaml"))
    });
    let terminal_bin = opts
        .terminal_bin
        .or_else(|| std::env::var("OF_TERMINAL_BIN").ok())
        .unwrap_or_default();

    let machine_id = fs::read_to_string(state_dir.join("machine_id"))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| Uuid::now_v7().to_string());

    let ship_doc: ShipDoc = fs::read_to_string(config_dir.join("ship.yaml"))
        .ok()
        .and_then(|s| serde_yaml::from_str(&s).ok())
        .unwrap_or_default();
    let default_server = ship_doc
        .server_url
        .unwrap_or_else(|| "http://127.0.0.1:18200".into())
        .trim_end_matches('/')
        .to_string();

    let orgs_raw = fs::read_to_string(&orgs_file)
        .with_context(|| format!("reading {}", orgs_file.display()))?;
    let orgs_doc: OrgsDoc = serde_yaml::from_str(&orgs_raw)?;
    let mut org_roots: Vec<(String, PathBuf, String)> = Vec::new();
    let mut unique_servers: HashSet<String> = HashSet::new();
    for o in orgs_doc.orgs {
        let Some(name) = o.name.filter(|s| !s.is_empty()) else {
            continue;
        };
        let srv = o
            .server
            .unwrap_or_else(|| default_server.clone())
            .trim_end_matches('/')
            .to_string();
        unique_servers.insert(srv.clone());
        let root = o
            .path
            .map(|p| expand_home(&p))
            .unwrap_or_else(|| PathBuf::from("."));
        org_roots.push((name, root, srv));
    }

    eprintln!(
        "of-relay-rs: machine_id={} orgs={} servers={} terminal={}",
        machine_id,
        org_roots.len(),
        unique_servers.len(),
        if terminal_bin.is_empty() { "none" } else { &terminal_bin }
    );

    let local_holders: Arc<Mutex<HashMap<String, LocalHolder>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let ticks: Arc<Mutex<HashMap<String, f64>>> = Arc::new(Mutex::new(HashMap::new()));
    let cursor_lock = Arc::new(Mutex::new(()));
    let seen_ids: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(load_seen_ids(&state_dir)));

    let mut clients: HashMap<String, CoordHttpClient> = HashMap::new();
    for srv in &unique_servers {
        clients.insert(
            srv.clone(),
            CoordHttpClient::new(
                srv.clone(),
                config_dir.clone(),
                state_dir.clone(),
                machine_id.clone(),
            ),
        );
    }

    // 1. Spawn one coord puller task per (org, server)
    let mut handles = Vec::new();
    for (org, _, srv) in &org_roots {
        let client = clients[srv].clone();
        let org_c = org.clone();
        let srv_c = srv.clone();
        let st_dir = state_dir.clone();
        let cur_lock = Arc::clone(&cursor_lock);
        let ticks_c = Arc::clone(&ticks);
        handles.push(tokio::spawn(async move {
            let key = format!("{srv_c}|{org_c}");
            let db_path = st_dir.join("of.db");
            let mut after = *read_coord_cursor(&st_dir).get(&key).unwrap_or(&0);
            loop {
                let path = format!("/v1/coord?org={org_c}&after={after}&wait=30");
                match client.authed("GET", &path, None, 45).await {
                    Ok((200, val)) => {
                        let last = val.get("last").and_then(|v| v.as_i64()).unwrap_or(0);
                        if after > last {
                            after = 0;
                            update_coord_cursor(&st_dir, &cur_lock, &key, 0);
                            continue;
                        }
                        let next = val.get("next").and_then(|v| v.as_i64()).unwrap_or(after);
                        let events = val
                            .get("events")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default();
                        if !events.is_empty() {
                            let db_p = db_path.clone();
                            let org_in = org_c.clone();
                            let cur_after = after;
                            let store_res = tokio::task::spawn_blocking(move || -> std::result::Result<i64, (i64, String)> {
                                let mut last_ok = cur_after;
                                for e in &events {
                                    let seq = e.get("seq").and_then(|v| v.as_i64()).unwrap_or(last_ok);
                                    if let Some(rec) = e.get("record") {
                                        let rref = format!("coord:{org_in}:{seq}");
                                        if let Err(err) = insert_coord_event_into_of_db(&db_p, rec, &rref) {
                                            return Err((last_ok, err.to_string()));
                                        }
                                    }
                                    if seq > last_ok {
                                        last_ok = seq;
                                    }
                                }
                                Ok(last_ok)
                            })
                            .await;
                            match store_res {
                                Ok(Ok(last_ok)) => {
                                    let target_cursor = next.max(last_ok);
                                    if target_cursor != after {
                                        after = target_cursor;
                                        update_coord_cursor(&st_dir, &cur_lock, &key, after);
                                    }
                                }
                                Ok(Err((last_ok, err_s))) => {
                                    eprintln!("of-relay-rs: coord {org_c} store error (retained after={last_ok}): {err_s}");
                                    if last_ok > after {
                                        after = last_ok;
                                        update_coord_cursor(&st_dir, &cur_lock, &key, after);
                                    }
                                    tokio::time::sleep(Duration::from_secs(5)).await;
                                    continue;
                                }
                                Err(join_err) => {
                                    eprintln!("of-relay-rs: coord {org_c} worker panicked: {join_err}");
                                    tokio::time::sleep(Duration::from_secs(5)).await;
                                    continue;
                                }
                            }
                        } else if next != after {
                            after = next;
                            update_coord_cursor(&st_dir, &cur_lock, &key, after);
                        }
                        update_heartbeat(&st_dir, &ticks_c, &format!("coord:{org_c}"));
                    }
                    Ok((code, body)) => {
                        eprintln!("of-relay-rs: coord {org_c} HTTP {code}: {body}");
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                    Err(e) => {
                        eprintln!("of-relay-rs: coord {org_c} error: {e}");
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                }
            }
        }));
    }

    // 2. Spawn one message delivery poller task per unique server
    for (srv, client) in &clients {
        let client_c = client.clone();
        let holders_c = Arc::clone(&local_holders);
        let seen_c = Arc::clone(&seen_ids);
        let st_dir = state_dir.clone();
        let term = terminal_bin.clone();
        let ticks_c = Arc::clone(&ticks);
        let srv_label = srv.clone();
        handles.push(tokio::spawn(async move {
            let db_path = st_dir.join("of.db");
            loop {
                match client_c.authed("GET", "/v1/messages?wait=30", None, 45).await {
                    Ok((200, val)) => {
                        update_heartbeat(&st_dir, &ticks_c, &format!("poll:{srv_label}"));
                        let msgs = val
                            .get("messages")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default();
                        if msgs.is_empty() {
                            continue;
                        }
                        // Group deliverable messages by recipient position
                        let snapshot = holders_c.lock().unwrap().clone();
                        let mut by_to: HashMap<String, Vec<Value>> = HashMap::new();
                        for m in msgs {
                            let mid = m.get("msg_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                            let to = m.get("to").and_then(|v| v.as_str()).unwrap_or("").to_string();
                            if mid.is_empty() {
                                continue;
                            }
                            if seen_c.lock().unwrap().contains(&mid) {
                                let _ = client_c
                                    .authed(
                                        "POST",
                                        &format!("/v1/messages/{mid}/ack"),
                                        Some(&json!({ "status": "delivered", "reason": "duplicate" })),
                                        15,
                                    )
                                    .await;
                                continue;
                            }
                            let Some(target) = snapshot.get(&to) else {
                                let _ = client_c
                                    .authed(
                                        "POST",
                                        &format!("/v1/messages/{mid}/ack"),
                                        Some(&json!({ "status": "deferred", "retry_after": 60, "reason": "no live holder" })),
                                        15,
                                    )
                                    .await;
                                continue;
                            };
                            if target.kind == "human" {
                                // Persist into local inbox table (explicit columns, v1 8-column schema with reply_to).
                                // Acknowledge delivered ONLY after SQLite confirms the insert.
                                let db_p = db_path.clone();
                                let m_c = m.clone();
                                let write_res = tokio::task::spawn_blocking(move || -> Result<()> {
                                    let conn = Connection::open(&db_p)?;
                                    conn.busy_timeout(Duration::from_secs(5))?;
                                    conn.execute_batch(
                                        "CREATE TABLE IF NOT EXISTS inbox (msg_id TEXT PRIMARY KEY, received_at TEXT,
                                          to_position TEXT, sender TEXT, authority TEXT, text TEXT, reply_to TEXT, read_at TEXT);",
                                    )?;
                                    let _ = conn.execute("ALTER TABLE inbox ADD COLUMN reply_to TEXT", []);
                                    conn.execute(
                                        "INSERT OR IGNORE INTO inbox (msg_id, received_at, to_position, sender, authority, text, reply_to, read_at)
                                         VALUES (?1,?2,?3,?4,?5,?6,?7,NULL)",
                                        params![
                                            m_c.get("msg_id").and_then(|v| v.as_str()).unwrap_or(""),
                                            now_iso(),
                                            m_c.get("to").and_then(|v| v.as_str()).unwrap_or(""),
                                            m_c.get("from").and_then(|v| v.as_str()).unwrap_or(""),
                                            m_c.get("authority").and_then(|v| v.as_str()).unwrap_or("none"),
                                            m_c.get("text").and_then(|v| v.as_str()).unwrap_or(""),
                                            m_c.get("reply_to").and_then(|v| v.as_str()),
                                        ],
                                    )?;
                                    Ok(())
                                })
                                .await;
                                match write_res {
                                    Ok(Ok(())) => {
                                        seen_c.lock().unwrap().insert(mid.clone());
                                        let _ = append_line_0600(
                                            &st_dir.join("relay-seen.jsonl"),
                                            &json!({ "msg_id": mid, "at": now_iso(), "outcome": "inbox", "to": to }).to_string(),
                                        );
                                        let _ = client_c
                                            .authed(
                                                "POST",
                                                &format!("/v1/messages/{mid}/ack"),
                                                Some(&json!({ "status": "delivered", "reason": "inbox" })),
                                                15,
                                            )
                                            .await;
                                    }
                                    Ok(Err(e)) => {
                                        eprintln!("of-relay-rs: inbox write failed for {mid}: {e}");
                                        let _ = client_c
                                            .authed(
                                                "POST",
                                                &format!("/v1/messages/{mid}/ack"),
                                                Some(&json!({ "status": "deferred", "retry_after": 30, "reason": "inbox write failed" })),
                                                15,
                                            )
                                            .await;
                                    }
                                    Err(e) => {
                                        eprintln!("of-relay-rs: inbox task failed for {mid}: {e}");
                                        let _ = client_c
                                            .authed(
                                                "POST",
                                                &format!("/v1/messages/{mid}/ack"),
                                                Some(&json!({ "status": "deferred", "retry_after": 30, "reason": "inbox worker error" })),
                                                15,
                                            )
                                            .await;
                                    }
                                }
                                continue;
                            }
                            by_to.entry(to).or_default().push(m);
                        }

                        let pull_only_res = load_pull_only(&st_dir);
                        for (to, batch) in by_to {
                            if let Err(ref e) = pull_only_res {
                                eprintln!("of-relay-rs: malformed relay-pull-only.json, deferring {to}: {e}");
                                for m in &batch {
                                    let mid = m.get("msg_id").and_then(|v| v.as_str()).unwrap_or("");
                                    let _ = client_c
                                        .authed(
                                            "POST",
                                            &format!("/v1/messages/{mid}/ack"),
                                            Some(&json!({ "status": "deferred", "retry_after": 60, "reason": "malformed relay-pull-only.json" })),
                                            15,
                                        )
                                        .await;
                                }
                                continue;
                            }
                            if let Ok(ref pull_only) = pull_only_res {
                                if pull_only.contains(&to) {
                                    for m in &batch {
                                        let mid = m.get("msg_id").and_then(|v| v.as_str()).unwrap_or("");
                                        let _ = client_c
                                            .authed(
                                                "POST",
                                                &format!("/v1/messages/{mid}/ack"),
                                                Some(&json!({ "status": "deferred", "retry_after": 300, "reason": "pull-only position" })),
                                                15,
                                            )
                                            .await;
                                    }
                                    continue;
                                }
                            }
                            let Some(target) = snapshot.get(&to) else {
                                for m in &batch {
                                    let mid = m.get("msg_id").and_then(|v| v.as_str()).unwrap_or("");
                                    let _ = client_c
                                        .authed(
                                            "POST",
                                            &format!("/v1/messages/{mid}/ack"),
                                            Some(&json!({ "status": "deferred", "retry_after": 60, "reason": "no live holder" })),
                                            15,
                                        )
                                        .await;
                                }
                                continue;
                            };
                            let Some(ref pane) = target.pane else {
                                for m in &batch {
                                    let mid = m.get("msg_id").and_then(|v| v.as_str()).unwrap_or("");
                                    let _ = client_c
                                        .authed(
                                            "POST",
                                            &format!("/v1/messages/{mid}/ack"),
                                            Some(&json!({ "status": "deferred", "retry_after": 60, "reason": "holder has no pane" })),
                                            15,
                                        )
                                        .await;
                                }
                                continue;
                            };
                            let joined_text = batch
                                .iter()
                                .map(format_relay_frame)
                                .collect::<Vec<_>>()
                                .join("\n\n");
                            let working_ok = batch.iter().any(|m| {
                                m.get("created_at")
                                    .and_then(|v| v.as_str())
                                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                                    .map(|dt| (now_epoch() - dt.timestamp() as f64) >= WORKING_AFTER_S)
                                    .unwrap_or(false)
                            });
                            let sender = batch[0]
                                .get("from")
                                .and_then(|v| v.as_str())
                                .unwrap_or("peer");
                            let (status, reason) = deliver_to_pane(
                                &term,
                                pane,
                                &joined_text,
                                target.session_id.as_deref().unwrap_or(""),
                                sender,
                                working_ok,
                                &st_dir,
                            )
                            .await;
                            for m in &batch {
                                let mid = m.get("msg_id").and_then(|v| v.as_str()).unwrap_or("");
                                if status == "delivered" {
                                    seen_c.lock().unwrap().insert(mid.to_string());
                                    let _ = append_line_0600(
                                        &st_dir.join("relay-seen.jsonl"),
                                        &json!({ "msg_id": mid, "at": now_iso(), "outcome": "pane", "to": to }).to_string(),
                                    );
                                    let db_p = db_path.clone();
                                    let mid_s = mid.to_string();
                                    let _ = tokio::task::spawn_blocking(move || {
                                        mark_relay_seen_db(&db_p, &mid_s, "pane");
                                    })
                                    .await;
                                }
                                let ack_body = if status == "deferred" {
                                    json!({ "status": "deferred", "retry_after": DEFER_RETRY_S, "reason": reason })
                                } else {
                                    json!({ "status": status, "reason": reason })
                                };
                                let _ = client_c
                                    .authed("POST", &format!("/v1/messages/{mid}/ack"), Some(&ack_body), 15)
                                    .await;
                            }
                        }
                    }
                    Ok((code, body)) => {
                        eprintln!("of-relay-rs: poll {srv_label} HTTP {code}: {body}");
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                    Err(e) => {
                        eprintln!("of-relay-rs: poll {srv_label} error: {e}");
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                }
            }
        }));
    }

    // 3. Main loop: presence publisher + relay-queues.json + heartbeat
    let mut last_key: Vec<(String, String, String, String)> = Vec::new();
    let mut last_put = 0.0f64;
    loop {
        let mut all_positions = Vec::new();
        for (org, root, _) in &org_roots {
            all_positions.extend(load_positions_from_lock(org, root));
        }
        let agents = query_live_agents(&terminal_bin).await;
        let bound = bind_holders(&all_positions, &agents, &machine_id);
        *local_holders.lock().unwrap() = bound.clone();

        let mut cur_key: Vec<(String, String, String, String)> = bound
            .iter()
            .map(|(k, h)| {
                (
                    k.clone(),
                    h.session_id.clone().unwrap_or_default(),
                    h.pane.clone().unwrap_or_default(),
                    h.kind.clone(),
                )
            })
            .collect();
        cur_key.sort();

        let now = now_epoch();
        let holders_snapshot: Vec<Value> = bound
            .values()
            .map(|h| {
                json!({
                    "org": h.org,
                    "position": h.position,
                    "session_id": h.session_id,
                    "state": h.state,
                    "pane": h.pane,
                    "kind": h.kind,
                })
            })
            .collect();
        let hdoc = json!({
            "at": now,
            "holders": holders_snapshot,
        });
        let _ = atomic_write_0600(
            &state_dir.join("relay-holders.json"),
            serde_json::to_string(&hdoc).unwrap_or_default().as_bytes(),
        );
        if cur_key != last_key || now - last_put >= PRESENCE_REFRESH_S {
            let mut by_srv: HashMap<String, Vec<Value>> = HashMap::new();
            for (org, _, srv) in &org_roots {
                by_srv.entry(srv.clone()).or_default();
                for h in bound.values() {
                    if &h.org == org {
                        by_srv.entry(srv.clone()).or_default().push(json!({
                            "org": h.org,
                            "position": h.position,
                            "session_id": h.session_id,
                            "state": h.state,
                            "pane": h.pane,
                            "kind": h.kind,
                            "aliases": h.aliases,
                        }));
                    }
                }
            }
            let mut all_queued = serde_json::Map::new();
            let mut all_unsent = serde_json::Map::new();
            let mut any_ok = false;
            for (srv, list) in by_srv {
                if let Some(c) = clients.get(&srv) {
                    match c
                        .authed("PUT", "/v1/presence", Some(&json!({ "holders": list })), 20)
                        .await
                    {
                        Ok((200, resp)) => {
                            any_ok = true;
                            if let Some(q) = resp.get("queued").and_then(|v| v.as_object()) {
                                for (k, v) in q {
                                    let mut obj = v.clone();
                                    if let Some(m) = obj.as_object_mut() {
                                        m.insert("at".into(), json!(now));
                                    }
                                    all_queued.insert(k.clone(), obj);
                                }
                            }
                            if let Some(u) = resp.get("unsent").and_then(|v| v.as_object()) {
                                for (k, v) in u {
                                    let mut obj = v.clone();
                                    if let Some(m) = obj.as_object_mut() {
                                        m.insert("at".into(), json!(now));
                                    }
                                    all_unsent.insert(k.clone(), obj);
                                }
                            }
                        }
                        Ok((code, body)) => eprintln!("of-relay-rs: presence {srv} HTTP {code}: {body}"),
                        Err(e) => eprintln!("of-relay-rs: presence {srv} error: {e}"),
                    }
                }
            }
            if any_ok {
                last_key = cur_key;
                last_put = now;
                let qdoc = json!({
                    "at": now,
                    "queues": Value::Object(all_queued),
                    "unsent": Value::Object(all_unsent),
                });
                let _ = atomic_write_0600(
                    &state_dir.join("relay-queues.json"),
                    serde_json::to_string(&qdoc).unwrap_or_default().as_bytes(),
                );
            }
        }
        update_heartbeat(&state_dir, &ticks, "presence");
        tokio::time::sleep(Duration::from_secs(PRESENCE_CHECK_S)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neutralizes_file_mentions_but_preserves_emails() {
        let (out, n) = neutralize_mentions("Check @/etc/passwd and @file.txt, email a.b+1@example.com");
        assert_eq!(n, 2);
        assert!(out.contains("\u{ff20}/etc/passwd"));
        assert!(out.contains("\u{ff20}file.txt"));
        assert!(out.contains("a.b+1@example.com"));
    }

    #[test]
    fn formats_exact_relay_message_frame() {
        let m = json!({
            "msg_id": "m-123",
            "from": "acme:ops_keeper",
            "authority": "none",
            "authority_reason": "no grant",
            "sender_machine": "mach-1",
            "text": "hello world",
            "reply_to": "m-000"
        });
        let f = format_relay_frame(&m);
        assert!(f.starts_with(
            "Message from acme:ops_keeper (via relay, authority: none: no grant; machine mach-1; msg m-123, reply to m-000)\n"
        ));
        assert!(f.contains("\nhello world\n[reply: of send acme:ops_keeper --reply-to m-123 \"…\"]"));
    }

    #[test]
    fn binds_positions_to_live_agents_by_session_id() {
        let positions = vec![
            PositionSpec {
                org: "acme".into(),
                name: "ops_keeper".into(),
                session_id: "sess-1".into(),
                runtime: "agent".into(),
                machine: String::new(),
                aliases: vec!["old_ops".into()],
                status: "active".into(),
                redirect_to: String::new(),
            },
            PositionSpec {
                org: "acme".into(),
                name: "founder_desk".into(),
                session_id: String::new(),
                runtime: "human".into(),
                machine: "mach-1".into(),
                aliases: vec![],
                status: "active".into(),
                redirect_to: String::new(),
            },
        ];
        let agents = vec![LiveAgent {
            pane_id: "w1:p2".into(),
            session_id: "sess-1".into(),
            status: "idle".into(),
            label: "ops_keeper".into(),
        }];
        let bound = bind_holders(&positions, &agents, "mach-1");
        assert_eq!(bound.len(), 2);
        assert_eq!(bound["acme:ops_keeper"].pane.as_deref(), Some("w1:p2"));
        assert_eq!(bound["acme:founder_desk"].kind, "human");
    }

    #[test]
    fn binds_unbound_agent_pane_by_label_fallback_without_stealing_session_match() {
        let positions = vec![
            PositionSpec {
                org: "acme".into(),
                name: "exact_keeper".into(),
                session_id: "sess-exact".into(),
                runtime: "agent".into(),
                machine: "mach-1".into(),
                aliases: vec![],
                status: "active".into(),
                redirect_to: String::new(),
            },
            PositionSpec {
                org: "acme".into(),
                name: "fresh_keeper".into(),
                session_id: String::new(),
                runtime: "agent".into(),
                machine: "mach-1".into(),
                aliases: vec![],
                status: "active".into(),
                redirect_to: String::new(),
            },
            PositionSpec {
                org: "acme".into(),
                name: "restarted_keeper".into(),
                session_id: "sess-stale".into(),
                runtime: "agent".into(),
                machine: String::new(),
                aliases: vec!["legacy_restarted".into()],
                status: "active".into(),
                redirect_to: String::new(),
            },
            PositionSpec {
                org: "acme".into(),
                name: "remote_keeper".into(),
                session_id: String::new(),
                runtime: "agent".into(),
                machine: "other-mach".into(),
                aliases: vec![],
                status: "active".into(),
                redirect_to: String::new(),
            },
        ];
        let agents = vec![
            // Claimed by exact_keeper via session_id even though its label matches fresh_keeper
            LiveAgent {
                pane_id: "w1:p1".into(),
                session_id: "sess-exact".into(),
                status: "done".into(),
                label: "fresh_keeper".into(),
            },
            // Unbound fresh pane matching fresh_keeper by label
            LiveAgent {
                pane_id: "w1:p2".into(),
                session_id: String::new(),
                status: "done".into(),
                label: "fresh_keeper".into(),
            },
            // Unbound restarted pane matching restarted_keeper by alias
            LiveAgent {
                pane_id: "w1:p3".into(),
                session_id: String::new(),
                status: "idle".into(),
                label: "legacy_restarted".into(),
            },
            // Pane whose label matches a position pinned to another machine
            LiveAgent {
                pane_id: "w1:p4".into(),
                session_id: String::new(),
                status: "done".into(),
                label: "remote_keeper".into(),
            },
        ];
        let bound = bind_holders(&positions, &agents, "mach-1");
        assert_eq!(bound["acme:exact_keeper"].pane.as_deref(), Some("w1:p1"));
        assert_eq!(bound["acme:exact_keeper"].session_id.as_deref(), Some("sess-exact"));
        assert_eq!(bound["acme:fresh_keeper"].pane.as_deref(), Some("w1:p2"));
        assert_eq!(bound["acme:fresh_keeper"].session_id.as_deref(), Some("pane:w1:p2"));
        assert_eq!(bound["acme:restarted_keeper"].pane.as_deref(), Some("w1:p3"));
        assert_eq!(bound["acme:restarted_keeper"].session_id.as_deref(), Some("pane:w1:p3"));
        assert!(!bound.contains_key("acme:remote_keeper"));
    }

    #[test]
    fn decodes_http1_content_length_and_chunked_responses() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{\"ok\":true}";
        let (st, body) = decode_http1_response(plain).unwrap();
        assert_eq!(st, 200);
        assert_eq!(body, b"{\"ok\":true}");

        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\n{\"ok\"\r\n6\r\n:true}\r\n0\r\n\r\n";
        let (st2, body2) = decode_http1_response(chunked).unwrap();
        assert_eq!(st2, 200);
        assert_eq!(body2, b"{\"ok\":true}");
    }
}
