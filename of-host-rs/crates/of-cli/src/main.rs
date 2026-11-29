//! `of-rs`: 100% package-agnostic single-binary Rust host & org supervisor.
//!
//! Uses a static Lua entrypoint (zero string interpolation), unified `of_lua_core::bench::check_lock`,
//! canonicalized project paths, and graceful bootstrap handling when `Benchfile.lock` doesn't exist yet.

use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand};
use of_lua_core::{
    bench as of_bench, collect_verified_lib_sources, eval_call, find_command, read_lock,
};
use of_server::doors::{
    parse_ssh_cli_args, read_stream_frame, write_stream_frame, STREAM_FRAME_EOF_STDIN,
    STREAM_FRAME_EXIT, STREAM_FRAME_STDERR, STREAM_FRAME_STDIN, STREAM_FRAME_STDOUT,
};
use of_server::supervisor::run_org_supervisor;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Command;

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

#[derive(Parser)]
#[command(name = "of-rs", about = "Organic Framework single-binary Rust host & org supervisor")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Primary verb 1: check organization bootstrap readiness or scaffold a new v2 org (`--apply`)
    Init {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long)]
        org: Option<String>,
        #[arg(long)]
        packages_dir: Option<PathBuf>,
        #[arg(long = "from-yaml")]
        from_yaml: Option<PathBuf>,
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        register: bool,
        #[arg(long)]
        force: bool,
    },
    /// Enroll this machine with a coordination server (Ed25519 identity + invite redeem + route update)
    Enroll {
        #[arg(long)]
        server: String,
        #[arg(long)]
        org: Option<String>,
        #[arg(long)]
        invite: Option<String>,
        #[arg(long)]
        raw: bool,
        #[arg(long)]
        terms: Option<String>,
        #[arg(long)]
        set_default: bool,
        #[arg(long, default_value = "default")]
        tenant: String,
        #[arg(long)]
        config_dir: Option<PathBuf>,
        #[arg(long)]
        state_dir: Option<PathBuf>,
        #[arg(long)]
        no_verify: bool,
    },
    /// Plan or apply a position spawn via locked Bench adapter packages (updates org config + lock)
    Spawn {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long)]
        position: String,
        #[arg(long)]
        runtime: Option<String>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        account: Option<String>,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        pane: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        terminal: Option<String>,
        #[arg(long)]
        terminal_bin: Option<String>,
        #[arg(long)]
        state_dir: Option<PathBuf>,
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        exec: bool,
        #[arg(long)]
        force: bool,
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
    /// Plan or carry a position session across seats/runtimes (atomic org config + profile + re-lock)
    Carry {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long)]
        position: String,
        #[arg(long)]
        runtime: Option<String>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        account: Option<String>,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        pane: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        terminal: Option<String>,
        #[arg(long)]
        terminal_bin: Option<String>,
        #[arg(long)]
        state_dir: Option<PathBuf>,
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        exec: bool,
        #[arg(long)]
        force: bool,
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
    /// Render the shell command to resume a position's session from locked config/organization.lua
    ResumeCommand {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long)]
        position: String,
        #[arg(long)]
        runtime: Option<String>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        account: Option<String>,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        state_dir: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Primary verb 2: start the single-process org supervisor (SQLite + HTTP + hook door + causal timeline)
    Up {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long)]
        state_dir: Option<PathBuf>,
        #[arg(long, default_value = "127.0.0.1:7420")]
        bind: SocketAddr,
        #[arg(long)]
        socket: Option<PathBuf>,
        #[arg(long)]
        org: Option<String>,
    },
    /// Primary verb 3: unified status (lock drift dispatched via `command "status"`)
    Status {
        #[arg(long, default_value = ".")]
        project: PathBuf,
    },
    /// Native Rust Bench (`add`, `install`, `validate`, `check`, `call`) — zero Python required
    Bench {
        #[command(subcommand)]
        sub: BenchCmd,
    },
    /// Forward directly to sibling `of-hook` binary
    Hook {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Forward directly to sibling `of-server` binary
    Server {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Native Rust coordination & relay server (drop-in for `server.yaml` + `server.db`)
    Coord {
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Native Rust relay client (presence publisher, coord feed puller, pane message delivery)
    Relay {
        /// Terminal multiplexer binary for live pane listing & message delivery (e.g. /usr/bin/<term>)
        #[arg(long)]
        terminal_bin: Option<String>,
        #[arg(long)]
        orgs_file: Option<PathBuf>,
        #[arg(long)]
        state_dir: Option<PathBuf>,
        #[arg(long)]
        config_dir: Option<PathBuf>,
    },
    /// Native Rust event-store listener (spool drainer, Lua incremental folds, declarative job scheduler)
    Listen {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        state_dir: Option<PathBuf>,
    },
    /// Native Rust service watchdog (probes Unix-socket /v1/health or stat-only heartbeat files)
    Watchdog {
        #[arg(long)]
        name: String,
        #[arg(long)]
        unit: String,
        #[arg(long)]
        state_file: PathBuf,
        #[arg(long)]
        http_unix: Option<PathBuf>,
        #[arg(long, default_value = "/v1/health")]
        http_path: String,
        #[arg(long)]
        heartbeat_file: Option<PathBuf>,
        #[arg(long, default_value_t = 120)]
        stale_secs: u64,
        #[arg(long)]
        ticks_file: Option<PathBuf>,
        #[arg(long, default_value_t = 900)]
        ticks_stale_secs: u64,
        #[arg(long, default_value_t = 60)]
        every_secs: u64,
        #[arg(long, default_value_t = 180)]
        failing_for_secs: u64,
        #[arg(long, default_value_t = 900)]
        restart_gap_secs: u64,
        #[arg(long, default_value_t = 5)]
        probe_timeout_secs: u64,
    },
    /// Native Rust online SQLite backup with date retention
    Backup {
        #[arg(long)]
        db: PathBuf,
        #[arg(long)]
        backup_dir: PathBuf,
        #[arg(long, default_value_t = 14)]
        keep_days: i64,
    },
    /// Generate & install native v2 systemd units, listen.yaml, and wrapper shims (zero hand-written files)
    Services {
        #[command(subcommand)]
        sub: ServicesCmd,
    },
    /// Native Rust fast-path agent CLI verbs (`status`, `ask`, `asks`, `send`, `inbox`, `who`)
    Cli {
        #[command(subcommand)]
        sub: HotCliCmd,
    },
    /// Native Rust zero-Python statusline renderer
    Statusline,
    /// Native Rust zero-Python hook dispatcher (`hook.sock` fast path, fail-closed)
    HookFast {
        event: String,
        #[arg(long)]
        project: Option<PathBuf>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        _extra: Vec<String>,
    },
    /// Generic credential/token door client talking to `of-supervisor`'s `doors.sock`
    Door {
        #[command(subcommand)]
        sub: DoorCmd,
    },
}

#[derive(Subcommand)]
enum ServicesCmd {
    /// Generate listen.yaml, systemd user units/timers, and ~/.local/bin wrappers with zero hand-written files
    Install {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        #[arg(long)]
        org: String,
        #[arg(long, default_value = "127.0.0.1:7429")]
        bind: String,
        #[arg(long)]
        terminal_bin: Option<String>,
        #[arg(long)]
        views_dir: PathBuf,
        #[arg(long)]
        of_rs_bin: Option<PathBuf>,
        /// Target directory for CLI wrapper shims (defaults to ~/.local/bin)
        #[arg(long)]
        bin_dir: Option<PathBuf>,
        /// Target directory for generated service units / launchd plists
        #[arg(long)]
        unit_dir: Option<PathBuf>,
        /// Service manager target (`linux` or `macos`; defaults to host OS)
        #[arg(long)]
        platform: Option<String>,
        #[arg(long)]
        include_coord: bool,
        #[arg(long)]
        no_supervisor: bool,
        /// Pure-Lua views are always enabled in OF v2 (flag kept as hidden no-op)
        #[arg(long, hide = true)]
        use_lua_asks: bool,
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        reload: bool,
    },
}

#[derive(Subcommand)]
enum HotCliCmd {
    /// Declare position state (`working|waiting|idle|done`) and optionally close answered cards
    Status {
        state: String,
        #[arg(long)]
        on: Option<String>,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        note: Option<String>,
        #[arg(long = "answered")]
        answered: Vec<String>,
        #[arg(long = "done-task")]
        done_task: Option<String>,
        #[arg(long = "reopen-task")]
        reopen_task: Option<String>,
        #[arg(long)]
        org: Option<String>,
    },
    /// File a decision card with monotonic ref minted on the coordination server
    Ask {
        text: String,
        #[arg(long)]
        options: Option<String>,
        #[arg(long)]
        to: Option<String>,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        blocking: bool,
        #[arg(long)]
        tags: Option<String>,
        #[arg(long)]
        due: Option<String>,
        #[arg(long)]
        org: Option<String>,
        /// Allow filing an ask to a parked or closed position
        #[arg(long = "allow-inactive", alias = "allow-parked")]
        allow_inactive: bool,
    },
    /// List open cards from read-only event store views
    Asks {
        #[arg(long)]
        chat: bool,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        org: Option<String>,
    },
    /// Send a message to another position via the coordination server
    Send {
        target: String,
        text: String,
        #[arg(long)]
        from: Option<String>,
        #[arg(long = "reply-to")]
        reply_to: Option<String>,
        #[arg(long)]
        fyi: bool,
        #[arg(long)]
        urgent: bool,
        #[arg(long)]
        org: Option<String>,
        /// Allow queueing a message to a parked or closed position
        #[arg(long = "allow-inactive", alias = "allow-parked")]
        allow_inactive: bool,
    },
    /// Read and optionally take queued inbox messages
    Inbox {
        #[arg(long)]
        mine: bool,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        take: Option<String>,
        #[arg(long)]
        org: Option<String>,
    },
    /// Show positions, live panes, and declared states
    Who {
        #[arg(long)]
        org: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum DoorCmd {
    /// Git credential-helper protocol backed by an `of-supervisor` token door
    Credential {
        name: String,
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Action argument passed by git (get|store|erase)
        #[arg(default_value = "get")]
        action: String,
    },
    /// Inject a fresh token from an `of-supervisor` token door into an env var and exec a command
    Env {
        name: String,
        env_var: String,
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Space-separated subcommand prefix to refuse (repeatable, e.g. --deny-subcmd "auth token")
        #[arg(long = "deny-subcmd")]
        deny_subcmd: Vec<String>,
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
    /// Execute a command on an allowlisted remote host through an `of-supervisor` exec door
    Exec {
        name: String,
        target: String,
        #[arg(long)]
        socket: Option<PathBuf>,
        #[arg(long)]
        token_file: Option<PathBuf>,
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
    /// Streaming SSH-compatible transport over an `of-supervisor` exec door (stdin/stdout/stderr 8-bit clean)
    Ssh {
        name: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        ssh_args: Vec<String>,
    },
    /// Bridge an ephemeral loopback TCP port in this process's network namespace to a Unix door socket
    Bridge {
        #[arg(long)]
        socket: PathBuf,
        /// Env var pointing to a client config file whose placeholder URL should be rewritten to the bridge port
        #[arg(long = "rewrite-env")]
        rewrite_env: Option<String>,
        /// Fallback config file path when --rewrite-env is unset in the environment
        #[arg(long = "default-file")]
        default_file: Option<PathBuf>,
        /// Placeholder URL prefix to replace with `http://127.0.0.1:<port>`
        #[arg(long = "from-url", default_value = "http://127.0.0.1:18320")]
        from_url: String,
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
}

#[derive(Subcommand)]
enum BenchCmd {
    /// Add or update a package in Benchfile, then run `bench install` and `bench check`
    Add {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        /// Package name (with --git/--path), full git URL, or `<owner>/<pkg>[@<tag|rev>]` (with --host / OF_BENCH_GIT_HOST)
        target: String,
        /// Explicit package name override (defaults to `<target>` or last path segment of URL/shorthand)
        #[arg(long)]
        name: Option<String>,
        /// Git repository URL (`https://...`, `ssh://...`, `git@...`, `file://...`)
        #[arg(long)]
        git: Option<String>,
        /// Local filesystem path to the package directory
        #[arg(long)]
        path: Option<PathBuf>,
        /// Git tag to pin (e.g. `v0.1.0`)
        #[arg(long)]
        tag: Option<String>,
        /// Exact 40-hex Git commit SHA to pin
        #[arg(long)]
        rev: Option<String>,
        /// Git branch name
        #[arg(long)]
        branch: Option<String>,
        /// Optional subdirectory inside the Git repository
        #[arg(long)]
        subdir: Option<String>,
        /// Base Git host URL for `<owner>/<pkg>[@<tag>]` shorthand (fallback: `OF_BENCH_GIT_HOST` or `source { git_host = "..." }`)
        #[arg(long)]
        host: Option<String>,
    },
    /// Resolve transitive deps, verify semver/cycles/state machines, and write canonical JSON Benchfile.lock
    Install {
        #[arg(long, default_value = ".")]
        project: PathBuf,
    },
    /// Read-only validation of Benchfile, transitive deps, state machines, and expects
    Validate {
        #[arg(long, default_value = ".")]
        project: PathBuf,
    },
    /// Verify locked SHA-256 digests (package files, settings, configs, objects, extensions)
    Check {
        #[arg(long, default_value = ".")]
        project: PathBuf,
    },
    /// Call any pure-Lua Bench package function (`<pkg> <mod_path> <fn_name> [json_args]`)
    Call {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        package: String,
        module: String,
        function: String,
        #[arg(default_value = "[]")]
        args_json: String,
    },
}

fn run_pkg_fn(project: &PathBuf, pkg: &str, module: &str, function: &str, args: &[Value]) -> Result<Value> {
    let lock = read_lock(project)?;
    let files = collect_verified_lib_sources(project, &lock, pkg, "lib")?;
    eval_call(
        files,
        STATIC_INVOKE_LUA,
        "invoke",
        &[
            Value::String(module.to_string()),
            Value::String(function.to_string()),
            Value::Array(args.to_vec()),
        ],
    )
}

fn run_declared_command(project: &PathBuf, verb: &str, args: &[Value]) -> Result<Value> {
    let lock = read_lock(project)?;
    let (pkg, target) = find_command(&lock, verb)?;
    let (module, function) = target
        .split_once(':')
        .ok_or_else(|| anyhow!("invalid command target {target:?}"))?;
    let mut full_args = args.to_vec();
    // Append the package's locked settings as the final argument when caller passed only 1 arg
    if full_args.len() == 1 {
        let settings = lock
            .pointer(&format!("/{pkg}/settings/values"))
            .cloned()
            .unwrap_or_else(|| json!({}));
        full_args.push(settings);
    }
    run_pkg_fn(project, &pkg, module, function, &full_args)
}

fn exec_sibling(name: &str, args: &[String]) -> Result<()> {
    let exe = std::env::current_exe()?;
    let bin = exe.parent().map(|d| d.join(name)).unwrap_or_else(|| PathBuf::from(name));
    let status = Command::new(&bin).args(args).status()?;
    std::process::exit(status.code().unwrap_or(1));
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Init {
            project,
            org,
            packages_dir,
            from_yaml,
            apply,
            register,
            force,
        } => {
            if apply || packages_dir.is_some() {
                let pkg_dir = packages_dir.ok_or_else(|| {
                    anyhow!("`of-rs init --apply` requires `--packages-dir <path>`")
                })?;
                let org_name = org.unwrap_or_else(|| {
                    project
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("org")
                        .to_string()
                });
                let out = of_server::lifecycle::run_init_scaffold(
                    of_server::lifecycle::InitScaffoldOpts {
                        project,
                        org: org_name,
                        packages_dir: pkg_dir,
                        from_yaml,
                        apply,
                        register,
                        force,
                        config_dir: None,
                    },
                )?;
                println!("{}", serde_json::to_string_pretty(&out)?);
                return Ok(());
            }
            let lock = match read_lock(&project) {
                Ok(l) => l,
                Err(_) => {
                    let mut missing = Vec::new();
                    if !project.join("Benchfile").is_file() {
                        missing.push(json!({ "path": "Benchfile", "next_step": "create Benchfile" }));
                    }
                    missing.push(json!({ "path": "Benchfile.lock", "next_step": "run `of-rs bench install`" }));
                    println!("{}", serde_json::to_string_pretty(&json!({ "ready": false, "missing": missing }))?);
                    std::process::exit(1);
                }
            };
            let mut expected = vec![
                json!({ "path": "Benchfile", "next_step": "create Benchfile" }),
                json!({ "path": "Benchfile.lock", "next_step": "run `of-rs bench install`" }),
            ];
            let mut seen: HashSet<String> = HashSet::from(["Benchfile".into(), "Benchfile.lock".into()]);
            if let Some(pkgs) = lock.as_object() {
                for (pkg, entry) in pkgs {
                    if let Some(decl) = entry.get("declared_configs").and_then(|v| v.as_array()) {
                        for rel_v in decl {
                            if let Some(rel) = rel_v.as_str() {
                                if seen.insert(rel.to_string()) {
                                    expected.push(json!({ "path": rel, "next_step": format!("create or generate {rel} for {pkg}") }));
                                }
                            }
                        }
                    }
                    if let Some(objs) = entry.get("objects").and_then(|v| v.as_object()) {
                        for o in objs.values() {
                            if let Some(rel) = o.get("file").and_then(|v| v.as_str()) {
                                if seen.insert(rel.to_string()) {
                                    expected.push(json!({ "path": rel, "next_step": format!("generate {rel} for {pkg}") }));
                                }
                            }
                        }
                    }
                }
            }
            let present: Vec<Value> = expected
                .iter()
                .filter_map(|item| item.get("path").and_then(|v| v.as_str()))
                .filter(|rel| project.join(rel).is_file())
                .map(|s| Value::String(s.into()))
                .collect();
            let has_keeper = lock
                .as_object()
                .map(|pkgs| {
                    pkgs.values().any(|entry| {
                        entry
                            .get("configs")
                            .and_then(|c| c.as_object())
                            .map(|cm| {
                                cm.values().any(|cv| {
                                    cv.pointer("/values/positions")
                                        .and_then(|p| p.as_array())
                                        .map(|arr| {
                                            arr.iter().any(|pos| {
                                                pos.get("status").and_then(|s| s.as_str()).unwrap_or("active") == "active"
                                            })
                                        })
                                        .unwrap_or(false)
                                })
                            })
                            .unwrap_or(false)
                    })
                })
                .unwrap_or(false);
            let out = run_declared_command(
                &project,
                "init",
                &[json!({ "files": present, "expected_files": expected, "has_active_keeper": has_keeper })],
            )?;
            println!("{}", serde_json::to_string_pretty(&out)?);
            if out.get("ready").and_then(|v| v.as_bool()) != Some(true) {
                std::process::exit(1);
            }
        }
        Cmd::Enroll {
            server,
            org,
            invite,
            raw,
            terms,
            set_default,
            tenant,
            config_dir,
            state_dir,
            no_verify,
        } => {
            let out = of_server::lifecycle::run_enroll(of_server::lifecycle::EnrollOpts {
                server_url: server,
                org,
                invite_code: invite,
                raw,
                terms,
                set_default,
                tenant,
                config_dir,
                state_dir,
                verify: !no_verify,
            })
            .await?;
            println!("{}", serde_json::to_string_pretty(&out)?);
            if out.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                std::process::exit(1);
            }
        }
        Cmd::Spawn {
            project,
            position,
            runtime,
            session,
            account,
            cwd,
            pane,
            model,
            terminal,
            terminal_bin,
            state_dir,
            apply,
            exec,
            force,
            dry_run,
        } => {
            let out = of_server::lifecycle::run_lifecycle(of_server::lifecycle::LifecycleOpts {
                mode: of_server::lifecycle::LifecycleMode::Spawn,
                project,
                position,
                runtime,
                session,
                account,
                cwd,
                pane,
                model,
                terminal,
                terminal_bin,
                state_dir,
                apply: apply && !dry_run,
                exec: exec && !dry_run,
                force,
                json_out: true,
            })?;
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        Cmd::Carry {
            project,
            position,
            runtime,
            session,
            account,
            cwd,
            pane,
            model,
            terminal,
            terminal_bin,
            state_dir,
            apply,
            exec,
            force,
            dry_run,
        } => {
            let out = of_server::lifecycle::run_lifecycle(of_server::lifecycle::LifecycleOpts {
                mode: of_server::lifecycle::LifecycleMode::Carry,
                project,
                position,
                runtime,
                session,
                account,
                cwd,
                pane,
                model,
                terminal,
                terminal_bin,
                state_dir,
                apply: apply && !dry_run,
                exec: exec && !dry_run,
                force,
                json_out: true,
            })?;
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        Cmd::ResumeCommand {
            project,
            position,
            runtime,
            session,
            account,
            cwd,
            model,
            state_dir,
            json: json_out,
        } => {
            let out = of_server::lifecycle::run_lifecycle(of_server::lifecycle::LifecycleOpts {
                mode: of_server::lifecycle::LifecycleMode::Resume,
                project,
                position,
                runtime,
                session,
                account,
                cwd,
                pane: None,
                model,
                terminal: None,
                terminal_bin: None,
                state_dir,
                apply: false,
                exec: false,
                force: false,
                json_out,
            })?;
            if json_out {
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else if let Some(cmd) = out.get("launch_shell").and_then(|v| v.as_str()) {
                println!("{cmd}");
            }
        }
        Cmd::Up { project, state_dir, bind, socket, org } => {
            let canon_proj = std::fs::canonicalize(&project).unwrap_or(project);
            let drift = of_bench::check_lock(&canon_proj)?;
            if !drift.is_empty() {
                eprintln!("refusing to start supervisor: Benchfile.lock drift detected ({} item(s)); run `of-rs bench install`", drift.len());
                std::process::exit(1);
            }
            let st_dir = state_dir.unwrap_or_else(|| {
                let base = std::env::var("XDG_STATE_HOME").unwrap_or_else(|_| {
                    format!("{}/.local/state", std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()))
                });
                PathBuf::from(base).join("of")
            });
            let org_name = org.unwrap_or_else(|| {
                canon_proj.file_name().and_then(|s| s.to_str()).unwrap_or("org").to_string()
            });
            let sock = socket.unwrap_or_else(|| st_dir.join("doors").join("hook.sock"));
            run_org_supervisor(canon_proj, org_name, st_dir, bind, Some(sock)).await?;
        }
        Cmd::Status { project } => {
            let drift = of_bench::check_lock(&project)?;
            match run_declared_command(&project, "status", &[json!({ "lock_drift": drift })]) {
                Ok(out) => {
                    println!("{}", serde_json::to_string_pretty(&out)?);
                    if out.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                        std::process::exit(1);
                    }
                }
                Err(_) => {
                    let ok = drift.is_empty();
                    println!("{}", serde_json::to_string_pretty(&json!({ "ok": ok, "lock_drift": drift }))?);
                    if !ok { std::process::exit(1); }
                }
            }
        }
        Cmd::Bench { sub } => match sub {
            BenchCmd::Add {
                project,
                target,
                name,
                git,
                path,
                tag,
                rev,
                branch,
                subdir,
                host,
            } => {
                let (pkg_name, decl) = resolve_bench_add_spec(
                    &project,
                    &target,
                    name,
                    git,
                    path,
                    tag,
                    rev,
                    branch,
                    subdir,
                    host,
                )?;
                let prev_bf = of_bench::upsert_benchfile_package(&project, &pkg_name, &decl)?;
                match of_bench::install_or_validate(&project, true).and_then(|order| {
                    let drift = of_bench::check_lock(&project)?;
                    if !drift.is_empty() {
                        return Err(anyhow!(
                            "post-install lock check detected {} drift item(s)",
                            drift.len()
                        ));
                    }
                    Ok(order)
                }) {
                    Ok(order) => {
                        println!(
                            "added {}; installed {} packages into Benchfile.lock: {} (check: ok)",
                            pkg_name,
                            order.len(),
                            order.join(", ")
                        );
                    }
                    Err(e) => {
                        restore_benchfile(&project, prev_bf);
                        return Err(e);
                    }
                }
            }
            BenchCmd::Install { project } => {
                let order = of_bench::install_or_validate(&project, true)?;
                println!("installed {} packages into Benchfile.lock: {}", order.len(), order.join(", "));
            }
            BenchCmd::Validate { project } => {
                let order = of_bench::install_or_validate(&project, false)?;
                println!("validated {} packages: {}", order.len(), order.join(", "));
            }
            BenchCmd::Check { project } => {
                let drift = of_bench::check_lock(&project)?;
                if drift.is_empty() {
                    println!("ok");
                } else {
                    for d in &drift {
                        eprintln!(
                            "{}: {} ({})",
                            d["package"].as_str().unwrap_or("?"),
                            d["file"].as_str().unwrap_or("?"),
                            d["reason"].as_str().unwrap_or("drifted")
                        );
                    }
                    eprintln!("hint: run `of-rs bench install` to re-verify and update Benchfile.lock");
                    std::process::exit(1);
                }
            }
            BenchCmd::Call { project, package, module, function, args_json } => {
                let args: Vec<Value> = serde_json::from_str(&args_json)?;
                let out = run_pkg_fn(&project, &package, &module, &function, &args)?;
                println!("{}", serde_json::to_string_pretty(&out)?);
            }
        },
        Cmd::Hook { args } => exec_sibling("of-hook", &args)?,
        Cmd::Server { args } => exec_sibling("of-server", &args)?,
        Cmd::Coord { config } => of_server::coord_server::run_from_config(config).await?,
        Cmd::Relay {
            terminal_bin,
            orgs_file,
            state_dir,
            config_dir,
        } => {
            of_server::relay::run_relay(of_server::relay::RelayOpts {
                terminal_bin,
                orgs_file,
                state_dir,
                config_dir,
            })
            .await?
        }
        Cmd::Listen { config, state_dir } => {
            of_server::listen::run_listen(of_server::listen::ListenOpts { config, state_dir })?
        }
        Cmd::Watchdog {
            name,
            unit,
            state_file,
            http_unix,
            http_path,
            heartbeat_file,
            stale_secs,
            ticks_file,
            ticks_stale_secs,
            every_secs,
            failing_for_secs,
            restart_gap_secs,
            probe_timeout_secs,
        } => {
            of_server::ops::run_watchdog(of_server::ops::WatchdogOpts {
                name,
                unit,
                state_file,
                http_unix,
                http_path,
                heartbeat_file,
                stale_secs,
                ticks_file,
                ticks_stale_secs,
                every_secs,
                failing_for_secs,
                restart_gap_secs,
                probe_timeout_secs,
            })?
        }
        Cmd::Backup {
            db,
            backup_dir,
            keep_days,
        } => {
            of_server::ops::run_backup(of_server::ops::BackupOpts {
                db_path: db,
                backup_dir,
                keep_days,
                today_override: None,
            })?;
        }
        Cmd::Services { sub } => match sub {
            ServicesCmd::Install {
                project,
                org,
                bind,
                terminal_bin,
                views_dir,
                of_rs_bin,
                bin_dir,
                unit_dir,
                platform,
                include_coord,
                no_supervisor,
                use_lua_asks: _,
                apply,
                reload,
            } => {
                let home_dir = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()));
                let exe = of_rs_bin.unwrap_or_else(|| {
                    std::env::current_exe().unwrap_or_else(|_| home_dir.join(".local/bin/of-rs"))
                });
                let canon_proj = std::fs::canonicalize(&project).unwrap_or(project);
                let canon_views = std::fs::canonicalize(&views_dir).unwrap_or(views_dir);
                of_server::services::run_services_install(of_server::services::ServicesInstallOpts {
                    project: canon_proj,
                    org,
                    bind,
                    terminal_bin,
                    views_dir: canon_views,
                    of_rs_bin: exe,
                    home_dir,
                    bin_dir,
                    unit_dir,
                    platform,
                    include_coord,
                    include_supervisor: !no_supervisor,
                    apply,
                    reload,
                })?;
            }
        },
        Cmd::Cli { sub } => match sub {
            HotCliCmd::Status {
                state,
                on,
                from,
                note,
                answered,
                done_task,
                reopen_task,
                org,
            } => {
                of_server::cli_ops::cmd_status(of_server::cli_ops::StatusArgs {
                    state,
                    on,
                    from,
                    note,
                    answered,
                    done_task,
                    reopen_task,
                    org,
                })
                .await?
            }
            HotCliCmd::Ask {
                text,
                options,
                to,
                from,
                blocking,
                tags,
                due,
                org,
                allow_inactive,
            } => {
                of_server::cli_ops::cmd_ask(of_server::cli_ops::AskArgs {
                    text,
                    options,
                    to,
                    from,
                    blocking,
                    tags,
                    due,
                    org,
                    allow_inactive,
                })
                .await?
            }
            HotCliCmd::Asks { chat, all, json, org } => {
                of_server::cli_ops::cmd_asks(of_server::cli_ops::AsksArgs { chat, all, json, org })?
            }
            HotCliCmd::Send {
                target,
                text,
                from,
                reply_to,
                fyi,
                urgent,
                org,
                allow_inactive,
            } => {
                of_server::cli_ops::cmd_send(of_server::cli_ops::SendArgs {
                    target,
                    text,
                    from,
                    reply_to,
                    fyi,
                    urgent,
                    org,
                    allow_inactive,
                })
                .await?
            }
            HotCliCmd::Inbox {
                mine: _,
                from,
                take,
                org,
            } => {
                of_server::cli_ops::cmd_inbox(of_server::cli_ops::InboxArgs { from, take, org })
                    .await?
            }
            HotCliCmd::Who { org, json } => {
                of_server::cli_ops::cmd_who(of_server::cli_ops::WhoArgs { org, json }).await?
            }
        },
        Cmd::Statusline => of_server::cli_ops::cmd_statusline()?,
        Cmd::HookFast {
            event,
            project,
            _extra: _,
        } => of_server::cli_ops::cmd_hook_fast(&event, project)?,
        Cmd::Door { sub } => run_door_cmd(sub).await?,
    }
    Ok(())
}

fn default_doors_socket() -> PathBuf {
    let base = std::env::var("XDG_STATE_HOME").unwrap_or_else(|_| {
        format!("{}/.local/state", std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()))
    });
    PathBuf::from(base).join("of").join("doors").join("doors.sock")
}

fn send_door_request(socket: Option<PathBuf>, req_val: &Value) -> Result<Value> {
    #[cfg(unix)]
    {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixStream;
        let sock = socket.unwrap_or_else(default_doors_socket);
        let mut stream = UnixStream::connect(&sock)
            .map_err(|e| anyhow!("cannot connect to doors socket {}: {e}", sock.display()))?;
        let req = format!("{}\n", req_val);
        stream.write_all(req.as_bytes())?;
        stream.flush()?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let resp: Value = serde_json::from_str(&line)?;
        if resp.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            return Err(anyhow!(
                "door refused: {}",
                resp.get("error").and_then(|v| v.as_str()).unwrap_or("unknown error")
            ));
        }
        Ok(resp)
    }
    #[cfg(not(unix))]
    {
        let _ = (socket, req_val);
        Err(anyhow!("doors socket is supported on Unix platforms only"))
    }
}

fn resolve_door_token_for(name: &str) -> Result<String> {
    let doors_dir = default_doors_socket()
        .parent()
        .unwrap_or_else(|| std::path::Path::new("/tmp"))
        .to_path_buf();
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(tf) = std::env::var("OF_DOOR_TOKEN_FILE") {
        if !tf.trim().is_empty() {
            candidates.push(PathBuf::from(tf));
        }
    }
    if let Ok(pos) = std::env::var("OF_POSITION") {
        if !pos.trim().is_empty() {
            candidates.push(doors_dir.join(name).join(format!("{pos}.token")));
        }
    }
    candidates.push(doors_dir.join(name).join("default.token"));
    for p in &candidates {
        if let Ok(raw) = std::fs::read_to_string(p) {
            let t = raw.trim().to_string();
            if !t.is_empty() {
                return Ok(t);
            }
        }
    }
    Err(anyhow!(
        "no scoped door token found for door {name:?} (checked {})",
        candidates
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

fn fetch_door_token(socket: Option<PathBuf>, name: &str) -> Result<Value> {
    let dtok = resolve_door_token_for(name)?;
    send_door_request(
        socket,
        &json!({ "door": name, "action": "token", "door_token": dtok }),
    )
}

async fn run_door_cmd(sub: DoorCmd) -> Result<()> {
    match sub {
        DoorCmd::Credential { name, socket, action } => {
            if action != "get" {
                return Ok(());
            }
            use std::io::BufRead;
            let mut wanted_host = String::new();
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                let t = line.trim();
                if t.is_empty() {
                    break;
                }
                if let Some(h) = t.strip_prefix("host=") {
                    wanted_host = h.to_string();
                }
            }
            let resp = fetch_door_token(socket, &name)?;
            let door_host = resp.get("host").and_then(|v| v.as_str()).unwrap_or("");
            if !door_host.is_empty() && !wanted_host.is_empty() && wanted_host != door_host {
                return Ok(());
            }
            let user = resp.get("username").and_then(|v| v.as_str()).unwrap_or("x-access-token");
            let tok = resp.get("token").and_then(|v| v.as_str()).unwrap_or("");
            println!("protocol=https\nhost={door_host}\nusername={user}\npassword={tok}");
            Ok(())
        }
        DoorCmd::Env { name, env_var, socket, deny_subcmd, cmd } => {
            if let Some(matched) = find_denied_subcmd(&cmd[1..], &deny_subcmd) {
                eprintln!("DENIED: subcommand {:?} is disabled on door {:?}", matched, name);
                std::process::exit(2);
            }
            let resp = fetch_door_token(socket, &name)?;
            let tok = resp
                .get("token")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("missing token from door {name:?}"))?;
            let mut c = Command::new(&cmd[0]);
            c.args(&cmd[1..]).env(&env_var, tok);
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                let err = c.exec();
                return Err(anyhow!("exec {:?} failed: {err}", cmd[0]));
            }
            #[cfg(not(unix))]
            {
                let status = c.status()?;
                std::process::exit(status.code().unwrap_or(1));
            }
        }
        DoorCmd::Exec { name, target, socket, token_file, cmd } => {
            let tf = token_file
                .or_else(|| std::env::var("OF_DOOR_EXEC_TOKEN_FILE").ok().map(PathBuf::from))
                .unwrap_or_else(|| {
                    let pos = std::env::var("OF_POSITION").unwrap_or_else(|_| "default".into());
                    default_doors_socket()
                        .parent()
                        .unwrap_or_else(|| std::path::Path::new("/tmp"))
                        .join(&name)
                        .join(format!("{pos}.token"))
                });
            let dtok = std::fs::read_to_string(&tf)
                .map_err(|e| anyhow!("reading door token {}: {e}", tf.display()))?
                .trim()
                .to_string();
            let remote_cmd = cmd.join(" ");
            let resp = send_door_request(
                socket,
                &json!({
                    "door": name,
                    "action": "exec",
                    "door_token": dtok,
                    "target": target,
                    "command": remote_cmd,
                }),
            )?;
            if let Some(s) = resp.get("stdout").and_then(|v| v.as_str()) {
                print!("{s}");
            }
            if let Some(s) = resp.get("stderr").and_then(|v| v.as_str()) {
                eprint!("{s}");
            }
            let code = resp.get("exit_code").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        DoorCmd::Ssh { name, ssh_args } => {
            #[cfg(unix)]
            {
                use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
                let mut socket: Option<PathBuf> = std::env::var("OF_DOOR_SOCKET")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(PathBuf::from);
                let mut token_file: Option<PathBuf> = std::env::var("OF_DOOR_EXEC_TOKEN_FILE")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(PathBuf::from);
                let mut idx = 0usize;
                while idx < ssh_args.len() {
                    if ssh_args[idx] == "--of-socket" && idx + 1 < ssh_args.len() {
                        socket = Some(PathBuf::from(&ssh_args[idx + 1]));
                        idx += 2;
                    } else if ssh_args[idx] == "--of-token-file" && idx + 1 < ssh_args.len() {
                        token_file = Some(PathBuf::from(&ssh_args[idx + 1]));
                        idx += 2;
                    } else {
                        break;
                    }
                }
                let parsed = parse_ssh_cli_args(&ssh_args[idx..])?;
                let sock = socket.unwrap_or_else(default_doors_socket);
                let tf = token_file.unwrap_or_else(|| {
                    let pos = std::env::var("OF_POSITION").unwrap_or_else(|_| "default".into());
                    sock.parent()
                        .unwrap_or_else(|| std::path::Path::new("/tmp"))
                        .join(&name)
                        .join(format!("{pos}.token"))
                });
                let dtok = std::fs::read_to_string(&tf)
                    .map_err(|e| anyhow!("reading door token {}: {e}", tf.display()))?
                    .trim()
                    .to_string();

                let stream = tokio::net::UnixStream::connect(&sock)
                    .await
                    .map_err(|e| anyhow!("cannot connect to doors socket {}: {e}", sock.display()))?;
                let (r, mut w) = stream.into_split();
                let req = format!(
                    "{}\n",
                    json!({
                        "door": name,
                        "action": "stream",
                        "door_token": dtok,
                        "target": parsed.target,
                        "command": parsed.command,
                    })
                );
                w.write_all(req.as_bytes()).await?;
                w.flush().await?;

                let mut reader = BufReader::new(r);
                let mut line = String::new();
                reader.read_line(&mut line).await?;
                let resp: Value = serde_json::from_str(&line)
                    .map_err(|e| anyhow!("invalid handshake from door: {e}"))?;
                if resp.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                    eprintln!(
                        "door refused: {}",
                        resp.get("error").and_then(|v| v.as_str()).unwrap_or("unknown error")
                    );
                    std::process::exit(255);
                }

                let stdin_null = parsed.stdin_null;
                let stdin_task = tokio::spawn(async move {
                    if stdin_null {
                        let _ = write_stream_frame(&mut w, STREAM_FRAME_EOF_STDIN, &[]).await;
                        let _ = w.flush().await;
                        return;
                    }
                    let mut sin = tokio::io::stdin();
                    let mut buf = vec![0u8; 32 * 1024];
                    loop {
                        match sin.read(&mut buf).await {
                            Ok(0) | Err(_) => {
                                let _ = write_stream_frame(&mut w, STREAM_FRAME_EOF_STDIN, &[]).await;
                                let _ = w.flush().await;
                                break;
                            }
                            Ok(n) => {
                                if write_stream_frame(&mut w, STREAM_FRAME_STDIN, &buf[..n]).await.is_err()
                                    || w.flush().await.is_err()
                                {
                                    break;
                                }
                            }
                        }
                    }
                });

                let mut sout = tokio::io::stdout();
                let mut serr = tokio::io::stderr();
                let mut exit_code: i32 = 255;
                while let Ok(Some((tag, payload))) = read_stream_frame(&mut reader).await {
                    match tag {
                        STREAM_FRAME_STDOUT => {
                            if sout.write_all(&payload).await.is_err() {
                                break;
                            }
                            let _ = sout.flush().await;
                        }
                        STREAM_FRAME_STDERR => {
                            let _ = serr.write_all(&payload).await;
                            let _ = serr.flush().await;
                        }
                        STREAM_FRAME_EXIT => {
                            if payload.len() == 4 {
                                exit_code = i32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                            } else {
                                exit_code = 0;
                            }
                            break;
                        }
                        _ => {}
                    }
                }
                let _ = sout.flush().await;
                let _ = serr.flush().await;
                stdin_task.abort();
                std::process::exit(exit_code);
            }
            #[cfg(not(unix))]
            {
                let _ = (name, ssh_args);
                Err(anyhow!("door ssh is supported on Unix platforms only"))
            }
        }
        DoorCmd::Bridge { socket, rewrite_env, default_file, from_url, cmd } => {
            #[cfg(unix)]
            {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
                let local_addr = listener.local_addr()?;
                let bridge_url = format!("http://127.0.0.1:{}", local_addr.port());
                let sock_arc = std::sync::Arc::new(socket);
                let accept_task = tokio::spawn(async move {
                    loop {
                        let Ok((mut tcp, _)) = listener.accept().await else { break };
                        let s = std::sync::Arc::clone(&sock_arc);
                        tokio::spawn(async move {
                            if let Ok(mut unix) = tokio::net::UnixStream::connect(&*s).await {
                                let _ = tokio::io::copy_bidirectional(&mut tcp, &mut unix).await;
                            }
                        });
                    }
                });

                let mut tmp_cfg: Option<PathBuf> = None;
                let mut child = tokio::process::Command::new(&cmd[0]);
                child
                    .args(&cmd[1..])
                    .env_remove("HTTP_PROXY")
                    .env_remove("HTTPS_PROXY")
                    .env_remove("http_proxy")
                    .env_remove("https_proxy")
                    .env("NO_PROXY", "127.0.0.1,localhost")
                    .env("no_proxy", "127.0.0.1,localhost");

                if let Some(env_var) = rewrite_env {
                    let src_path = std::env::var(&env_var)
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                        .map(PathBuf::from)
                        .or(default_file);
                    if let Some(p) = src_path {
                        if let Ok(content) = std::fs::read_to_string(&p) {
                            let rewritten = content.replace(&from_url, &bridge_url);
                            let pid = std::process::id();
                            let ts = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_nanos())
                                .unwrap_or(0);
                            let tp = std::env::temp_dir().join(format!("of-door-bridge-{pid}-{ts}.cfg"));
                            {
                                use std::io::Write as _;
                                use std::os::unix::fs::OpenOptionsExt;
                                let mut f = std::fs::OpenOptions::new()
                                    .write(true)
                                    .create_new(true)
                                    .mode(0o600)
                                    .open(&tp)?;
                                f.write_all(rewritten.as_bytes())?;
                            }
                            child.env(&env_var, &tp);
                            tmp_cfg = Some(tp);
                        }
                    }
                }

                let status = child.status().await;
                accept_task.abort();
                if let Some(tp) = tmp_cfg {
                    let _ = std::fs::remove_file(tp);
                }
                let code = status?.code().unwrap_or(1);
                if code != 0 {
                    std::process::exit(code);
                }
                Ok(())
            }
            #[cfg(not(unix))]
            {
                let _ = (socket, rewrite_env, default_file, from_url, cmd);
                Err(anyhow!("door bridge is supported on Unix platforms only"))
            }
        }
    }
}

/// Match denied subcommands robustly even when callers pass leading flags (e.g., `-R org/repo pr merge`,
/// `--hostname example.com auth token`, or `--flag=val subcmd`).
fn find_denied_subcmd(argv: &[String], deny_rules: &[String]) -> Option<String> {
    if deny_rules.is_empty() {
        return None;
    }
    // Extract non-flag positional tokens while skipping common option/value pairs.
    let mut pos_tokens: Vec<&str> = Vec::new();
    let mut i = 0usize;
    let mut after_ddash = false;
    while i < argv.len() {
        let a = argv[i].as_str();
        if !after_ddash && a == "--" {
            after_ddash = true;
            i += 1;
            continue;
        }
        if !after_ddash && a.starts_with('-') && a.len() > 1 {
            if a.contains('=') {
                i += 1;
                continue;
            }
            // Value-taking single-letter or long flags commonly placed before subcommands
            if matches!(
                a,
                "-R" | "-H" | "-C" | "-c" | "-f" | "-n" | "-u" | "-o"
                    | "--repo" | "--hostname" | "--host" | "--config" | "--context" | "--namespace"
            ) && i + 1 < argv.len()
            {
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        pos_tokens.push(a);
        i += 1;
    }
    for rule in deny_rules {
        let parts: Vec<&str> = rule.split_whitespace().collect();
        if parts.is_empty() {
            continue;
        }
        if pos_tokens.len() >= parts.len() {
            for win in pos_tokens.windows(parts.len()) {
                if win == parts.as_slice() {
                    return Some(rule.clone());
                }
            }
        }
    }
    None
}

fn looks_like_git_url(s: &str) -> bool {
    s.starts_with("https://")
        || s.starts_with("http://")
        || s.starts_with("ssh://")
        || s.starts_with("file://")
        || s.starts_with("git://")
        || s.starts_with("git@")
}

fn infer_pkg_name_from_url_or_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim_end_matches('/');
    let tail = trimmed.rsplit(['/', ':']).next()?;
    let stripped = tail.strip_suffix(".git").unwrap_or(tail);
    if of_lua_core::valid_pkg_name(stripped) {
        Some(stripped.to_string())
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_bench_add_spec(
    project: &std::path::Path,
    target: &str,
    name_override: Option<String>,
    git: Option<String>,
    path: Option<PathBuf>,
    mut tag: Option<String>,
    mut rev: Option<String>,
    branch: Option<String>,
    subdir: Option<String>,
    host: Option<String>,
) -> Result<(String, of_bench::BenchPackageDecl)> {
    if git.is_some() && path.is_some() {
        return Err(anyhow!("bench add: cannot specify both --git and --path"));
    }
    if let Some(p) = path {
        if tag.is_some() || rev.is_some() || branch.is_some() || subdir.is_some() {
            return Err(anyhow!(
                "bench add: --tag, --rev, --branch, and --subdir cannot be combined with --path"
            ));
        }
        let pkg_name = name_override.unwrap_or_else(|| target.to_string());
        if !of_lua_core::valid_pkg_name(&pkg_name) {
            return Err(anyhow!("bench add: invalid package name {pkg_name:?}"));
        }
        return Ok((
            pkg_name,
            of_bench::BenchPackageDecl::Local {
                path: p.display().to_string(),
            },
        ));
    }
    if let Some(url) = git {
        of_bench::validate_git_url(&url)?;
        let pkg_name = name_override.unwrap_or_else(|| target.to_string());
        if !of_lua_core::valid_pkg_name(&pkg_name) {
            return Err(anyhow!("bench add: invalid package name {pkg_name:?}"));
        }
        return Ok((
            pkg_name,
            of_bench::BenchPackageDecl::Git {
                url,
                tag,
                rev,
                branch,
                subdir,
            },
        ));
    }
    if looks_like_git_url(target) {
        of_bench::validate_git_url(target)?;
        let pkg_name = match name_override {
            Some(n) => {
                if !of_lua_core::valid_pkg_name(&n) {
                    return Err(anyhow!("bench add: invalid package name {n:?}"));
                }
                n
            }
            None => infer_pkg_name_from_url_or_path(target).ok_or_else(|| {
                anyhow!("bench add: cannot infer valid package name from {target:?}; pass --name <pkg>")
            })?,
        };
        return Ok((
            pkg_name,
            of_bench::BenchPackageDecl::Git {
                url: target.to_string(),
                tag,
                rev,
                branch,
                subdir,
            },
        ));
    }
    if target.contains('/') {
        let (repo_part, at_ref) = match target.split_once('@') {
            Some((r, rf)) => {
                if rf.is_empty() {
                    return Err(anyhow!("bench add: empty ref after '@' in {target:?}"));
                }
                (r, Some(rf))
            }
            None => (target, None),
        };
        if repo_part.starts_with('-')
            || repo_part.contains("..")
            || repo_part.contains('\\')
            || repo_part.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(anyhow!("bench add: invalid repository shorthand {target:?}"));
        }
        let segments: Vec<&str> = repo_part.split('/').collect();
        if segments.len() < 2 || segments.iter().any(|s| s.is_empty()) {
            return Err(anyhow!(
                "bench add: expected <owner>/<pkg>[@<tag|rev>], got {target:?}"
            ));
        }
        let pkg_name = match name_override {
            Some(n) => {
                if !of_lua_core::valid_pkg_name(&n) {
                    return Err(anyhow!("bench add: invalid package name {n:?}"));
                }
                n
            }
            None => infer_pkg_name_from_url_or_path(repo_part).ok_or_else(|| {
                anyhow!("bench add: cannot infer valid package name from {repo_part:?}; pass --name <pkg>")
            })?,
        };
        let base_host = host
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("OF_BENCH_GIT_HOST")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| of_bench::read_benchfile_git_host(project))
            .ok_or_else(|| {
                anyhow!(
                    "bench add: shorthand {target:?} requires --host <base-url>, OF_BENCH_GIT_HOST, or `source {{ git_host = \"...\" }}` in Benchfile (or pass explicit --git <url>)"
                )
            })?;
        of_bench::validate_git_url(&base_host)?;
        let clean_repo = repo_part.strip_suffix(".git").unwrap_or(repo_part);
        let url = format!("{}/{}.git", base_host.trim_end_matches('/'), clean_repo);
        if let Some(rf) = at_ref {
            if tag.is_some() || rev.is_some() || branch.is_some() {
                return Err(anyhow!(
                    "bench add: cannot combine '@{rf}' shorthand with --tag, --rev, or --branch"
                ));
            }
            if rf.len() == 40 && rf.bytes().all(|b| b.is_ascii_hexdigit()) {
                rev = Some(rf.to_ascii_lowercase());
            } else {
                of_bench::validate_git_ref("tag", rf)?;
                tag = Some(rf.to_string());
            }
        }
        return Ok((
            pkg_name,
            of_bench::BenchPackageDecl::Git {
                url,
                tag,
                rev,
                branch,
                subdir,
            },
        ));
    }
    Err(anyhow!(
        "bench add: specify --git <url> or --path <dir> (or shorthand <owner>/<pkg>[@<tag>] with --host / OF_BENCH_GIT_HOST)"
    ))
}

fn restore_benchfile(project: &std::path::Path, prev: Option<String>) {
    let bf_path = project.join("Benchfile");
    match prev {
        Some(old) => {
            let _ = std::fs::write(&bf_path, old);
        }
        None => {
            let _ = std::fs::remove_file(&bf_path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deny_subcmd_catches_leading_flags_and_values() {
        let rules = vec!["auth token".into(), "pr merge".into()];
        let a1: Vec<String> = vec!["-R", "org/repo", "pr", "merge", "42"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(find_denied_subcmd(&a1, &rules).as_deref(), Some("pr merge"));

        let a2: Vec<String> = vec!["--hostname=example.com", "auth", "token"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(find_denied_subcmd(&a2, &rules).as_deref(), Some("auth token"));

        let ok: Vec<String> = vec!["-R", "org/repo", "pr", "view", "42"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(find_denied_subcmd(&ok, &rules), None);
    }

    #[test]
    fn cli_parses_done_task_reopen_task_and_who_json() {
        let parsed = Cli::try_parse_from([
            "of-rs",
            "cli",
            "status",
            "working",
            "--done-task",
            "AC-42",
            "--note",
            "verified",
        ])
        .unwrap();
        match parsed.cmd {
            Cmd::Cli {
                sub:
                    HotCliCmd::Status {
                        state,
                        done_task,
                        reopen_task,
                        note,
                        ..
                    },
            } => {
                assert_eq!(state, "working");
                assert_eq!(done_task.as_deref(), Some("AC-42"));
                assert_eq!(reopen_task, None);
                assert_eq!(note.as_deref(), Some("verified"));
            }
            _ => panic!("expected HotCliCmd::Status"),
        }

        let parsed_reopen = Cli::try_parse_from([
            "of-rs",
            "cli",
            "status",
            "working",
            "--reopen-task",
            "AC-43",
        ])
        .unwrap();
        match parsed_reopen.cmd {
            Cmd::Cli {
                sub: HotCliCmd::Status { reopen_task, .. },
            } => assert_eq!(reopen_task.as_deref(), Some("AC-43")),
            _ => panic!("expected HotCliCmd::Status"),
        }

        let parsed_who = Cli::try_parse_from(["of-rs", "cli", "who", "--org", "acme", "--json"]).unwrap();
        match parsed_who.cmd {
            Cmd::Cli {
                sub: HotCliCmd::Who { org, json },
            } => {
                assert_eq!(org.as_deref(), Some("acme"));
                assert!(json);
            }
            _ => panic!("expected HotCliCmd::Who"),
        }
    }

    #[test]
    fn cli_parses_bench_add_git_path_and_shorthand() {
        let p_git = Cli::try_parse_from([
            "of-rs",
            "bench",
            "add",
            "--project",
            "/tmp/org",
            "demo-pkg",
            "--git",
            "https://example.org/acme/demo-pkg.git",
            "--tag",
            "v0.1.0",
            "--subdir",
            "pkgs/demo",
        ])
        .unwrap();
        match p_git.cmd {
            Cmd::Bench {
                sub:
                    BenchCmd::Add {
                        project,
                        target,
                        git,
                        tag,
                        subdir,
                        ..
                    },
            } => {
                assert_eq!(project, PathBuf::from("/tmp/org"));
                assert_eq!(target, "demo-pkg");
                assert_eq!(git.as_deref(), Some("https://example.org/acme/demo-pkg.git"));
                assert_eq!(tag.as_deref(), Some("v0.1.0"));
                assert_eq!(subdir.as_deref(), Some("pkgs/demo"));
            }
            _ => panic!("expected BenchCmd::Add"),
        }

        let (name, decl) = resolve_bench_add_spec(
            std::path::Path::new("."),
            "acme/demo-pkg@v0.2.0",
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some("https://git.example.org".into()),
        )
        .unwrap();
        assert_eq!(name, "demo-pkg");
        match decl {
            of_bench::BenchPackageDecl::Git { url, tag, rev, .. } => {
                assert_eq!(url, "https://git.example.org/acme/demo-pkg.git");
                assert_eq!(tag.as_deref(), Some("v0.2.0"));
                assert_eq!(rev, None);
            }
            _ => panic!("expected Git decl"),
        }

        // Full URL shorthand derives package name cleanly
        let (name_url, decl_url) = resolve_bench_add_spec(
            std::path::Path::new("."),
            "https://example.org/acme/demo-pkg.git",
            None,
            None,
            None,
            Some("v0.1.0".into()),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(name_url, "demo-pkg");
        assert!(matches!(decl_url, of_bench::BenchPackageDecl::Git { .. }));

        // Option injection rejected in bench add
        assert!(resolve_bench_add_spec(
            std::path::Path::new("."),
            "demo-pkg",
            None,
            Some("--upload-pack=id".into()),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .is_err());

        // Local path mode
        let (name_p, decl_p) = resolve_bench_add_spec(
            std::path::Path::new("."),
            "local-pkg",
            None,
            None,
            Some(PathBuf::from("../pkgs/local-pkg")),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(name_p, "local-pkg");
        assert!(matches!(decl_p, of_bench::BenchPackageDecl::Local { .. }));
    }
}
