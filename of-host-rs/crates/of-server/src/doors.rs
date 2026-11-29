//! Generic, zero-opinion Credential & Reverse-Proxy Doors for `of-supervisor`.
//!
//! Configured purely by whatever JSON manifest the organization's locked `"doors"`
//! command returns (zero hardcoded package, org, or tool names in Rust).
//!
//! Two generic primitives:
//! 1. `http_proxies`: loopback HTTP/1.1 (+ Upgrade/SPDY/WebSocket) reverse proxy to an
//!    upstream TLS endpoint, swapping per-identity ephemeral door Bearer tokens for real
//!    upstream Bearer tokens held strictly in supervisor RAM, emitting zero-secret client
//!    config files and audit-logging every request to SQLite.
//! 2. `token_doors`: Unix-socket (`doors.sock`, `0o600`) short-lived RS256 JWT -> Bearer
//!    token broker cached purely in supervisor RAM (zero token or lock files on disk).

use crate::decisions::StoreDir;
use crate::supervisor::bind_private_unix_socket;
use anyhow::{anyhow, Context, Result};
use axum::extract::{Path as AxumPath, State};
use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64URL};
use base64::Engine;
use of_lua_core::{collect_verified_lib_sources, eval_call, find_command, grants::load_active_grants};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::Cursor;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio_rustls::TlsConnector;

const MAX_REQ_HEAD_BYTES: usize = 64 * 1024;
const MAX_DOOR_LINE_BYTES: u64 = 64 * 1024;
const MAX_STREAM_FRAME_BYTES: usize = 4 * 1024 * 1024;

pub const STREAM_FRAME_STDIN: u8 = 0;
pub const STREAM_FRAME_STDOUT: u8 = 1;
pub const STREAM_FRAME_STDERR: u8 = 2;
pub const STREAM_FRAME_EOF_STDIN: u8 = 3;
pub const STREAM_FRAME_EXIT: u8 = 4;

pub async fn write_stream_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    tag: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    if payload.len() > MAX_STREAM_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "stream frame exceeds maximum length",
        ));
    }
    let len = payload.len() as u32;
    let mut hdr = [0u8; 5];
    hdr[0] = tag;
    hdr[1..5].copy_from_slice(&len.to_be_bytes());
    w.write_all(&hdr).await?;
    if !payload.is_empty() {
        w.write_all(payload).await?;
    }
    Ok(())
}

pub async fn read_stream_frame<R: AsyncRead + Unpin>(
    r: &mut R,
) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let mut tag = [0u8; 1];
    let n = r.read(&mut tag).await?;
    if n == 0 {
        return Ok(None);
    }
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_STREAM_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "stream frame exceeds maximum length",
        ));
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        r.read_exact(&mut payload).await?;
    }
    Ok(Some((tag[0], payload)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSshArgs {
    pub target: String,
    pub command: String,
    pub stdin_null: bool,
}

/// Parse OpenSSH-compatible CLI arguments (`[ssh-opts...] [user@]target cmd...`),
/// discarding client-supplied auth/user/config flags because the supervisor enforces
/// its own key, user, known_hosts, and host allowlist.
pub fn parse_ssh_cli_args(args: &[String]) -> Result<ParsedSshArgs> {
    const VALUE_FLAGS: &[char] = &[
        'b', 'B', 'c', 'D', 'E', 'e', 'F', 'I', 'i', 'J', 'L', 'l', 'm', 'O', 'o', 'P', 'p', 'Q',
        'R', 'S', 'W', 'w',
    ];
    let mut i = 0usize;
    let mut stdin_null = false;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            i += 1;
            break;
        }
        if a.starts_with('-') && a.len() >= 2 && !a.starts_with("--") {
            let mut chars = a[1..].chars();
            let first = chars.next().unwrap_or(' ');
            if VALUE_FLAGS.contains(&first) {
                if a.len() == 2 {
                    i += 2;
                } else {
                    i += 1;
                }
            } else {
                if a[1..].contains('n') {
                    stdin_null = true;
                }
                i += 1;
            }
            continue;
        }
        break;
    }
    if i >= args.len() {
        return Err(anyhow!("missing target host in remote exec arguments"));
    }
    let raw_target = &args[i];
    let target = raw_target
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(raw_target)
        .to_string();
    let command = args[i + 1..].join(" ");
    if command.trim().is_empty() {
        return Err(anyhow!(
            "remote command is required (interactive login shells are disabled on exec doors)"
        ));
    }
    Ok(ParsedSshArgs {
        target,
        command,
        stdin_null,
    })
}

const STATIC_INVOKE_LUA: &str = r#"
return {
  invoke = function(mod_path, fn_name, args)
    local m = require(mod_path)
    local fn = type(m) == "table" and m[fn_name] or nil
    if type(fn) ~= "function" then
      error("no function " .. tostring(mod_path) .. "." .. tostring(fn_name))
    end
    return fn(table.unpack(args or {}))
  end,
}
"#;

#[derive(Debug, Deserialize)]
pub struct DoorManifest {
    #[serde(default)]
    pub socket: Option<String>,
    #[serde(default)]
    pub http_proxies: Vec<HttpProxySpec>,
    #[serde(default)]
    pub token_doors: Vec<TokenDoorSpec>,
    #[serde(default)]
    pub exec_doors: Vec<ExecDoorSpec>,
    #[serde(default)]
    pub mcp_doors: Vec<McpDoorSpec>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct McpDoorSpec {
    pub name: String,
    pub bind: String,
    #[serde(default)]
    pub upstream_url: Option<String>,
    #[serde(default)]
    pub oauth_file: Option<String>,
    #[serde(default)]
    pub bearer_token_file: Option<String>,
    #[serde(default)]
    pub headers_helper_cmd: Option<String>,
    #[serde(default)]
    pub emit_tokens_dir: Option<String>,
    /// Optional loopback-only compatibility path (e.g. `"/mcp"`) that maps to the door's
    /// `"default"` profile (still enforcing full tool policy + audit logging). Off by default.
    #[serde(default)]
    pub default_compat_path: Option<String>,
    #[serde(default)]
    pub profiles: Vec<McpProfileSpec>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct McpProfileSpec {
    pub name: String,
    #[serde(default)]
    pub identities: Vec<String>,
    #[serde(default)]
    pub allow_tools: Vec<String>,
    #[serde(default)]
    pub deny_tools: Vec<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct ExecDoorSpec {
    pub name: String,
    #[serde(default)]
    pub emit_tokens_dir: Option<String>,
    #[serde(default)]
    pub profiles: Vec<ExecProfileSpec>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct ExecProfileSpec {
    pub name: String,
    pub identity_file: String,
    pub known_hosts_file: String,
    pub default_user: String,
    #[serde(default)]
    pub hosts: HashMap<String, String>,
    #[serde(default)]
    pub identities: Vec<String>,
    #[serde(default = "default_exec_timeout")]
    pub timeout_seconds: u64,
}

fn default_exec_timeout() -> u64 {
    60
}

#[derive(Debug, Deserialize)]
pub struct HttpProxySpec {
    pub name: String,
    pub bind: String,
    #[serde(default)]
    pub upstream_host: String,
    #[serde(default = "default_https_port")]
    pub upstream_port: u16,
    #[serde(default)]
    pub upstream_sni: Option<String>,
    #[serde(default)]
    pub use_system_roots: bool,
    #[serde(default)]
    pub auth_header_prefix: Option<String>,
    #[serde(default)]
    pub allowed_methods: Vec<String>,
    #[serde(default)]
    pub deny_path_patterns: Vec<String>,
    #[serde(default)]
    pub context_name: Option<String>,
    #[serde(default)]
    pub emit_client_configs_dir: Option<String>,
    #[serde(default)]
    pub default_symlink_path: Option<String>,
    #[serde(default)]
    pub profiles: Vec<ProxyProfileSpec>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct ProxyProfileSpec {
    pub name: String,
    #[serde(default)]
    pub source_client_config: Option<String>,
    #[serde(default)]
    pub ca_pem_path: Option<String>,
    #[serde(default)]
    pub bearer_token_path: Option<String>,
    #[serde(default)]
    pub auth_header_prefix: Option<String>,
    #[serde(default)]
    pub headers_json_file: Option<String>,
    #[serde(default)]
    pub header_map: HashMap<String, String>,
    #[serde(default)]
    pub token_helper_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub token_ttl_seconds: Option<u64>,
    #[serde(default)]
    pub default: bool,
    #[serde(default)]
    pub identities: Vec<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct TokenDoorSpec {
    pub name: String,
    pub kind: String,
    pub issuer: String,
    pub pem_path: String,
    pub exchange_host: String,
    #[serde(default = "default_https_port")]
    pub exchange_port: u16,
    pub exchange_path: String,
    #[serde(default = "default_ttl")]
    pub ttl_seconds: u64,
    #[serde(default)]
    pub credential_host: Option<String>,
    #[serde(default)]
    pub credential_username: Option<String>,
    #[serde(default)]
    pub extra_headers: HashMap<String, String>,
    #[serde(default)]
    pub emit_tokens_dir: Option<String>,
    #[serde(default)]
    pub identities: Option<Vec<String>>,
}

fn default_https_port() -> u16 {
    443
}
fn default_ttl() -> u64 {
    3300
}

fn expand_home(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        PathBuf::from(home).join(rest)
    } else {
        PathBuf::from(p)
    }
}

fn random_door_token() -> Result<String> {
    let mut buf = [0u8; 32];
    let mut f = fs::File::open("/dev/urandom").context("opening /dev/urandom")?;
    std::io::Read::read_exact(&mut f, &mut buf)?;
    Ok(hex::encode(buf))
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

#[derive(Clone)]
struct DynamicTokenSource {
    cmd: Vec<String>,
    ttl_seconds: u64,
    cache: Arc<Mutex<Option<CachedToken>>>,
}

#[derive(Clone)]
struct BoundIdentity {
    identity: String,
    profile: String,
    upstream_token: String,
    auth_header_prefix: String,
    extra_headers: Vec<(String, String)>,
    dynamic_token: Option<DynamicTokenSource>,
}

struct LoadedClientCred {
    ca_pem: Option<Vec<u8>>,
    token: String,
    extra_headers: Vec<(String, String)>,
    upstream_host: Option<String>,
    upstream_port: Option<u16>,
    dynamic_token: Option<DynamicTokenSource>,
}

fn run_helper_command(cmd_argv: &[String]) -> Result<String> {
    if cmd_argv.is_empty() {
        return Err(anyhow!("empty helper command"));
    }
    let bin = expand_home(&cmd_argv[0]);
    let mut cmd = Command::new(&bin);
    for arg in &cmd_argv[1..] {
        cmd.arg(expand_home(arg));
    }
    let out = cmd
        .env("SSH_AUTH_SOCK", "")
        .env("OF_AUTOMATION", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("spawning credential helper {}", bin.display()))?;
    if !out.status.success() {
        return Err(anyhow!(
            "credential helper {} failed (exit {:?})",
            bin.display(),
            out.status.code()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn parse_bearer_from_helper_output(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("credential helper returned empty output"));
    }
    if trimmed.starts_with('{') {
        let v: Value = serde_json::from_str(trimmed).context("parsing JSON from credential helper")?;
        if let Some(tok) = v.get("token").or_else(|| v.get("access_token")).and_then(|x| x.as_str()) {
            return Ok(tok.trim().to_string());
        }
        if let Some(obj) = v.as_object() {
            for (k, val) in obj {
                if k.eq_ignore_ascii_case("authorization") {
                    if let Some(s) = val.as_str() {
                        let s = s.trim();
                        if let Some(rest) = s.strip_prefix("Bearer ").or_else(|| s.strip_prefix("bearer ")) {
                            return Ok(rest.trim().to_string());
                        }
                        return Ok(s.to_string());
                    }
                }
            }
        }
        return Err(anyhow!("credential helper JSON missing token or Authorization header"));
    }
    Ok(trimmed.to_string())
}

/// Extract CA PEM and upstream auth credentials from kubeconfig, explicit files,
/// multi-header JSON file, or dynamic token helper command.
fn load_profile_cred(spec: &ProxyProfileSpec, use_system_roots: bool) -> Result<LoadedClientCred> {
    if let Some(cmd) = &spec.token_helper_cmd {
        let raw = run_helper_command(cmd)?;
        let (token, ca_pem, upstream_host, upstream_port) = if raw.starts_with('{') {
            let v: Value = serde_json::from_str(&raw).context("parsing token helper JSON")?;
            let tok = v
                .get("token")
                .or_else(|| v.get("access_token"))
                .and_then(|x| x.as_str())
                .ok_or_else(|| anyhow!("token helper JSON missing 'token'"))?
                .trim()
                .to_string();
            let ca = v
                .get("ca_pem")
                .and_then(|x| x.as_str())
                .map(|s| s.as_bytes().to_vec())
                .or_else(|| {
                    v.get("ca_pem_b64")
                        .and_then(|x| x.as_str())
                        .and_then(|b| B64.decode(b.trim()).ok())
                });
            let uh = v.get("upstream_host").and_then(|x| x.as_str()).map(|s| s.trim().to_string());
            let up = v.get("upstream_port").and_then(|x| x.as_u64()).map(|p| p as u16);
            (tok, ca, uh, up)
        } else {
            (raw, None, None, None)
        };
        let ca_final = match ca_pem {
            Some(c) => Some(c),
            None if use_system_roots => None,
            None => match &spec.ca_pem_path {
                Some(p) => Some(fs::read(expand_home(p))?),
                None => return Err(anyhow!("profile {} missing ca_pem from helper or ca_pem_path", spec.name)),
            },
        };
        let ttl = spec.token_ttl_seconds.unwrap_or(45);
        let dyn_src = DynamicTokenSource {
            cmd: cmd.clone(),
            ttl_seconds: ttl,
            cache: Arc::new(Mutex::new(Some(CachedToken {
                token: token.clone(),
                expires_at: Instant::now() + Duration::from_secs(ttl),
            }))),
        };
        return Ok(LoadedClientCred {
            ca_pem: ca_final,
            token,
            extra_headers: Vec::new(),
            upstream_host,
            upstream_port,
            dynamic_token: Some(dyn_src),
        });
    }
    if let Some(src) = &spec.source_client_config {
        let path = expand_home(src);
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("reading source client config {}", path.display()))?;
        let doc: serde_yaml::Value = serde_yaml::from_str(&raw)
            .with_context(|| format!("parsing YAML client config {}", path.display()))?;
        let ca_b64 = doc
            .get("clusters")
            .and_then(|v| v.as_sequence())
            .and_then(|s| s.first())
            .and_then(|c| c.get("cluster"))
            .and_then(|c| c.get("certificate-authority-data"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing certificate-authority-data in {}", path.display()))?;
        let token = doc
            .get("users")
            .and_then(|v| v.as_sequence())
            .and_then(|s| s.first())
            .and_then(|u| u.get("user"))
            .and_then(|u| u.get("token"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing user.token in {}", path.display()))?
            .trim()
            .to_string();
        let ca_pem = B64
            .decode(ca_b64.trim())
            .with_context(|| format!("decoding base64 CA in {}", path.display()))?;
        return Ok(LoadedClientCred {
            ca_pem: Some(ca_pem),
            token,
            extra_headers: Vec::new(),
            upstream_host: None,
            upstream_port: None,
            dynamic_token: None,
        });
    }
    let ca_pem = if use_system_roots && spec.ca_pem_path.is_none() {
        None
    } else {
        let ca_path = expand_home(
            spec.ca_pem_path
                .as_deref()
                .ok_or_else(|| anyhow!("profile {} missing source_client_config or ca_pem_path", spec.name))?,
        );
        Some(fs::read(&ca_path)?)
    };
    if let Some(hj) = &spec.headers_json_file {
        let path = expand_home(hj);
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("reading headers_json_file {}", path.display()))?;
        let v: Value = serde_json::from_str(&raw)
            .with_context(|| format!("parsing headers_json_file {}", path.display()))?;
        let mut hdrs = Vec::new();
        let mut keys: Vec<&String> = spec.header_map.keys().collect();
        keys.sort();
        for hdr_name in keys {
            let json_key = &spec.header_map[hdr_name];
            let val = v
                .get(json_key)
                .and_then(|x| x.as_str())
                .ok_or_else(|| anyhow!("headers_json_file missing field {:?} for header {:?}", json_key, hdr_name))?
                .trim()
                .to_string();
            hdrs.push((hdr_name.clone(), val));
        }
        return Ok(LoadedClientCred {
            ca_pem,
            token: String::new(),
            extra_headers: hdrs,
            upstream_host: None,
            upstream_port: None,
            dynamic_token: None,
        });
    }
    let tok_path = expand_home(
        spec.bearer_token_path
            .as_deref()
            .ok_or_else(|| anyhow!("profile {} missing bearer_token_path", spec.name))?,
    );
    Ok(LoadedClientCred {
        ca_pem,
        token: fs::read_to_string(&tok_path)?.trim().to_string(),
        extra_headers: Vec::new(),
        upstream_host: None,
        upstream_port: None,
        dynamic_token: None,
    })
}

fn write_zero_secret_client_config(
    path: &Path,
    bind: &str,
    context_name: &str,
    identity: &str,
    door_token: &str,
) -> Result<()> {
    // Use path-prefix door token (`/d/<token>`) so modern client-go (which refuses sending
    // Bearer headers over plain loopback HTTP) authenticates every REST/watch/exec/port-forward call.
    let body = format!(
        "apiVersion: v1\nkind: Config\nclusters:\n- name: {context_name}\n  cluster:\n    server: http://{bind}/d/{door_token}\ncontexts:\n- name: {context_name}\n  context:\n    cluster: {context_name}\n    user: {identity}\ncurrent-context: {context_name}\nusers:\n- name: {identity}\n  user: {{}}\n"
    );
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, body)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

fn build_tls_connector_from_ca(ca_pem: &[u8]) -> Result<TlsConnector> {
    let mut roots = RootCertStore::empty();
    let mut cursor = Cursor::new(ca_pem);
    let certs: Vec<_> = rustls_pemfile::certs(&mut cursor).collect::<std::result::Result<Vec<_>, _>>()?;
    if certs.is_empty() {
        return Err(anyhow!("no CA certificates found in PEM"));
    }
    for cert in certs {
        roots.add(cert)?;
    }
    let cfg = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(cfg)))
}

fn build_webpki_tls_connector() -> TlsConnector {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let cfg = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    TlsConnector::from(Arc::new(cfg))
}

fn parse_server_name(sni: &str) -> Result<ServerName<'static>> {
    if let Ok(ip) = sni.parse::<IpAddr>() {
        Ok(ServerName::IpAddress(ip.into()))
    } else {
        ServerName::try_from(sni.to_string()).map_err(|_| anyhow!("invalid SNI host: {sni:?}"))
    }
}

#[derive(Clone, Default)]
struct ProxyPolicy {
    allowed_methods: Vec<String>,
    deny_path_patterns: Vec<String>,
}

#[derive(Debug)]
enum ProxyRewriteErr {
    Unauthorized(&'static str),
    MethodNotAllowed(String),
    Forbidden(String),
}

async fn resolve_bound_upstream_token(bound: &BoundIdentity) -> Result<String> {
    if let Some(dyn_src) = &bound.dynamic_token {
        let mut guard = dyn_src.cache.lock().await;
        if let Some(c) = guard.as_ref() {
            if c.expires_at > Instant::now() + Duration::from_secs(5) {
                return Ok(c.token.clone());
            }
        }
        let cmd = dyn_src.cmd.clone();
        let raw = tokio::task::spawn_blocking(move || run_helper_command(&cmd)).await??;
        let tok = parse_bearer_from_helper_output(&raw)?;
        *guard = Some(CachedToken {
            token: tok.clone(),
            expires_at: Instant::now() + Duration::from_secs(dyn_src.ttl_seconds),
        });
        return Ok(tok);
    }
    Ok(bound.upstream_token.clone())
}

/// Rewrite an HTTP/1.1 request head, authenticating the caller's door bearer token, enforcing
/// optional method/path policy, and swapping in the real upstream auth headers + upstream Host header.
fn rewrite_http1_head_with_policy(
    head_bytes: &[u8],
    bindings: &[(String, BoundIdentity)],
    upstream_host_hdr: &str,
    policy: &ProxyPolicy,
    resolved_token_override: Option<&str>,
) -> std::result::Result<(Vec<u8>, BoundIdentity, String, String), ProxyRewriteErr> {
    let head_str = std::str::from_utf8(head_bytes).map_err(|_| ProxyRewriteErr::Unauthorized("non-utf8 request head"))?;
    let mut lines = head_str.split("\r\n");
    let req_line = lines.next().ok_or(ProxyRewriteErr::Unauthorized("empty request"))?;
    let mut req_parts = req_line.split_whitespace();
    let method = req_parts.next().ok_or(ProxyRewriteErr::Unauthorized("missing method"))?.to_string();
    let raw_target = req_parts.next().ok_or(ProxyRewriteErr::Unauthorized("missing target"))?;
    let version = req_parts.next().ok_or(ProxyRewriteErr::Unauthorized("missing version"))?;
    if !version.starts_with("HTTP/1.") {
        return Err(ProxyRewriteErr::Unauthorized("unsupported HTTP version"));
    }

    // Support both `/d/<door_token>/<rest>` path-prefix auth and `Authorization: Bearer <door_token>`
    let (path_tok, target): (Option<&str>, String) = if let Some(after) = raw_target.strip_prefix("/d/") {
        match after.find('/') {
            Some(idx) => (Some(&after[..idx]), after[idx..].to_string()),
            None => match after.find('?') {
                Some(qidx) => (Some(&after[..qidx]), format!("/{}", &after[qidx..])),
                None => (Some(after), "/".to_string()),
            },
        }
    } else {
        (None, raw_target.to_string())
    };

    let mut caller_tok: Option<&str> = path_tok;
    let mut is_upgrade = false;
    let mut kept_headers: Vec<&str> = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        let Some((name, val)) = line.split_once(':') else {
            return Err(ProxyRewriteErr::Unauthorized("malformed header"));
        };
        let lower = name.trim().to_ascii_lowercase();
        let val_t = val.trim();
        if lower == "authorization" {
            if caller_tok.is_none() {
                if let Some(b) = val_t.strip_prefix("Bearer ") {
                    caller_tok = Some(b.trim());
                }
            }
            continue;
        }
        if lower == "host" {
            continue;
        }
        if lower == "connection" && val_t.to_ascii_lowercase().contains("upgrade") {
            is_upgrade = true;
        }
        if lower == "upgrade" {
            is_upgrade = true;
        }
        if lower == "connection" && !is_upgrade {
            continue;
        }
        kept_headers.push(line);
    }

    let Some(tok) = caller_tok else {
        return Err(ProxyRewriteErr::Unauthorized("missing bearer token"));
    };
    let bound = bindings
        .iter()
        .find(|(k, _)| ct_eq(k.as_bytes(), tok.as_bytes()))
        .map(|(_, v)| v.clone())
        .ok_or(ProxyRewriteErr::Unauthorized("invalid bearer token"))?;

    if !policy.allowed_methods.is_empty()
        && !policy
            .allowed_methods
            .iter()
            .any(|m| m.eq_ignore_ascii_case(&method))
    {
        return Err(ProxyRewriteErr::MethodNotAllowed(format!(
            "method {method} is not allowed by door policy"
        )));
    }
    if policy
        .deny_path_patterns
        .iter()
        .any(|pat| glob_match_ci(pat, &target))
    {
        return Err(ProxyRewriteErr::Forbidden(format!(
            "path {target} is denied by door policy"
        )));
    }

    let injected_names: Vec<String> = bound
        .extra_headers
        .iter()
        .map(|(k, _)| k.to_ascii_lowercase())
        .collect();

    let mut out = String::with_capacity(head_bytes.len() + 256);
    out.push_str(&format!("{method} {target} {version}\r\n"));
    out.push_str(&format!("Host: {upstream_host_hdr}\r\n"));
    let effective_tok = resolved_token_override.unwrap_or(&bound.upstream_token);
    if !effective_tok.is_empty() {
        out.push_str(&format!(
            "Authorization: {}{}\r\n",
            bound.auth_header_prefix, effective_tok
        ));
    }
    for (k, v) in &bound.extra_headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    if !is_upgrade {
        out.push_str("Connection: close\r\n");
    }
    for h in kept_headers {
        if let Some((hname, _)) = h.split_once(':') {
            if injected_names.iter().any(|n| n == &hname.trim().to_ascii_lowercase()) {
                continue;
            }
        }
        out.push_str(h);
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    Ok((out.into_bytes(), bound, method, target))
}

#[cfg(test)]
fn rewrite_http1_head(
    head_bytes: &[u8],
    bindings: &[(String, BoundIdentity)],
    upstream_host_hdr: &str,
) -> std::result::Result<(Vec<u8>, BoundIdentity, String, String), &'static str> {
    rewrite_http1_head_with_policy(
        head_bytes,
        bindings,
        upstream_host_hdr,
        &ProxyPolicy::default(),
        None,
    )
    .map_err(|_| "proxy rewrite failed")
}

async fn handle_http_proxy_conn<S>(
    mut client: S,
    door_name: String,
    org: String,
    stores: Arc<StoreDir>,
    bindings: Arc<Vec<(String, BoundIdentity)>>,
    policy: Arc<ProxyPolicy>,
    tls: TlsConnector,
    upstream_addr: String,
    upstream_sni: ServerName<'static>,
    upstream_host_hdr: String,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() >= MAX_REQ_HEAD_BYTES {
            let _ = client.write_all(b"HTTP/1.1 431 Request Header Fields Too Large\r\nConnection: close\r\n\r\n").await;
            return;
        }
        match client.read(&mut tmp).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    };

    // First pass validates caller token + method/path policy
    let (mut rewritten, bound, method, target) =
        match rewrite_http1_head_with_policy(&buf[..head_end], &bindings, &upstream_host_hdr, &policy, None) {
            Ok(v) => v,
            Err(ProxyRewriteErr::Unauthorized(reason)) => {
                let body = format!("{{\"error\":\"{reason}\"}}\n");
                let resp = format!(
                    "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = client.write_all(resp.as_bytes()).await;
                return;
            }
            Err(ProxyRewriteErr::MethodNotAllowed(reason)) => {
                let body = format!("{{\"error\":\"{reason}\"}}\n");
                let resp = format!(
                    "HTTP/1.1 405 Method Not Allowed\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = client.write_all(resp.as_bytes()).await;
                return;
            }
            Err(ProxyRewriteErr::Forbidden(reason)) => {
                let body = format!("{{\"error\":\"{reason}\"}}\n");
                let resp = format!(
                    "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = client.write_all(resp.as_bytes()).await;
                return;
            }
        };

    // If the bound identity uses a dynamic token helper (e.g. short-lived STS/OIDC token), refresh in RAM if expired
    if bound.dynamic_token.is_some() {
        match resolve_bound_upstream_token(&bound).await {
            Ok(fresh_tok) => {
                if let Ok((r2, _, _, _)) = rewrite_http1_head_with_policy(
                    &buf[..head_end],
                    &bindings,
                    &upstream_host_hdr,
                    &policy,
                    Some(&fresh_tok),
                ) {
                    rewritten = r2;
                }
            }
            Err(e) => {
                let body = format!("{{\"error\":\"dynamic token refresh failed: {e}\"}}\n");
                let resp = format!(
                    "HTTP/1.1 502 Bad Gateway\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = client.write_all(resp.as_bytes()).await;
                return;
            }
        }
    }
    let trailing = &buf[head_end..];

    // Audit-log asynchronously to SQLite (never blocks the hot proxy path)
    let stores_c = Arc::clone(&stores);
    let org_c = org.clone();
    let actor = bound.identity.clone();
    let stream_id = format!("door:{door_name}:{actor}");
    let audit_payload = json!({
        "door": door_name,
        "profile": bound.profile,
        "method": method,
        "path": target,
    });
    tokio::task::spawn_blocking(move || {
        let _ = stores_c.record_audit_event(&org_c, &stream_id, "of.door_request", &actor, &audit_payload);
    });

    let tcp_up = match TcpStream::connect(&upstream_addr).await {
        Ok(s) => s,
        Err(e) => {
            let body = format!("{{\"error\":\"upstream connect failed: {e}\"}}\n");
            let resp = format!(
                "HTTP/1.1 502 Bad Gateway\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = client.write_all(resp.as_bytes()).await;
            return;
        }
    };
    let mut tls_up = match tls.connect(upstream_sni, tcp_up).await {
        Ok(s) => s,
        Err(e) => {
            let body = format!("{{\"error\":\"upstream TLS handshake failed: {e}\"}}\n");
            let resp = format!(
                "HTTP/1.1 502 Bad Gateway\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = client.write_all(resp.as_bytes()).await;
            return;
        }
    };

    if tls_up.write_all(&rewritten).await.is_err() {
        return;
    }
    if !trailing.is_empty() && tls_up.write_all(trailing).await.is_err() {
        return;
    }
    let _ = tokio::io::copy_bidirectional(&mut client, &mut tls_up).await;
}

async fn start_http_proxy(spec: HttpProxySpec, org: String, stores: Arc<StoreDir>) -> Result<String> {
    let unix_bind: Option<PathBuf> = spec.bind.strip_prefix("unix:").map(expand_home);
    let tcp_bind: Option<SocketAddr> = if unix_bind.is_none() {
        let addr: SocketAddr = spec
            .bind
            .parse()
            .with_context(|| format!("invalid bind address {:?} for proxy {}", spec.bind, spec.name))?;
        if !addr.ip().is_loopback() {
            return Err(anyhow!("refusing non-loopback proxy bind {} for door {}", addr, spec.name));
        }
        Some(addr)
    } else {
        None
    };
    let config_host_port = if unix_bind.is_some() {
        "127.0.0.1:18320".to_string()
    } else {
        spec.bind.clone()
    };

    let mut first_ca: Option<Vec<u8>> = None;
    let mut helper_upstream_host: Option<String> = None;
    let mut helper_upstream_port: Option<u16> = None;
    let mut loaded_profiles = 0usize;
    let mut bindings: Vec<(String, BoundIdentity)> = Vec::new();
    let emit_dir = spec.emit_client_configs_dir.as_deref().map(expand_home);
    if let Some(dir) = &emit_dir {
        fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    let ctx_name = spec.context_name.clone().unwrap_or_else(|| spec.name.clone());

    for prof in &spec.profiles {
        let cred = match load_profile_cred(prof, spec.use_system_roots) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("of-doors: skipping proxy profile {}/{}: {e}", spec.name, prof.name);
                continue;
            }
        };
        loaded_profiles += 1;
        if first_ca.is_none() {
            first_ca = cred.ca_pem;
        }
        if helper_upstream_host.is_none() {
            helper_upstream_host = cred.upstream_host;
        }
        if helper_upstream_port.is_none() {
            helper_upstream_port = cred.upstream_port;
        }
        let prefix = prof
            .auth_header_prefix
            .clone()
            .or_else(|| spec.auth_header_prefix.clone())
            .unwrap_or_else(|| "Bearer ".to_string());
        let mut ids = prof.identities.clone();
        if prof.default && !ids.iter().any(|x| x == "default") {
            ids.insert(0, "default".to_string());
        }
        for id in ids {
            let door_tok = if let Some(dir) = &emit_dir {
                load_or_create_stable_token(&dir.join(format!("{id}.token")))?
            } else {
                random_door_token()?
            };
            bindings.push((
                door_tok.clone(),
                BoundIdentity {
                    identity: id.clone(),
                    profile: prof.name.clone(),
                    upstream_token: cred.token.clone(),
                    auth_header_prefix: prefix.clone(),
                    extra_headers: cred.extra_headers.clone(),
                    dynamic_token: cred.dynamic_token.clone(),
                },
            ));
            if let Some(dir) = &emit_dir {
                let out_path = dir.join(format!("{id}.kubeconfig"));
                write_zero_secret_client_config(&out_path, &config_host_port, &ctx_name, &id, &door_tok)?;
            }
        }
    }

    if let (Some(dir), Some(sym)) = (&emit_dir, &spec.default_symlink_path) {
        let def_cfg = dir.join("default.kubeconfig");
        if def_cfg.is_file() {
            let sym_path = expand_home(sym);
            if let Some(parent) = sym_path.parent() {
                fs::create_dir_all(parent)?;
            }
            if sym_path.is_symlink() || sym_path.is_file() {
                let _ = fs::remove_file(&sym_path);
            }
            #[cfg(unix)]
            let _ = std::os::unix::fs::symlink(&def_cfg, &sym_path);
        }
    }

    if loaded_profiles == 0 {
        return Err(anyhow!("door {} loaded 0 valid profiles", spec.name));
    }
    let tls = if let Some(ca_pem) = first_ca {
        build_tls_connector_from_ca(&ca_pem)?
    } else if spec.use_system_roots {
        build_webpki_tls_connector()
    } else {
        return Err(anyhow!("door {} missing CA PEM and use_system_roots is false", spec.name));
    };
    let eff_host = if !spec.upstream_host.trim().is_empty() {
        spec.upstream_host.clone()
    } else {
        helper_upstream_host
            .ok_or_else(|| anyhow!("door {} missing upstream_host (neither configured nor returned by helper)", spec.name))?
    };
    let eff_port = helper_upstream_port.unwrap_or(spec.upstream_port);
    let sni_str = spec
        .upstream_sni
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| eff_host.clone());
    let upstream_sni = parse_server_name(&sni_str)?;
    let upstream_addr = format!("{eff_host}:{eff_port}");
    let upstream_host_hdr = if eff_port == 443 {
        eff_host.clone()
    } else {
        format!("{eff_host}:{eff_port}")
    };

    let bindings_arc = Arc::new(bindings);
    let policy_arc = Arc::new(ProxyPolicy {
        allowed_methods: spec.allowed_methods.clone(),
        deny_path_patterns: spec.deny_path_patterns.clone(),
    });
    let door_name = spec.name.clone();
    let count = bindings_arc.len();

    if let Some(sock_path) = unix_bind {
        #[cfg(unix)]
        {
            let listener = bind_private_unix_socket(&sock_path)?;
            eprintln!(
                "of-doors: http_proxy '{}' listening on unix:{} -> {} ({} identities)",
                door_name,
                sock_path.display(),
                upstream_addr,
                count
            );
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else { continue };
                    let dn = door_name.clone();
                    let org_c = org.clone();
                    let st_c = Arc::clone(&stores);
                    let b_c = Arc::clone(&bindings_arc);
                    let pol_c = Arc::clone(&policy_arc);
                    let tls_c = tls.clone();
                    let ua = upstream_addr.clone();
                    let sni_c = upstream_sni.clone();
                    let host_c = upstream_host_hdr.clone();
                    tokio::spawn(async move {
                        handle_http_proxy_conn(stream, dn, org_c, st_c, b_c, pol_c, tls_c, ua, sni_c, host_c).await;
                    });
                }
            });
            return Ok(spec.name);
        }
        #[cfg(not(unix))]
        {
            let _ = sock_path;
            return Err(anyhow!("unix socket proxy bind is supported on Unix only"));
        }
    }

    let bind_addr = tcp_bind.expect("validated tcp bind");
    let listener = TcpListener::bind(bind_addr).await?;
    eprintln!(
        "of-doors: http_proxy '{}' listening on {} -> {} ({} identities)",
        door_name, bind_addr, upstream_addr, count
    );

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { continue };
            let dn = door_name.clone();
            let org_c = org.clone();
            let st_c = Arc::clone(&stores);
            let b_c = Arc::clone(&bindings_arc);
            let pol_c = Arc::clone(&policy_arc);
            let tls_c = tls.clone();
            let ua = upstream_addr.clone();
            let sni_c = upstream_sni.clone();
            let uh = upstream_host_hdr.clone();
            tokio::spawn(async move {
                handle_http_proxy_conn(stream, dn, org_c, st_c, b_c, pol_c, tls_c, ua, sni_c, uh).await;
            });
        }
    });

    Ok(spec.name)
}

struct CachedToken {
    token: String,
    expires_at: Instant,
}

struct TokenDoorRuntime {
    spec: TokenDoorSpec,
    bindings: Vec<(String, String)>,
    cache: Mutex<Option<CachedToken>>,
}

fn verify_token_door_caller(bindings: &[(String, String)], dtok: &str) -> Result<String, String> {
    if dtok.is_empty() {
        return Err("unauthorized: missing door_token".into());
    }
    let b = dtok.as_bytes();
    for (expected, identity) in bindings {
        let a = expected.as_bytes();
        if a.len() == b.len() {
            let mut diff = 0u8;
            for (x, y) in a.iter().zip(b.iter()) {
                diff |= x ^ y;
            }
            if diff == 0 {
                return Ok(identity.clone());
            }
        }
    }
    Err("unauthorized: invalid door_token".into())
}

fn sign_rs256_jwt(issuer: &str, pem_path: &Path) -> Result<String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let hdr = B64URL.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
    let payload = B64URL.encode(format!(r#"{{"iat":{},"exp":{},"iss":"{}"}}"#, now - 60, now + 540, issuer));
    let signing_input = format!("{hdr}.{payload}");

    let mut child = Command::new("openssl")
        .args(["dgst", "-sha256", "-sign"])
        .arg(pem_path)
        .env("SSH_AUTH_SOCK", "")
        .env("OF_AUTOMATION", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawning openssl for RS256 signing")?;
    if let Some(mut stdin) = child.stdin.take() {
        std::io::Write::write_all(&mut stdin, signing_input.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(anyhow!(
            "openssl signing failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let sig = B64URL.encode(&out.stdout);
    Ok(format!("{signing_input}.{sig}"))
}

async fn exchange_jwt_for_token(spec: &TokenDoorSpec) -> Result<String> {
    let pem = expand_home(&spec.pem_path);
    let issuer = spec.issuer.clone();
    let jwt = tokio::task::spawn_blocking(move || sign_rs256_jwt(&issuer, &pem)).await??;

    let tls = build_webpki_tls_connector();
    let sni = parse_server_name(&spec.exchange_host)?;
    let raw = tokio::time::timeout(Duration::from_secs(30), async {
        let tcp = TcpStream::connect((spec.exchange_host.as_str(), spec.exchange_port)).await?;
        let mut stream = tls.connect(sni, tcp).await?;

        let mut extra = String::new();
        for (k, v) in &spec.extra_headers {
            extra.push_str(&format!("{k}: {v}\r\n"));
        }
        let req = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n{}User-Agent: of-supervisor-doors/1.0\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}",
            spec.exchange_path, spec.exchange_host, jwt, extra
        );
        stream.write_all(req.as_bytes()).await?;
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await?;
        Ok::<Vec<u8>, anyhow::Error>(buf)
    })
    .await
    .map_err(|_| anyhow!("token exchange timed out after 30s"))??;

    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow!("malformed HTTP response from token exchange"))?;
    let head = std::str::from_utf8(&raw[..sep]).unwrap_or("");
    let status_line = head.lines().next().unwrap_or("");
    let body_raw = &raw[sep + 4..];

    // Support both plain JSON and Transfer-Encoding: chunked responses
    let body_bytes = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        decode_chunked(body_raw)?
    } else {
        body_raw.to_vec()
    };

    if !status_line.contains(" 200 ") && !status_line.contains(" 201 ") {
        return Err(anyhow!(
            "token exchange HTTP error ({status_line}): {}",
            String::from_utf8_lossy(&body_bytes).chars().take(240).collect::<String>()
        ));
    }
    let val: Value = serde_json::from_slice(&body_bytes)?;
    let tok = val
        .get("token")
        .or_else(|| val.get("access_token"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("token exchange response missing 'token' field"))?;
    Ok(tok.to_string())
}

fn decode_chunked(input: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < input.len() {
        let Some(crlf) = input[i..].windows(2).position(|w| w == b"\r\n") else { break };
        let size_str = std::str::from_utf8(&input[i..i + crlf])?.split(';').next().unwrap_or("").trim();
        let sz = usize::from_str_radix(size_str, 16)?;
        i += crlf + 2;
        if sz == 0 {
            break;
        }
        if i + sz > input.len() {
            return Err(anyhow!("truncated chunked body"));
        }
        out.extend_from_slice(&input[i..i + sz]);
        i += sz + 2;
    }
    Ok(out)
}

async fn get_or_mint_token(
    rt: &TokenDoorRuntime,
    actor: &str,
    org: &str,
    stores: &Arc<StoreDir>,
) -> Result<String> {
    let mut guard = rt.cache.lock().await;
    if let Some(c) = guard.as_ref() {
        if c.expires_at > Instant::now() + Duration::from_secs(300) {
            return Ok(c.token.clone());
        }
    }
    let tok = exchange_jwt_for_token(&rt.spec).await?;
    *guard = Some(CachedToken {
        token: tok.clone(),
        expires_at: Instant::now() + Duration::from_secs(rt.spec.ttl_seconds),
    });
    let stores_c = Arc::clone(stores);
    let org_c = org.to_string();
    let dn = rt.spec.name.clone();
    let actor_c = actor.to_string();
    tokio::task::spawn_blocking(move || {
        let _ = stores_c.record_audit_event(
            &org_c,
            &format!("door:{dn}"),
            "of.door_token_mint",
            &actor_c,
            &json!({ "door": dn, "actor": actor_c }),
        );
    });
    Ok(tok)
}

#[derive(Clone)]
struct BoundExecIdentity {
    identity: String,
    profile: ExecProfileSpec,
}

fn resolve_exec_target<'a>(
    bindings: &'a [(String, BoundExecIdentity)],
    door_token: &str,
    target: &str,
) -> std::result::Result<(&'a BoundExecIdentity, &'a str), &'static str> {
    let bound = bindings
        .iter()
        .find(|(k, _)| ct_eq(k.as_bytes(), door_token.as_bytes()))
        .map(|(_, v)| v)
        .ok_or("invalid exec door token")?;
    let resolved = bound
        .profile
        .hosts
        .get(target)
        .map(|s| s.as_str())
        .ok_or("target host not in profile allowlist")?;
    Ok((bound, resolved))
}

async fn run_scoped_remote_exec(
    door_name: &str,
    bound: &BoundExecIdentity,
    target: &str,
    resolved_host: &str,
    remote_cmd: &str,
    org: &str,
    stores: &Arc<StoreDir>,
) -> Value {
    let key_path = expand_home(&bound.profile.identity_file);
    let kh_path = expand_home(&bound.profile.known_hosts_file);
    if !key_path.is_file() {
        return json!({ "ok": false, "error": format!("missing key file {}", key_path.display()) });
    }
    let user_host = if resolved_host.contains('@') {
        resolved_host.to_string()
    } else {
        format!("{}@{}", bound.profile.default_user, resolved_host)
    };
    let timeout_s = bound.profile.timeout_seconds.clamp(5, 300);

    let mut cmd = tokio::process::Command::new("/usr/bin/ssh");
    cmd.env("SSH_AUTH_SOCK", "")
        .env("OF_AUTOMATION", "1")
        .args([
            "-F", "/dev/null",
            "-o", "BatchMode=yes",
            "-o", "IdentityAgent=none",
            "-o", "IdentitiesOnly=yes",
            "-o", "ForwardAgent=no",
            "-o", "StrictHostKeyChecking=yes",
            "-o", "ConnectTimeout=10",
            "-o", &format!("UserKnownHostsFile={}", kh_path.display()),
            "-i",
        ])
        .arg(&key_path)
        .arg(&user_host)
        .arg("--")
        .arg(remote_cmd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let res = tokio::time::timeout(Duration::from_secs(timeout_s), cmd.output()).await;
    let (exit_code, stdout, stderr, err_opt) = match res {
        Ok(Ok(out)) => (
            out.status.code().unwrap_or(1),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
            None,
        ),
        Ok(Err(e)) => (127, String::new(), String::new(), Some(format!("exec spawn failed: {e}"))),
        Err(_) => (124, String::new(), String::new(), Some(format!("remote exec timed out after {timeout_s}s"))),
    };

    let stores_c = Arc::clone(stores);
    let org_c = org.to_string();
    let actor = bound.identity.clone();
    let stream_id = format!("door:{door_name}:{actor}");
    let preview: String = remote_cmd.chars().take(180).collect();
    let audit = json!({
        "door": door_name,
        "profile": bound.profile.name,
        "target": target,
        "host": resolved_host,
        "cmd": preview,
        "exit_code": exit_code,
    });
    tokio::task::spawn_blocking(move || {
        let _ = stores_c.record_audit_event(&org_c, &stream_id, "of.door_exec", &actor, &audit);
    });

    if let Some(err) = err_opt {
        json!({ "ok": false, "exit_code": exit_code, "error": err })
    } else {
        json!({ "ok": true, "exit_code": exit_code, "stdout": stdout, "stderr": stderr })
    }
}

async fn run_scoped_remote_stream(
    door_name: &str,
    bound: &BoundExecIdentity,
    target: &str,
    resolved_host: &str,
    remote_cmd: &str,
    org: &str,
    stores: &Arc<StoreDir>,
    mut reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    mut writer: tokio::net::unix::OwnedWriteHalf,
) {
    let key_path = expand_home(&bound.profile.identity_file);
    let kh_path = expand_home(&bound.profile.known_hosts_file);
    if !key_path.is_file() {
        let mut msg = json!({ "ok": false, "error": format!("missing key file {}", key_path.display()) }).to_string();
        msg.push('\n');
        let _ = writer.write_all(msg.as_bytes()).await;
        return;
    }
    if remote_cmd.trim().is_empty() {
        let mut msg = json!({ "ok": false, "error": "remote command is required" }).to_string();
        msg.push('\n');
        let _ = writer.write_all(msg.as_bytes()).await;
        return;
    }

    let user_host = if resolved_host.contains('@') {
        resolved_host.to_string()
    } else {
        format!("{}@{}", bound.profile.default_user, resolved_host)
    };
    let timeout_s = bound.profile.timeout_seconds.max(600).min(3600);

    let mut cmd = tokio::process::Command::new("/usr/bin/ssh");
    cmd.env("SSH_AUTH_SOCK", "")
        .env("OF_AUTOMATION", "1")
        .args([
            "-F", "/dev/null",
            "-T",
            "-o", "BatchMode=yes",
            "-o", "IdentityAgent=none",
            "-o", "IdentitiesOnly=yes",
            "-o", "ForwardAgent=no",
            "-o", "StrictHostKeyChecking=yes",
            "-o", "ConnectTimeout=10",
            "-o", &format!("UserKnownHostsFile={}", kh_path.display()),
            "-i",
        ])
        .arg(&key_path)
        .arg(&user_host)
        .arg("--")
        .arg(remote_cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let mut msg = json!({ "ok": false, "error": format!("exec spawn failed: {e}") }).to_string();
            msg.push('\n');
            let _ = writer.write_all(msg.as_bytes()).await;
            return;
        }
    };

    if writer.write_all(b"{\"ok\":true}\n").await.is_err() || writer.flush().await.is_err() {
        let _ = child.kill().await;
        return;
    }

    let child_stdin = child.stdin.take();
    let child_stdout = child.stdout.take();
    let child_stderr = child.stderr.take();

    let (tx, mut rx) = tokio::sync::mpsc::channel::<(u8, Vec<u8>)>(64);

    let writer_task = tokio::spawn(async move {
        let mut failed = false;
        while let Some((tag, payload)) = rx.recv().await {
            if write_stream_frame(&mut writer, tag, &payload).await.is_err() {
                failed = true;
                break;
            }
            if rx.is_empty() && writer.flush().await.is_err() {
                failed = true;
                break;
            }
        }
        (writer, failed)
    });

    let tx_out = tx.clone();
    let stdout_task = tokio::spawn(async move {
        let mut total = 0u64;
        if let Some(mut out) = child_stdout {
            let mut buf = vec![0u8; 32 * 1024];
            loop {
                match out.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        total += n as u64;
                        if tx_out.send((STREAM_FRAME_STDOUT, buf[..n].to_vec())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
        total
    });

    let tx_err = tx.clone();
    let stderr_task = tokio::spawn(async move {
        let mut total = 0u64;
        if let Some(mut err) = child_stderr {
            let mut buf = vec![0u8; 32 * 1024];
            loop {
                match err.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        total += n as u64;
                        if tx_err.send((STREAM_FRAME_STDERR, buf[..n].to_vec())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
        total
    });

    let stdin_task = tokio::spawn(async move {
        let mut total = 0u64;
        let mut cin = child_stdin;
        loop {
            match read_stream_frame(&mut reader).await {
                Ok(Some((STREAM_FRAME_STDIN, payload))) => {
                    total += payload.len() as u64;
                    if let Some(ref mut sin) = cin {
                        if sin.write_all(&payload).await.is_err() {
                            cin = None;
                        }
                    }
                }
                Ok(Some((STREAM_FRAME_EOF_STDIN, _))) | Ok(None) | Err(_) => {
                    drop(cin);
                    break;
                }
                Ok(Some(_)) => {}
            }
        }
        total
    });

    let exit_code: i32 = match tokio::time::timeout(Duration::from_secs(timeout_s), child.wait()).await {
        Ok(Ok(status)) => status.code().unwrap_or(1),
        Ok(Err(_)) => 127,
        Err(_) => {
            let _ = child.kill().await;
            let _ = tx
                .send((
                    STREAM_FRAME_STDERR,
                    format!("of-doors: remote stream timed out after {timeout_s}s\n").into_bytes(),
                ))
                .await;
            124
        }
    };

    let bytes_out = tokio::time::timeout(Duration::from_secs(2), stdout_task)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or(0);
    let bytes_err = tokio::time::timeout(Duration::from_secs(2), stderr_task)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or(0);
    stdin_task.abort();
    let bytes_in = stdin_task.await.unwrap_or(0);

    drop(tx);
    if let Ok((mut writer, false)) = writer_task.await {
        let _ = write_stream_frame(&mut writer, STREAM_FRAME_EXIT, &exit_code.to_be_bytes()).await;
        let _ = writer.flush().await;
    }

    let stores_c = Arc::clone(stores);
    let org_c = org.to_string();
    let actor = bound.identity.clone();
    let stream_id = format!("door:{door_name}:{actor}");
    let preview: String = remote_cmd.chars().take(180).collect();
    let audit = json!({
        "door": door_name,
        "profile": bound.profile.name,
        "target": target,
        "host": resolved_host,
        "cmd": preview,
        "stream": true,
        "bytes_in": bytes_in,
        "bytes_out": bytes_out + bytes_err,
        "exit_code": exit_code,
    });
    tokio::task::spawn_blocking(move || {
        let _ = stores_c.record_audit_event(&org_c, &stream_id, "of.door_exec", &actor, &audit);
    });
}

async fn start_doors_socket(
    sock_path: PathBuf,
    token_specs: Vec<TokenDoorSpec>,
    exec_specs: Vec<ExecDoorSpec>,
    org: String,
    stores: Arc<StoreDir>,
) -> Result<Vec<String>> {
    let listener = bind_private_unix_socket(&sock_path)?;
    let mut tok_map: HashMap<String, Arc<TokenDoorRuntime>> = HashMap::new();
    let mut active_names = Vec::new();
    for s in token_specs {
        let emit_dir = s.emit_tokens_dir.as_deref().map(expand_home);
        if let Some(dir) = &emit_dir {
            fs::create_dir_all(dir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            }
        }
        let ids: Vec<String> = match &s.identities {
            Some(list) if !list.is_empty() => list.clone(),
            _ => vec!["default".to_string()],
        };
        let mut bindings = Vec::new();
        for id in ids {
            let dtok = if let Some(dir) = &emit_dir {
                load_or_create_stable_token(&dir.join(format!("{id}.token")))?
            } else {
                random_door_token()?
            };
            bindings.push((dtok, id));
        }
        active_names.push(format!("token:{}", s.name));
        tok_map.insert(
            s.name.clone(),
            Arc::new(TokenDoorRuntime {
                spec: s,
                bindings,
                cache: Mutex::new(None),
            }),
        );
    }

    let mut exec_map: HashMap<String, Arc<Vec<(String, BoundExecIdentity)>>> = HashMap::new();
    for es in exec_specs {
        let emit_dir = es.emit_tokens_dir.as_deref().map(expand_home);
        if let Some(dir) = &emit_dir {
            fs::create_dir_all(dir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            }
        }
        let mut bindings = Vec::new();
        for prof in es.profiles {
            let key_p = expand_home(&prof.identity_file);
            if !key_p.is_file() {
                eprintln!("of-doors: skipping exec profile {}/{}: missing key {}", es.name, prof.name, key_p.display());
                continue;
            }
            for id in &prof.identities {
                let dtok = if let Some(dir) = &emit_dir {
                    load_or_create_stable_token(&dir.join(format!("{id}.token")))?
                } else {
                    random_door_token()?
                };
                bindings.push((
                    dtok,
                    BoundExecIdentity {
                        identity: id.clone(),
                        profile: prof.clone(),
                    },
                ));
            }
        }
        if !bindings.is_empty() {
            eprintln!("of-doors: exec door '{}' armed ({} identities)", es.name, bindings.len());
            active_names.push(format!("exec:{}", es.name));
            exec_map.insert(es.name, Arc::new(bindings));
        }
    }

    let doors_map = Arc::new(tok_map);
    let exec_doors_map = Arc::new(exec_map);
    eprintln!(
        "of-doors: socket {} serving {} door(s): {}",
        sock_path.display(),
        active_names.len(),
        active_names.join(", ")
    );

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { continue };
            let dm = Arc::clone(&doors_map);
            let em = Arc::clone(&exec_doors_map);
            let org_c = org.clone();
            let st_c = Arc::clone(&stores);
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                if (&mut reader).take(MAX_DOOR_LINE_BYTES).read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                match serde_json::from_str::<Value>(&line) {
                    Err(e) => {
                        let mut out = json!({ "ok": false, "error": format!("bad JSON: {e}") }).to_string();
                        out.push('\n');
                        let _ = w.write_all(out.as_bytes()).await;
                    }
                    Ok(req) => {
                        let action = req.get("action").and_then(|v| v.as_str()).unwrap_or("token");
                        let door = req.get("door").and_then(|v| v.as_str()).unwrap_or("");
                        if action == "stream" {
                            let dtok = req.get("door_token").and_then(|v| v.as_str()).unwrap_or("");
                            let target = req.get("target").and_then(|v| v.as_str()).unwrap_or("");
                            let cmd_str = req.get("command").and_then(|v| v.as_str()).unwrap_or("");
                            match em.get(door) {
                                None => {
                                    let mut out = json!({ "ok": false, "error": format!("unknown exec door {door:?}") }).to_string();
                                    out.push('\n');
                                    let _ = w.write_all(out.as_bytes()).await;
                                }
                                Some(bindings) => match resolve_exec_target(bindings, dtok, target) {
                                    Err(reason) => {
                                        let mut out = json!({ "ok": false, "error": reason }).to_string();
                                        out.push('\n');
                                        let _ = w.write_all(out.as_bytes()).await;
                                    }
                                    Ok((bound, resolved)) => {
                                        run_scoped_remote_stream(
                                            door, bound, target, resolved, cmd_str, &org_c, &st_c, reader, w,
                                        )
                                        .await;
                                    }
                                },
                            }
                            return;
                        }
                        let resp = if action == "exec" {
                            let dtok = req.get("door_token").and_then(|v| v.as_str()).unwrap_or("");
                            let target = req.get("target").and_then(|v| v.as_str()).unwrap_or("");
                            let cmd_str = req.get("command").and_then(|v| v.as_str()).unwrap_or("");
                            match em.get(door) {
                                None => json!({ "ok": false, "error": format!("unknown exec door {door:?}") }),
                                Some(bindings) => match resolve_exec_target(bindings, dtok, target) {
                                    Err(reason) => json!({ "ok": false, "error": reason }),
                                    Ok((bound, resolved)) => {
                                        run_scoped_remote_exec(door, bound, target, resolved, cmd_str, &org_c, &st_c).await
                                    }
                                },
                            }
                        } else {
                            let dtok = req.get("door_token").and_then(|v| v.as_str()).unwrap_or("");
                            match dm.get(door) {
                                None => json!({ "ok": false, "error": format!("unknown door {door:?}") }),
                                Some(rt) => match verify_token_door_caller(&rt.bindings, dtok) {
                                    Err(reason) => json!({ "ok": false, "error": reason }),
                                    Ok(actor) => match get_or_mint_token(rt, &actor, &org_c, &st_c).await {
                                        Ok(tok) => json!({
                                            "ok": true,
                                            "actor": actor,
                                            "token": tok,
                                            "host": rt.spec.credential_host,
                                            "username": rt.spec.credential_username,
                                        }),
                                        Err(e) => json!({ "ok": false, "error": e.to_string() }),
                                    },
                                },
                            }
                        };
                        let mut out = resp.to_string();
                        out.push('\n');
                        let _ = w.write_all(out.as_bytes()).await;
                    }
                }
            });
        }
    });

    Ok(active_names)
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct OAuthTokenFile {
    #[serde(default)]
    server_name: Option<String>,
    #[serde(default)]
    server_url: Option<String>,
    #[serde(default)]
    issuer: Option<String>,
    #[serde(default)]
    token_endpoint: Option<String>,
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_at: u64,
    #[serde(default)]
    scopes: Vec<String>,
}

#[derive(Clone)]
struct BoundMcpIdentity {
    identity: String,
    profile: String,
    allow_tools: Vec<String>,
    deny_tools: Vec<String>,
}

struct McpDoorState {
    name: String,
    org: String,
    stores: Arc<StoreDir>,
    upstream_url: String,
    oauth_path: Option<PathBuf>,
    oauth: Mutex<Option<OAuthTokenFile>>,
    static_bearer: Option<String>,
    bindings: Vec<(String, BoundMcpIdentity)>,
}

fn load_or_create_stable_token(path: &Path) -> Result<String> {
    if let Ok(raw) = fs::read_to_string(path) {
        let t = raw.trim();
        if t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(t.to_string());
        }
    }
    let tok = random_door_token()?;
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, format!("{tok}\n"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(&tmp, path)?;
    Ok(tok)
}

fn glob_match_ci(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    let s: Vec<char> = text.to_ascii_lowercase().chars().collect();
    let (mut pi, mut si) = (0usize, 0usize);
    let (mut star_pi, mut star_si) = (None::<usize>, 0usize);
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_si = si;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_si += 1;
            si = star_si;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn mcp_tool_allowed(tool_name: &str, allow_tools: &[String], deny_tools: &[String]) -> bool {
    if deny_tools.iter().any(|pat| glob_match_ci(pat, tool_name)) {
        return false;
    }
    if !allow_tools.is_empty() && !allow_tools.iter().any(|pat| glob_match_ci(pat, tool_name)) {
        return false;
    }
    true
}

fn filter_mcp_tools_list_body(body: &[u8], content_type: &str, allow: &[String], deny: &[String]) -> Option<Vec<u8>> {
    if allow.is_empty() && deny.is_empty() {
        return None;
    }
    let filter_obj = |v: &mut Value| -> bool {
        if let Some(tools) = v.pointer_mut("/result/tools").and_then(|t| t.as_array_mut()) {
            tools.retain(|item| {
                item.get("name")
                    .and_then(|n| n.as_str())
                    .map(|n| mcp_tool_allowed(n, allow, deny))
                    .unwrap_or(false)
            });
            return true;
        }
        false
    };
    let filter_val = |v: &mut Value| -> bool {
        if let Some(arr) = v.as_array_mut() {
            let mut any = false;
            for item in arr.iter_mut() {
                if filter_obj(item) {
                    any = true;
                }
            }
            any
        } else {
            filter_obj(v)
        }
    };
    if content_type.to_ascii_lowercase().contains("text/event-stream") {
        let raw = std::str::from_utf8(body).ok()?;
        let mut changed = false;
        let mut out_lines = Vec::new();
        for line in raw.lines() {
            if let Some(rest) = line.strip_prefix("data:") {
                let data_str = rest.strip_prefix(' ').unwrap_or(rest);
                if let Ok(mut v) = serde_json::from_str::<Value>(data_str) {
                    if filter_val(&mut v) {
                        changed = true;
                        out_lines.push(format!("data: {}", v));
                        continue;
                    }
                }
            }
            out_lines.push(line.to_string());
        }
        if changed {
            let mut s = out_lines.join("\n");
            s.push('\n');
            return Some(s.into_bytes());
        }
        return None;
    }
    let mut val: Value = serde_json::from_slice(body).ok()?;
    if filter_val(&mut val) {
        return serde_json::to_vec(&val).ok();
    }
    None
}

enum McpPostDecision {
    Allow {
        rpc_method: String,
        rpc_tool: String,
        has_tools_list: bool,
    },
    DenyTool {
        rpc_id: Value,
        tool: String,
    },
    BadRequest(String),
}

fn inspect_mcp_post_body(body: &[u8], allow_tools: &[String], deny_tools: &[String]) -> McpPostDecision {
    let val: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => return McpPostDecision::BadRequest(format!("invalid JSON-RPC body: {e}")),
    };
    let items: Vec<&Value> = match &val {
        Value::Object(_) => vec![&val],
        Value::Array(arr) if !arr.is_empty() => arr.iter().collect(),
        _ => return McpPostDecision::BadRequest("JSON-RPC body must be an object or non-empty array".into()),
    };
    let mut first_method = String::new();
    let mut first_tool = String::new();
    let mut has_tools_list = false;
    for item in items {
        let Some(obj) = item.as_object() else {
            return McpPostDecision::BadRequest("JSON-RPC batch element must be an object".into());
        };
        let m = obj.get("method").and_then(|x| x.as_str()).unwrap_or("");
        if first_method.is_empty() && !m.is_empty() {
            first_method = m.to_string();
        }
        if m == "tools/list" {
            has_tools_list = true;
        }
        if m == "tools/call" {
            let tool = item
                .pointer("/params/name")
                .and_then(|n| n.as_str())
                .unwrap_or("");
            if first_tool.is_empty() && !tool.is_empty() {
                first_tool = tool.to_string();
            }
            if !mcp_tool_allowed(tool, allow_tools, deny_tools) {
                return McpPostDecision::DenyTool {
                    rpc_id: obj.get("id").cloned().unwrap_or(Value::Null),
                    tool: tool.to_string(),
                };
            }
        }
    }
    McpPostDecision::Allow {
        rpc_method: first_method,
        rpc_tool: first_tool,
        has_tools_list,
    }
}

struct ParsedUrl {
    is_https: bool,
    host: String,
    port: u16,
    path_and_query: String,
}

fn parse_http_url(url: &str) -> Result<ParsedUrl> {
    let (is_https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(anyhow!("unsupported URL scheme: {url:?}"));
    };
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().context("invalid port in URL")?),
        None => (authority.to_string(), if is_https { 443 } else { 80 }),
    };
    Ok(ParsedUrl { is_https, host, port, path_and_query })
}

fn url_encode_form(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

struct ChannelByteStream {
    rx: tokio::sync::mpsc::Receiver<std::io::Result<axum::body::Bytes>>,
}

impl futures_core::Stream for ChannelByteStream {
    type Item = std::io::Result<axum::body::Bytes>;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

struct UpstreamHttpStream {
    status_code: u16,
    content_type: String,
    mcp_session_id: Option<String>,
    is_chunked: bool,
    prefix: Vec<u8>,
    stream: Box<dyn tokio::io::AsyncRead + Unpin + Send>,
}

async fn open_upstream_http(
    method: &str,
    url: &str,
    bearer: Option<&str>,
    content_type: Option<&str>,
    accept: Option<&str>,
    mcp_session_id: Option<&str>,
    body: &[u8],
) -> Result<UpstreamHttpStream> {
    let parsed = parse_http_url(url)?;
    let host_hdr = if (parsed.is_https && parsed.port == 443) || (!parsed.is_https && parsed.port == 80) {
        parsed.host.clone()
    } else {
        format!("{}:{}", parsed.host, parsed.port)
    };
    let mut head = format!(
        "{method} {} HTTP/1.1\r\nHost: {host_hdr}\r\nUser-Agent: of-supervisor-doors/1.0\r\nConnection: close\r\n",
        parsed.path_and_query
    );
    if let Some(tok) = bearer {
        if !tok.is_empty() {
            head.push_str(&format!("Authorization: Bearer {tok}\r\n"));
        }
    }
    if let Some(ct) = content_type {
        head.push_str(&format!("Content-Type: {ct}\r\n"));
    }
    if let Some(acc) = accept {
        head.push_str(&format!("Accept: {acc}\r\n"));
    }
    if let Some(sid) = mcp_session_id {
        head.push_str(&format!("Mcp-Session-Id: {sid}\r\n"));
    }
    if !body.is_empty() || method == "POST" {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");

    let (mut boxed, buf, sep) = tokio::time::timeout(Duration::from_secs(30), async {
        let tcp = TcpStream::connect((parsed.host.as_str(), parsed.port)).await?;
        let mut boxed: Box<dyn tokio::io::AsyncRead + Unpin + Send> = if parsed.is_https {
            let tls = build_webpki_tls_connector();
            let sni = parse_server_name(&parsed.host)?;
            let mut s = tls.connect(sni, tcp).await?;
            s.write_all(head.as_bytes()).await?;
            if !body.is_empty() {
                s.write_all(body).await?;
            }
            s.flush().await?;
            Box::new(s)
        } else {
            let mut s = tcp;
            s.write_all(head.as_bytes()).await?;
            if !body.is_empty() {
                s.write_all(body).await?;
            }
            s.flush().await?;
            Box::new(s)
        };

        // Read ONLY up to the HTTP response header boundary (\r\n\r\n) so SSE streams stay live.
        let mut buf = Vec::with_capacity(4096);
        let mut tmp = [0u8; 4096];
        let sep = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            if buf.len() > 64 * 1024 {
                return Err(anyhow!("upstream HTTP response headers exceeded 64 KiB"));
            }
            let n = boxed.read(&mut tmp).await?;
            if n == 0 {
                return Err(anyhow!("malformed HTTP response from upstream (EOF before headers)"));
            }
            buf.extend_from_slice(&tmp[..n]);
        };
        Ok::<_, anyhow::Error>((boxed, buf, sep))
    })
    .await
    .map_err(|_| anyhow!("upstream HTTP connect/headers timed out after 30s"))??;
    let _ = &mut boxed;

    let head_str = std::str::from_utf8(&buf[..sep]).unwrap_or("");
    let status_line = head_str.lines().next().unwrap_or("");
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(502);

    let mut resp_ct = "application/json".to_string();
    let mut resp_sid: Option<String> = None;
    let mut is_chunked = false;
    for line in head_str.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vt = v.trim();
            if kl == "content-type" {
                resp_ct = vt.to_string();
            } else if kl == "mcp-session-id" {
                resp_sid = Some(vt.to_string());
            } else if kl == "transfer-encoding" && vt.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            }
        }
    }
    let prefix = buf[sep + 4..].to_vec();
    Ok(UpstreamHttpStream {
        status_code,
        content_type: resp_ct,
        mcp_session_id: resp_sid,
        is_chunked,
        prefix,
        stream: boxed,
    })
}

async fn finish_buffered_http(mut up: UpstreamHttpStream) -> Result<(u16, String, Option<String>, Vec<u8>)> {
    let mut raw = up.prefix;
    up.stream.read_to_end(&mut raw).await?;
    let body_bytes = if up.is_chunked {
        decode_chunked(&raw)?
    } else {
        raw
    };
    Ok((up.status_code, up.content_type, up.mcp_session_id, body_bytes))
}

fn spawn_sse_proxy_body(
    mut up: UpstreamHttpStream,
    filter_tools: bool,
    allow_tools: Vec<String>,
    deny_tools: Vec<String>,
) -> axum::body::Body {
    let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<axum::body::Bytes>>(32);
    tokio::spawn(async move {
        let mut raw_buf = up.prefix;
        let mut pending_bytes: Vec<u8> = Vec::new();
        let mut tmp = [0u8; 8192];
        let mut eof = false;

        loop {
            let decoded_chunk: Vec<u8> = if up.is_chunked {
                let mut out = Vec::new();
                let mut consumed = 0usize;
                let mut done_chunked = false;
                while consumed < raw_buf.len() {
                    let Some(crlf) = raw_buf[consumed..].windows(2).position(|w| w == b"\r\n") else {
                        break;
                    };
                    let sz_s = std::str::from_utf8(&raw_buf[consumed..consumed + crlf])
                        .unwrap_or("")
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .trim();
                    let Ok(sz) = usize::from_str_radix(sz_s, 16) else {
                        done_chunked = true;
                        break;
                    };
                    let Some(data_start) = consumed.checked_add(crlf).and_then(|x| x.checked_add(2)) else {
                        done_chunked = true;
                        break;
                    };
                    if sz == 0 {
                        done_chunked = true;
                        consumed = raw_buf.len();
                        break;
                    }
                    let Some(chunk_end) = data_start.checked_add(sz) else {
                        done_chunked = true;
                        break;
                    };
                    let Some(next_off) = chunk_end.checked_add(2) else {
                        done_chunked = true;
                        break;
                    };
                    if next_off > raw_buf.len() {
                        break;
                    }
                    out.extend_from_slice(&raw_buf[data_start..chunk_end]);
                    consumed = next_off;
                }
                if consumed > 0 {
                    raw_buf.drain(..consumed);
                }
                if done_chunked {
                    eof = true;
                }
                out
            } else {
                std::mem::take(&mut raw_buf)
            };

            if !decoded_chunk.is_empty() {
                if filter_tools {
                    pending_bytes.extend_from_slice(&decoded_chunk);
                    let mut out_bytes: Vec<u8> = Vec::new();
                    while let Some(nl) = pending_bytes.iter().position(|&b| b == b'\n') {
                        let line_bytes: Vec<u8> = pending_bytes.drain(..=nl).collect();
                        if let Some(filtered) = filter_mcp_tools_list_body(
                            &line_bytes,
                            "text/event-stream",
                            &allow_tools,
                            &deny_tools,
                        ) {
                            out_bytes.extend_from_slice(&filtered);
                            if !out_bytes.ends_with(b"\n") {
                                out_bytes.push(b'\n');
                            }
                        } else {
                            out_bytes.extend_from_slice(&line_bytes);
                        }
                    }
                    if !out_bytes.is_empty() && tx.send(Ok(axum::body::Bytes::from(out_bytes))).await.is_err() {
                        return;
                    }
                } else if tx.send(Ok(axum::body::Bytes::from(decoded_chunk))).await.is_err() {
                    return;
                }
            }

            if eof {
                if filter_tools && !pending_bytes.is_empty() {
                    let final_out = filter_mcp_tools_list_body(
                        &pending_bytes,
                        "text/event-stream",
                        &allow_tools,
                        &deny_tools,
                    )
                    .unwrap_or(pending_bytes);
                    let _ = tx.send(Ok(axum::body::Bytes::from(final_out))).await;
                }
                break;
            }
            match up.stream.read(&mut tmp).await {
                Ok(0) => {
                    eof = true;
                }
                Ok(n) => {
                    raw_buf.extend_from_slice(&tmp[..n]);
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                    break;
                }
            }
        }
    });
    axum::body::Body::from_stream(ChannelByteStream { rx })
}

async fn send_upstream_http(
    method: &str,
    url: &str,
    bearer: Option<&str>,
    content_type: Option<&str>,
    accept: Option<&str>,
    mcp_session_id: Option<&str>,
    body: &[u8],
) -> Result<(u16, String, Option<String>, Vec<u8>)> {
    let up = open_upstream_http(method, url, bearer, content_type, accept, mcp_session_id, body).await?;
    finish_buffered_http(up).await
}

async fn get_mcp_bearer(state: &McpDoorState, force_refresh: bool) -> Result<Option<String>> {
    if let Some(sb) = &state.static_bearer {
        return Ok(Some(sb.clone()));
    }
    let mut guard = state.oauth.lock().await;
    let Some(oa) = guard.as_mut() else {
        return Ok(None);
    };
    let now_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let exp_s = if oa.expires_at > 1_000_000_000_000 {
        oa.expires_at / 1000
    } else {
        oa.expires_at
    };
    let needs_refresh = force_refresh || oa.access_token.is_empty() || (exp_s > 0 && now_s + 120 >= exp_s);
    if !needs_refresh {
        return Ok(Some(oa.access_token.clone()));
    }

    let token_ep = oa
        .token_endpoint
        .as_deref()
        .ok_or_else(|| anyhow!("OAuth token expired and no token_endpoint configured"))?;
    let refresh_tok = oa
        .refresh_token
        .as_deref()
        .ok_or_else(|| anyhow!("OAuth token expired and no refresh_token available"))?;
    let client_id = oa
        .client_id
        .as_deref()
        .ok_or_else(|| anyhow!("OAuth token expired and no client_id available"))?;

    let mut form = format!(
        "grant_type=refresh_token&refresh_token={}&client_id={}",
        url_encode_form(refresh_tok),
        url_encode_form(client_id)
    );
    if let Some(cs) = oa.client_secret.as_deref() {
        if !cs.is_empty() {
            form.push_str(&format!("&client_secret={}", url_encode_form(cs)));
        }
    }
    let (st, _ct, _sid, resp_body) = send_upstream_http(
        "POST",
        token_ep,
        None,
        Some("application/x-www-form-urlencoded"),
        Some("application/json"),
        None,
        form.as_bytes(),
    )
    .await?;
    if !(200..300).contains(&st) {
        return Err(anyhow!(
            "OAuth refresh failed (HTTP {st}): {}",
            String::from_utf8_lossy(&resp_body).chars().take(240).collect::<String>()
        ));
    }
    let v: Value = serde_json::from_slice(&resp_body)?;
    let new_at = v
        .get("access_token")
        .and_then(|x| x.as_str())
        .ok_or_else(|| anyhow!("OAuth refresh response missing access_token"))?;
    oa.access_token = new_at.to_string();
    if let Some(new_rt) = v.get("refresh_token").and_then(|x| x.as_str()) {
        if !new_rt.is_empty() {
            oa.refresh_token = Some(new_rt.to_string());
        }
    }
    let expires_in = v.get("expires_in").and_then(|x| x.as_u64()).unwrap_or(3600);
    oa.expires_at = now_s + expires_in;

    if let Some(path) = &state.oauth_path {
        let tmp = path.with_extension("tmp");
        let serialized = serde_json::to_string_pretty(&*oa)?;
        if fs::write(&tmp, serialized).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
            }
            let _ = fs::rename(&tmp, path);
        }
    }
    Ok(Some(oa.access_token.clone()))
}

async fn handle_mcp_door_request(
    State(state): State<Arc<McpDoorState>>,
    AxumPath(door_token): AxumPath<String>,
    method: axum::http::Method,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    let Some((_, bound)) = state.bindings.iter().find(|(k, _)| ct_eq(k.as_bytes(), door_token.as_bytes())) else {
        let stores_c = Arc::clone(&state.stores);
        let org_c = state.org.clone();
        let dn = state.name.clone();
        tokio::task::spawn_blocking(move || {
            let _ = stores_c.record_audit_event(
                &org_c,
                &format!("door:{dn}"),
                "of.door_mcp_call",
                "unknown",
                &json!({ "door": dn, "decision": "deny", "reason": "invalid_door_token" }),
            );
        });
        return (StatusCode::UNAUTHORIZED, "{\"error\":\"invalid door token\"}\n").into_response();
    };
    handle_mcp_door_bound(Arc::clone(&state), bound, method, headers, body).await
}

async fn handle_mcp_door_default_compat(
    State(state): State<Arc<McpDoorState>>,
    method: axum::http::Method,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    let Some((_, bound)) = state.bindings.iter().find(|(_, b)| b.identity == "default") else {
        return (StatusCode::UNAUTHORIZED, "{\"error\":\"no default profile configured\"}\n").into_response();
    };
    handle_mcp_door_bound(Arc::clone(&state), bound, method, headers, body).await
}

async fn handle_mcp_door_bound(
    state: Arc<McpDoorState>,
    bound: &BoundMcpIdentity,
    method: axum::http::Method,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use axum::http::{HeaderValue, StatusCode};
    use axum::response::IntoResponse;

    let mut rpc_method = String::new();
    let mut rpc_tool = String::new();
    let mut has_tools_list = false;
    if method == axum::http::Method::POST && !body.is_empty() {
        match inspect_mcp_post_body(&body, &bound.allow_tools, &bound.deny_tools) {
            McpPostDecision::Allow {
                rpc_method: m,
                rpc_tool: t,
                has_tools_list: tl,
            } => {
                rpc_method = m;
                rpc_tool = t;
                has_tools_list = tl;
            }
            McpPostDecision::BadRequest(msg) => {
                return (
                    StatusCode::BAD_REQUEST,
                    [(axum::http::header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
                    json!({ "error": msg }).to_string(),
                )
                    .into_response();
            }
            McpPostDecision::DenyTool { rpc_id, tool } => {
                let stores_c = Arc::clone(&state.stores);
                let org_c = state.org.clone();
                let dn = state.name.clone();
                let id_c = bound.identity.clone();
                let prof_c = bound.profile.clone();
                let tool_c = tool.clone();
                tokio::task::spawn_blocking(move || {
                    let _ = stores_c.record_audit_event(
                        &org_c,
                        &format!("door:{dn}"),
                        "of.door_mcp_call",
                        &id_c,
                        &json!({
                            "door": dn,
                            "profile": prof_c,
                            "method": "tools/call",
                            "tool": tool_c,
                            "decision": "deny",
                            "reason": "tool_denied_by_door_policy",
                        }),
                    );
                });
                let err_body = json!({
                    "jsonrpc": "2.0",
                    "id": rpc_id,
                    "error": {
                        "code": -32001,
                        "message": format!("tool {:?} is denied by door {:?} policy for profile {:?}", tool, state.name, bound.profile),
                    }
                });
                return (
                    StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
                    err_body.to_string(),
                )
                    .into_response();
            }
        }
    }

    let req_ct = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .or(Some("application/json"));
    let req_accept = headers
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .or(Some("application/json, text/event-stream"));
    let req_sid = headers.get("mcp-session-id").and_then(|v| v.to_str().ok());

    let bearer = match get_mcp_bearer(&state, false).await {
        Ok(b) => b,
        Err(e) => {
            return (StatusCode::BAD_GATEWAY, format!("{{\"error\":\"door auth failed: {e}\"}}\n")).into_response();
        }
    };

    let mut upstream_res = open_upstream_http(
        method.as_str(),
        &state.upstream_url,
        bearer.as_deref(),
        req_ct,
        req_accept,
        req_sid,
        &body,
    )
    .await;

    // On HTTP 401 with OAuth configured, force-refresh once and retry
    if matches!(&upstream_res, Ok(up) if up.status_code == 401) && state.oauth_path.is_some() {
        if let Ok(new_bearer) = get_mcp_bearer(&state, true).await {
            upstream_res = open_upstream_http(
                method.as_str(),
                &state.upstream_url,
                new_bearer.as_deref(),
                req_ct,
                req_accept,
                req_sid,
                &body,
            )
            .await;
        }
    }

    let up = match upstream_res {
        Ok(r) => r,
        Err(e) => {
            return (StatusCode::BAD_GATEWAY, format!("{{\"error\":\"upstream error: {e}\"}}\n")).into_response();
        }
    };

    let st = up.status_code;
    let resp_ct = up.content_type.clone();
    let resp_sid = up.mcp_session_id.clone();
    let is_sse = resp_ct.to_ascii_lowercase().contains("text/event-stream");
    let filter_tools = has_tools_list && (200..300).contains(&st);

    let resp_axum_body = if is_sse {
        spawn_sse_proxy_body(up, filter_tools, bound.allow_tools.clone(), bound.deny_tools.clone())
    } else {
        let (_, _, _, mut resp_body) = match finish_buffered_http(up).await {
            Ok(r) => r,
            Err(e) => {
                return (StatusCode::BAD_GATEWAY, format!("{{\"error\":\"upstream body error: {e}\"}}\n")).into_response();
            }
        };
        if filter_tools {
            if let Some(filtered) = filter_mcp_tools_list_body(&resp_body, &resp_ct, &bound.allow_tools, &bound.deny_tools) {
                resp_body = filtered;
            }
        }
        axum::body::Body::from(resp_body)
    };

    let stores_c = Arc::clone(&state.stores);
    let org_c = state.org.clone();
    let dn = state.name.clone();
    let id_c = bound.identity.clone();
    let prof_c = bound.profile.clone();
    let m_c = if rpc_method.is_empty() { method.as_str().to_string() } else { rpc_method };
    let t_c = rpc_tool;
    tokio::task::spawn_blocking(move || {
        let _ = stores_c.record_audit_event(
            &org_c,
            &format!("door:{dn}"),
            "of.door_mcp_call",
            &id_c,
            &json!({
                "door": dn,
                "profile": prof_c,
                "method": m_c,
                "tool": t_c,
                "status": st,
                "decision": "allow",
            }),
        );
    });

    let status = StatusCode::from_u16(st).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut builder = axum::http::Response::builder().status(status);
    if let Ok(hv) = HeaderValue::from_str(&resp_ct) {
        builder = builder.header(axum::http::header::CONTENT_TYPE, hv);
    }
    if let Some(sid) = resp_sid {
        if let Ok(hv) = HeaderValue::from_str(&sid) {
            builder = builder.header("mcp-session-id", hv);
        }
    }
    builder
        .body(resp_axum_body)
        .unwrap_or_else(|_| (StatusCode::INTERNAL_SERVER_ERROR, "response build error").into_response())
}

async fn start_mcp_door(spec: McpDoorSpec, org: String, stores: Arc<StoreDir>) -> Result<String> {
    let bind_addr: SocketAddr = spec
        .bind
        .parse()
        .with_context(|| format!("invalid bind address {:?} for mcp door {}", spec.bind, spec.name))?;
    if !bind_addr.ip().is_loopback() {
        return Err(anyhow!("refusing non-loopback mcp door bind {} for {}", bind_addr, spec.name));
    }

    let (oauth_path, oauth_val) = if let Some(p_str) = &spec.oauth_file {
        let p = expand_home(p_str);
        let raw = fs::read_to_string(&p).with_context(|| format!("reading oauth_file {}", p.display()))?;
        let parsed: OAuthTokenFile = serde_json::from_str(&raw)
            .with_context(|| format!("parsing oauth_file {}", p.display()))?;
        (Some(p), Some(parsed))
    } else {
        (None, None)
    };

    let static_bearer = if let Some(p_str) = &spec.bearer_token_file {
        let p = expand_home(p_str);
        Some(fs::read_to_string(&p)?.trim().to_string())
    } else if let Some(h_cmd) = &spec.headers_helper_cmd {
        let raw = run_helper_command(&[h_cmd.clone()])?;
        Some(parse_bearer_from_helper_output(&raw)?)
    } else {
        None
    };

    let upstream_url = spec
        .upstream_url
        .clone()
        .or_else(|| oauth_val.as_ref().and_then(|o| o.server_url.clone()))
        .ok_or_else(|| anyhow!("mcp door {} missing upstream_url or oauth_file.server_url", spec.name))?;

    let emit_dir = spec.emit_tokens_dir.as_deref().map(expand_home);
    if let Some(dir) = &emit_dir {
        fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
    }

    let mut bindings: Vec<(String, BoundMcpIdentity)> = Vec::new();
    for prof in &spec.profiles {
        for id in &prof.identities {
            let dtok = if let Some(dir) = &emit_dir {
                let tp = dir.join(format!("{id}.token"));
                let tok = load_or_create_stable_token(&tp)?;
                let up = dir.join(format!("{id}.url"));
                let tmp = up.with_extension("tmp");
                fs::write(&tmp, format!("http://{}/d/{tok}\n", spec.bind))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
                }
                fs::rename(&tmp, &up)?;
                tok
            } else {
                random_door_token()?
            };
            bindings.push((
                dtok,
                BoundMcpIdentity {
                    identity: id.clone(),
                    profile: prof.name.clone(),
                    allow_tools: prof.allow_tools.clone(),
                    deny_tools: prof.deny_tools.clone(),
                },
            ));
        }
    }

    let count = bindings.len();
    let door_name = spec.name.clone();
    let state = Arc::new(McpDoorState {
        name: door_name.clone(),
        org,
        stores,
        upstream_url,
        oauth_path,
        oauth: Mutex::new(oauth_val),
        static_bearer,
        bindings,
    });

    let has_default_binding = state.bindings.iter().any(|(_, b)| b.identity == "default");
    let mut router = axum::Router::new()
        .route("/d/:door_token", axum::routing::any(handle_mcp_door_request));
    if has_default_binding {
        if let Some(ref cpath) = spec.default_compat_path {
            let p = cpath.trim();
            if p.starts_with('/') && !p.starts_with("/d/") && p != "/d" {
                router = router.route(p, axum::routing::any(handle_mcp_door_default_compat));
            }
        }
    }
    let router = router.with_state(state);

    let listener = TcpListener::bind(bind_addr).await?;
    eprintln!(
        "of-doors: mcp_door '{}' listening on {} ({} identities)",
        door_name, bind_addr, count
    );
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    Ok(spec.name)
}

/// Discover and launch all doors declared by the organization's locked `"doors"` command.
pub async fn start_declared_doors(
    project: &Path,
    org: &str,
    state_dir: &Path,
    lock: &Value,
    stores: Arc<StoreDir>,
) -> Vec<String> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let Ok((pkg, target)) = find_command(lock, "doors") else {
        return Vec::new();
    };
    let Some((module, function)) = target.split_once(':') else {
        eprintln!("of-doors: invalid doors command target {target:?}");
        return Vec::new();
    };
    let files = match collect_verified_lib_sources(project, lock, &pkg, "lib") {
        Ok(f) => f,
        Err(e) => {
            eprintln!("of-doors: failed to load {pkg} lib sources: {e}");
            return Vec::new();
        }
    };
    // Collect any locked config values declared by the doors package
    let cfg_val = lock
        .pointer(&format!("/{pkg}/configs"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let grants = load_active_grants(project).unwrap_or_else(|_| json!([]));
    let ctx_arg = json!({
        "org": org,
        "project": project.display().to_string(),
        "state_dir": state_dir.display().to_string(),
        "configs": cfg_val,
        "grants": grants,
    });
    let manifest_val = match eval_call(
        files,
        STATIC_INVOKE_LUA,
        "invoke",
        &[
            Value::String(module.to_string()),
            Value::String(function.to_string()),
            Value::Array(vec![ctx_arg]),
        ],
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("of-doors: evaluating {pkg}/{target} failed: {e}");
            return Vec::new();
        }
    };

    let manifest: DoorManifest = match serde_json::from_value(manifest_val) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("of-doors: invalid door manifest from {pkg}: {e}");
            return Vec::new();
        }
    };

    let mut active_doors = Vec::new();
    for proxy in manifest.http_proxies {
        match start_http_proxy(proxy, org.to_string(), Arc::clone(&stores)).await {
            Ok(name) => active_doors.push(format!("http:{name}")),
            Err(e) => eprintln!("of-doors: failed to start http proxy: {e}"),
        }
    }
    for mcp in manifest.mcp_doors {
        match start_mcp_door(mcp, org.to_string(), Arc::clone(&stores)).await {
            Ok(name) => active_doors.push(format!("mcp:{name}")),
            Err(e) => eprintln!("of-doors: failed to start mcp door: {e}"),
        }
    }
    if !manifest.token_doors.is_empty() || !manifest.exec_doors.is_empty() {
        let sock = manifest
            .socket
            .as_deref()
            .map(expand_home)
            .unwrap_or_else(|| state_dir.join("doors").join("doors.sock"));
        match start_doors_socket(sock, manifest.token_doors, manifest.exec_doors, org.to_string(), Arc::clone(&stores)).await {
            Ok(names) => active_doors.extend(names),
            Err(e) => eprintln!("of-doors: failed to start doors socket: {e}"),
        }
    }
    active_doors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_bearer_and_preserves_upgrade() {
        let bindings = vec![(
            "door-tok-123".to_string(),
            BoundIdentity {
                identity: "obs_keeper".into(),
                profile: "obs".into(),
                upstream_token: "real-upstream-secret".into(),
                auth_header_prefix: "Bearer ".into(),
                extra_headers: Vec::new(),
                dynamic_token: None,
            },
        )];
        let req = b"POST /api/v1/namespaces/monitoring/pods/p1/portforward HTTP/1.1\r\nHost: 127.0.0.1:18320\r\nAuthorization: Bearer door-tok-123\r\nConnection: Upgrade\r\nUpgrade: SPDY/3.1\r\n\r\n";
        let (out, bound, method, path) = rewrite_http1_head(req, &bindings, "192.0.2.1:6443").unwrap();
        let out_s = String::from_utf8(out).unwrap();
        assert_eq!(bound.identity, "obs_keeper");
        assert_eq!(method, "POST");
        assert!(path.contains("/portforward"));
        assert!(out_s.contains("Authorization: Bearer real-upstream-secret\r\n"));
        assert!(out_s.contains("Host: 192.0.2.1:6443\r\n"));
        assert!(out_s.contains("Upgrade: SPDY/3.1\r\n"));
        assert!(!out_s.contains("door-tok-123"));
        assert!(!out_s.contains("Connection: close"));
    }

    #[test]
    fn rewrites_path_prefix_door_token_and_strips_from_target() {
        let bindings = vec![(
            "abc999".to_string(),
            BoundIdentity {
                identity: "default".into(),
                profile: "ro".into(),
                upstream_token: "real-tok".into(),
                auth_header_prefix: "Bearer ".into(),
                extra_headers: Vec::new(),
                dynamic_token: None,
            },
        )];
        let req = b"GET /d/abc999/api/v1/namespaces?timeout=32s HTTP/1.1\r\nHost: 127.0.0.1:18320\r\n\r\n";
        let (out, bound, method, path) = rewrite_http1_head(req, &bindings, "192.0.2.1:6443").unwrap();
        let out_s = String::from_utf8(out).unwrap();
        assert_eq!(bound.identity, "default");
        assert_eq!(method, "GET");
        assert_eq!(path, "/api/v1/namespaces?timeout=32s");
        assert!(out_s.starts_with("GET /api/v1/namespaces?timeout=32s HTTP/1.1\r\n"));
        assert_eq!(out_s.contains("Authorization: Bearer real-tok\r\n"), true);
        assert!(!out_s.contains("abc999"));
    }

    #[test]
    fn token_door_authorizes_bound_position_and_rejects_others() {
        let bindings = vec![
            ("tok-pos-a".to_string(), "pos_a".to_string()),
            ("tok-pos-b".to_string(), "pos_b".to_string()),
        ];
        assert_eq!(verify_token_door_caller(&bindings, "tok-pos-a").unwrap(), "pos_a");
        assert!(verify_token_door_caller(&bindings, "wrong-tok").is_err());
        assert!(verify_token_door_caller(&bindings, "").is_err());
    }

    #[test]
    fn exec_door_enforces_token_and_host_allowlist() {
        let mut hosts = HashMap::new();
        hosts.insert("node-a".into(), "192.0.2.7".into());
        let bindings = vec![(
            "exec-tok-1".into(),
            BoundExecIdentity {
                identity: "hosts_keeper".into(),
                profile: ExecProfileSpec {
                    name: "ro".into(),
                    identity_file: "/dev/null".into(),
                    known_hosts_file: "/dev/null".into(),
                    default_user: "reader".into(),
                    hosts,
                    identities: vec!["hosts_keeper".into()],
                    timeout_seconds: 30,
                },
            },
        )];
        let (b, h) = resolve_exec_target(&bindings, "exec-tok-1", "node-a").unwrap();
        assert_eq!(b.identity, "hosts_keeper");
        assert_eq!(h, "192.0.2.7");
        assert!(resolve_exec_target(&bindings, "exec-tok-1", "evil-host").is_err());
        assert!(resolve_exec_target(&bindings, "wrong-tok", "node-a").is_err());
    }

    #[test]
    fn rejects_invalid_bearer() {
        let bindings = vec![(
            "good".to_string(),
            BoundIdentity {
                identity: "default".into(),
                profile: "ro".into(),
                upstream_token: "secret".into(),
                auth_header_prefix: "Bearer ".into(),
                extra_headers: Vec::new(),
                dynamic_token: None,
            },
        )];
        let req = b"GET /api/v1/namespaces HTTP/1.1\r\nHost: 127.0.0.1:18320\r\nAuthorization: Bearer wrong\r\n\r\n";
        assert!(rewrite_http1_head(req, &bindings, "192.0.2.1:6443").is_err());
    }

    #[test]
    fn proxy_enforces_method_path_policy_and_custom_headers() {
        let bindings = vec![(
            "tok1".to_string(),
            BoundIdentity {
                identity: "auditor".into(),
                profile: "ro".into(),
                upstream_token: "upstream-key".into(),
                auth_header_prefix: "Token token=".into(),
                extra_headers: vec![("X-Custom-Key".into(), "val-1".into())],
                dynamic_token: None,
            },
        )];
        let pol = ProxyPolicy {
            allowed_methods: vec!["GET".into()],
            deny_path_patterns: vec!["*/secrets*".into(), "/users*".into()],
        };
        let ok_req = b"GET /api/v1/nodes HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok1\r\nX-Custom-Key: spoofed\r\n\r\n";
        let (out, _, _, _) =
            rewrite_http1_head_with_policy(ok_req, &bindings, "api.example.test", &pol, None).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("Authorization: Token token=upstream-key\r\n"));
        assert!(s.contains("X-Custom-Key: val-1\r\n"));
        assert!(!s.contains("spoofed"));

        let post_req = b"POST /api/v1/nodes HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok1\r\n\r\n";
        assert!(matches!(
            rewrite_http1_head_with_policy(post_req, &bindings, "api.example.test", &pol, None),
            Err(ProxyRewriteErr::MethodNotAllowed(_))
        ));

        let denied_req = b"GET /api/v1/namespaces/default/secrets HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok1\r\n\r\n";
        assert!(matches!(
            rewrite_http1_head_with_policy(denied_req, &bindings, "api.example.test", &pol, None),
            Err(ProxyRewriteErr::Forbidden(_))
        ));

        assert_eq!(
            parse_bearer_from_helper_output(r#"{"Authorization":"Bearer secret-123"}"#).unwrap(),
            "secret-123"
        );
        assert_eq!(
            parse_bearer_from_helper_output(r#"{"token":"tok-abc"}"#).unwrap(),
            "tok-abc"
        );
    }

    #[test]
    fn mcp_tool_policy_filters_denied_and_lists() {
        let deny = vec!["*create*".into(), "*delete*".into()];
        assert!(mcp_tool_allowed("list_invoices", &[], &deny));
        assert!(!mcp_tool_allowed("create_journal", &[], &deny));
        assert!(!mcp_tool_allowed("DELETE_bill", &[], &deny));

        let resp = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "tools": [
                    { "name": "list_invoices" },
                    { "name": "create_journal" },
                    { "name": "get_contact" }
                ]
            }
        });
        let raw = serde_json::to_vec(&resp).unwrap();
        let filtered = filter_mcp_tools_list_body(&raw, "application/json", &[], &deny).unwrap();
        let val: Value = serde_json::from_slice(&filtered).unwrap();
        let names: Vec<&str> = val["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["list_invoices", "get_contact"]);

        // SSE without space after "data:" must also be filtered
        let sse = format!("event: message\ndata:{}\n", resp);
        let filtered_sse =
            filter_mcp_tools_list_body(sse.as_bytes(), "text/event-stream", &[], &deny).unwrap();
        let sse_str = String::from_utf8(filtered_sse).unwrap();
        assert!(!sse_str.contains("create_journal"));
        assert!(sse_str.contains("list_invoices"));

        // JSON-RPC 2.0 batch array with a denied tools/call MUST be denied
        let batch = json!([
            { "jsonrpc": "2.0", "id": 1, "method": "tools/list" },
            { "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "delete_bill" } }
        ]);
        assert!(matches!(
            inspect_mcp_post_body(&serde_json::to_vec(&batch).unwrap(), &[], &deny),
            McpPostDecision::DenyTool { tool, .. } if tool == "delete_bill"
        ));

        // Malformed non-JSON POST fails closed (BadRequest)
        assert!(matches!(
            inspect_mcp_post_body(b"not-json", &[], &deny),
            McpPostDecision::BadRequest(_)
        ));
    }

    #[test]
    fn parses_ssh_transport_args_and_strips_user_and_opts() {
        let args: Vec<String> = vec![
            "-C",
            "-o",
            "ControlMaster=auto",
            "-oBatchMode=yes",
            "-l",
            "root",
            "-i",
            "/ignored/key",
            "-p",
            "2222",
            "-Tn",
            "admin@node-a",
            "/bin/sh",
            "-c",
            "echo hi",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let p = parse_ssh_cli_args(&args).unwrap();
        assert_eq!(p.target, "node-a");
        assert_eq!(p.command, "/bin/sh -c echo hi");
        assert!(p.stdin_null);

        let empty_cmd: Vec<String> = vec!["node-a".into()];
        assert!(parse_ssh_cli_args(&empty_cmd).is_err());
    }

    #[tokio::test]
    async fn round_trips_binary_stream_frames() {
        let mut buf = Vec::new();
        write_stream_frame(&mut buf, STREAM_FRAME_STDIN, b"\x00\xffhello\n")
            .await
            .unwrap();
        write_stream_frame(&mut buf, STREAM_FRAME_EOF_STDIN, &[])
            .await
            .unwrap();
        write_stream_frame(&mut buf, STREAM_FRAME_EXIT, &42i32.to_be_bytes())
            .await
            .unwrap();

        let mut cur = Cursor::new(buf);
        let f1 = read_stream_frame(&mut cur).await.unwrap().unwrap();
        assert_eq!(f1, (STREAM_FRAME_STDIN, b"\x00\xffhello\n".to_vec()));
        let f2 = read_stream_frame(&mut cur).await.unwrap().unwrap();
        assert_eq!(f2, (STREAM_FRAME_EOF_STDIN, Vec::new()));
        let f3 = read_stream_frame(&mut cur).await.unwrap().unwrap();
        assert_eq!(f3.0, STREAM_FRAME_EXIT);
        assert_eq!(i32::from_be_bytes(f3.1.try_into().unwrap()), 42);
        assert!(read_stream_frame(&mut cur).await.unwrap().is_none());
    }
}
