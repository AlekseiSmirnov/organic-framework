//! `of-hook`: thin, 100% package-agnostic Rust CLI + `0o600` Unix daemon backed by `of_lua_core::hooks`.
//! Always loads trusted grants from `<project>/registry/grants.yaml` (never accepts grants from clients!).

use anyhow::Result;
use clap::{Parser, Subcommand};
use of_lua_core::grants::audit_grants_file;
use of_lua_core::hooks::{eval_hook, run_declared_command_with_config};
use serde_json::{json, Value};
use std::io::{self, Read};
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

const MAX_HOOK_LINE_BYTES: u64 = 1024 * 1024;

fn inject_env_context(payload: &mut Value) {
    let Some(map) = payload.as_object_mut() else {
        return;
    };
    let pos_missing = map
        .get("position")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().is_empty())
        .unwrap_or(true);
    if pos_missing {
        if let Ok(pos) = std::env::var("OF_POSITION") {
            let trimmed = pos.trim();
            if !trimmed.is_empty() {
                map.insert("position".to_string(), Value::String(trimmed.to_string()));
            }
        }
    }
    let org_missing = map
        .get("org")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().is_empty())
        .unwrap_or(true);
    if org_missing {
        if let Ok(org) = std::env::var("OF_ORG") {
            let trimmed = org.trim();
            if !trimmed.is_empty() {
                map.insert("org".to_string(), Value::String(trimmed.to_string()));
            }
        }
    }
}

#[derive(Parser)]
#[command(name = "of-hook", about = "Package-agnostic Rust + Lua host for hook subscribers")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Evaluate one hook payload from stdin (fails closed on malformed JSON)
    Run {
        #[arg(long)]
        project: PathBuf,
        #[arg(long)]
        event: String,
        #[arg(long, default_value = "")]
        harness: String,
    },
    /// Invoke whichever installed package declares `command "sandbox"` (decoupled from hook bus)
    Sandbox {
        #[arg(long)]
        project: PathBuf,
        #[arg(long, default_value = "linux")]
        platform: String,
    },
    /// Run a persistent `0o600` Unix-socket worker (launch inside bwrap / Seatbelt)
    Daemon {
        #[arg(long)]
        project: PathBuf,
        #[arg(long)]
        socket: PathBuf,
    },
    /// Cryptographically verify every signed grant in `<project>/registry/grants.yaml`
    VerifyGrants {
        #[arg(long)]
        project: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Run { project, event, harness } => {
            let mut raw_bytes = Vec::new();
            let out = match io::stdin().take(MAX_HOOK_LINE_BYTES).read_to_end(&mut raw_bytes) {
                Err(e) => json!({
                    "decision": "deny",
                    "by": "hook_bus",
                    "rule": "invalid_payload",
                    "reason": format!("hook stdin read error: {e}"),
                    "warnings": [],
                    "records": [],
                }),
                Ok(_) => match String::from_utf8(raw_bytes) {
                    Err(e) => json!({
                        "decision": "deny",
                        "by": "hook_bus",
                        "rule": "invalid_payload",
                        "reason": format!("non-UTF-8 hook stdin: {e}"),
                        "warnings": [],
                        "records": [],
                    }),
                    Ok(input) if input.trim().is_empty() => {
                        let mut payload = json!({});
                        inject_env_context(&mut payload);
                        eval_hook(&project, &event, &harness, payload)
                    }
                    Ok(input) => match serde_json::from_str::<Value>(&input) {
                        Ok(mut payload) => {
                            inject_env_context(&mut payload);
                            eval_hook(&project, &event, &harness, payload)
                        }
                        Err(e) => json!({
                            "decision": "deny",
                            "by": "hook_bus",
                            "rule": "invalid_payload",
                            "reason": format!("malformed hook JSON: {e}"),
                            "warnings": [],
                            "records": [],
                        }),
                    },
                },
            };
            println!("{}", serde_json::to_string(&out)?);
            if out.get("decision").and_then(|v| v.as_str()) == Some("deny") {
                let rule = out.get("rule").and_then(|v| v.as_str()).unwrap_or("guard");
                let reason = out.get("reason").and_then(|v| v.as_str()).unwrap_or("denied by hook");
                eprintln!("of-hook deny ({rule}): {reason}");
                std::process::exit(2);
            }
        }
        Cmd::Sandbox { project, platform } => {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/home/of".into());
            let ws = project.display().to_string();
            // Stat existing literal paths and scan workspace secret dotfiles/keys so bwrap mounts file vs dir accurately
            let mut file_paths = serde_json::Map::new();
            let mut dir_paths = serde_json::Map::new();
            if let Ok(lock) = of_lua_core::read_lock(&project) {
                if let Some(pkgs) = lock.as_object() {
                    for (_pkg, entry) in pkgs {
                        if let Some(cfgs) = entry.get("configs").and_then(|v| v.as_object()) {
                            for (_rel, cval) in cfgs {
                                for key in ["deny_read", "deny_write"] {
                                    if let Some(arr) = cval.pointer(&format!("/values/{key}")).and_then(|v| v.as_array()) {
                                        for item in arr {
                                            if let Some(g) = item.as_str() {
                                                let expanded = if g == "~" {
                                                    home.clone()
                                                } else if let Some(rest) = g.strip_prefix("~/") {
                                                    format!("{home}/{rest}")
                                                } else {
                                                    g.to_string()
                                                };
                                                if !expanded.contains('*') && !expanded.contains('?') {
                                                    let p = std::path::Path::new(&expanded);
                                                    if p.is_file() {
                                                        file_paths.insert(expanded, Value::Bool(true));
                                                    } else if p.is_dir() {
                                                        dir_paths.insert(expanded, Value::Bool(true));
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
            }
            let opts = json!({
                "home": home,
                "workspace": ws,
                "file_paths": file_paths,
                "dir_paths": dir_paths,
            });
            let out = run_declared_command_with_config(
                &project,
                "sandbox",
                vec![Value::String(platform), opts],
            )?;
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        Cmd::Daemon { project, socket } => {
            if let Some(parent) = socket.parent() {
                std::fs::create_dir_all(parent)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
                }
            }
            if socket.exists() {
                let _ = std::fs::remove_file(&socket);
            }
            let listener = UnixListener::bind(&socket)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
            }
            loop {
                let (stream, _) = listener.accept().await?;
                let proj = project.clone();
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
                            let _ = w.write_all(b"{\"decision\":\"deny\",\"by\":\"hook_bus\",\"rule\":\"payload_too_large\"}\n").await;
                            break;
                        }
                        let res = match serde_json::from_str::<Value>(&line) {
                            Err(e) => json!({ "decision": "deny", "by": "hook_bus", "rule": "invalid_payload", "reason": format!("malformed JSON: {e}") }),
                            Ok(req) => {
                                let ev = req.get("event").and_then(|v| v.as_str()).unwrap_or("PreToolUse").to_string();
                                let harness = req.get("harness").and_then(|v| v.as_str()).unwrap_or("").to_string();
                                let payload = req.get("payload").cloned().unwrap_or(Value::Null);
                                let p2 = proj.clone();
                                tokio::task::spawn_blocking(move || eval_hook(&p2, &ev, &harness, payload))
                                    .await
                                    .unwrap_or_else(|e| json!({ "decision": "deny", "by": "hook_bus", "rule": "runtime_error", "reason": e.to_string() }))
                            }
                        };
                        let mut out = serde_json::to_string(&res).unwrap_or_else(|_| "{}".into());
                        out.push('\n');
                        if w.write_all(out.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        }
        Cmd::VerifyGrants { project } => {
            let summary = audit_grants_file(&project, None)?;
            let out = json!({
                "total": summary.total,
                "verified": summary.verified,
                "active": summary.active,
                "invalid_ids": summary.invalid_ids,
                "ok": summary.invalid_ids.is_empty(),
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
            if !summary.invalid_ids.is_empty() {
                std::process::exit(1);
            }
        }
    }
    Ok(())
}
