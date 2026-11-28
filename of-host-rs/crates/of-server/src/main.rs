//! `of-server`: pure-Rust authenticated Event Store v2 HTTP server.

use anyhow::Result;
use clap::Parser;
use of_lua_core::read_lock;
use of_server::decisions::{OrgRules, StoreDir};
use of_server::supervisor::{build_router, load_or_create_token, SupervisorState};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Parser)]
#[command(name = "of-server", about = "Pure-Rust Event Store v2 server (per-org SQLite + table-driven decisions)")]
struct Cli {
    #[arg(long, default_value = "127.0.0.1:7420")]
    bind: SocketAddr,
    #[arg(long)]
    state_dir: PathBuf,
    #[arg(long)]
    org: String,
    #[arg(long)]
    project: PathBuf,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let stores = Arc::new(StoreDir::new(&cli.state_dir)?);
    let _ = stores.conn_for_org(&cli.org)?;
    let lock = read_lock(&cli.project)?;
    let mut rules = HashMap::new();
    rules.insert(cli.org.clone(), OrgRules::from_lock(&lock));
    let (auth_token, token_path) = load_or_create_token(&cli.state_dir, &cli.org)?;
    eprintln!("of-server: org={} bind={} token={}", cli.org, cli.bind, token_path.display());

    let state = Arc::new(SupervisorState {
        org: cli.org,
        project: cli.project,
        state_dir: cli.state_dir,
        stores,
        rules,
        auth_token,
        active_doors: Vec::new(),
        webapps: Vec::new(),
    });
    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind(cli.bind).await?;
    axum::serve(listener, app).await?;
    Ok(())
}
