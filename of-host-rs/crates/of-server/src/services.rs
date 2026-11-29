//! Declarative service & wrapper installer (`of-rs services install`).
//!
//! Eliminates hand-written systemd unit files, `listen.yaml`, and wrapper scripts on fresh machines.
//! 100% zero-opinion: all paths, binary locations, and terminal adapters are passed via CLI flags or
//! discovered from the active user environment.

use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

#[derive(Debug, Clone)]
pub struct ServicesInstallOpts {
    pub project: PathBuf,
    pub org: String,
    pub bind: String,
    pub terminal_bin: Option<String>,
    pub views_dir: PathBuf,
    pub of_rs_bin: PathBuf,
    pub legacy_dispatch: Option<PathBuf>,
    pub legacy_step: Option<PathBuf>,
    pub legacy_of_bin: Option<PathBuf>,
    pub home_dir: PathBuf,
    pub include_coord: bool,
    pub include_supervisor: bool,
    pub use_lua_asks: bool,
    pub apply: bool,
    pub reload: bool,
}

pub fn render_plan(opts: &ServicesInstallOpts) -> BTreeMap<PathBuf, (String, u32)> {
    let mut files: BTreeMap<PathBuf, (String, u32)> = BTreeMap::new();
    let home = &opts.home_dir;
    let cfg_dir = home.join(".config").join("of");
    let state_dir = home.join(".local").join("state").join("of");
    let unit_dir = home.join(".config").join("systemd").join("user");
    let bin_dir = home.join(".local").join("bin");

    let of_rs = opts.of_rs_bin.display();
    let proj = opts.project.display();
    let sd = state_dir.display();
    let folds_lua = opts.views_dir.join("lib").join("folds.lua");
    let blocked_lua = opts.views_dir.join("lib").join("blocked.lua");
    let asks_lua = opts.views_dir.join("lib").join("asks.lua");
    let pulse_lua = opts.views_dir.join("lib").join("pulse.lua");

    // 1. ~/.config/of/listen.yaml
    let fl = folds_lua.display();
    let mut listen_yaml = format!(
        concat!(
            "state_dir: {sd}\n",
            "poll_ms: 500\n",
            "heartbeat_s: 5\n",
            "spool_s: 10\n",
            "ticks_stale_s: 900\n",
            "\n",
            "folds:\n",
            "  - name: answers\n",
            "    version: \"1\"\n",
            "    names: [\"of.agent_question_answered\"]\n",
            "    script: {fl}\n",
            "    function: answers\n",
            "  - name: decisions\n",
            "    version: \"1\"\n",
            "    names: [\"of.decision_proposed\", \"of.decision_accepted\", \"of.decision_refused\", \"of.decision_off\"]\n",
            "    script: {fl}\n",
            "    function: decisions\n",
            "  - name: pr_states\n",
            "    version: \"1\"\n",
            "    names: [\"of.pr_state\"]\n",
            "    script: {fl}\n",
            "    function: pr_states\n",
            "  - name: diffs_applied\n",
            "    version: \"1\"\n",
            "    names: [\"of.diff_applied\"]\n",
            "    script: {fl}\n",
            "    function: diffs_applied\n",
            "  - name: loop_events\n",
            "    version: \"3\"\n",
            "    names: [\"of.loop_hypothesis\", \"of.loop_run\", \"of.loop_decision\", \"of.loop_cost\", \"of.loop_run_located\", \"of.loop_wait\"]\n",
            "    script: {fl}\n",
            "    function: loop_events\n",
            "  - name: handover_scopes\n",
            "    version: \"1\"\n",
            "    names: [\"of.handover_created\", \"of.handover_accepted\", \"of.handover_blocked\", \"of.handover_closed\", \"of.handover_completed\"]\n",
            "    script: {fl}\n",
            "    function: handover_scopes\n",
            "    output_file: {sd}/handover-scopes.json\n",
        ),
        sd = sd,
        fl = fl,
    );

    if let Some(ref term) = opts.terminal_bin {
        listen_yaml.push_str(&format!(
            "\nscreen_checks:\n  - name: blocked\n    interval_s: 30\n    terminal_bin: {term}\n    script: {}\n    function: detect\n",
            blocked_lua.display()
        ));
    }

    if opts.use_lua_asks {
        listen_yaml.push_str(&format!(
            "\nlua_views:\n  - name: asks\n    version: \"31\"\n    mode: card_view\n    script: {}\n    function: project_and_group\n    min_gap_s: 3\n    trigger_events:\n      - of.agent_question\n      - of.agent_question_answered\n      - of.permission_request\n      - of.permission_denied\n      - of.permission_resolved\n      - of.ask_withdrawn\n      - of.ask_amended\n      - of.ask_reassigned\n      - of.ask_escalated\n      - of.ask_ref\n      - of.decision_accepted\n      - of.agent_question_judged\n      - of.human_prompt\n      - of.turn_end\n      - of.session_end\n      - of.state_declared\n  - name: pulse\n    version: \"1\"\n    mode: pulse_eval\n    script: {}\n    function: evaluate\n    interval_s: 300\n",
            asks_lua.display(),
            pulse_lua.display()
        ));
    }

    if let Some(ref step_py) = opts.legacy_step {
        listen_yaml.push_str("\njobs:\n");
        if !opts.use_lua_asks {
            listen_yaml.push_str(&format!(
                "  - name: asks\n    version: \"31\"\n    own_cursor: true\n    bump_views_seq: true\n    min_gap_s: 3\n    timeout_s: 60\n    trigger_events: [\"of.agent_question\", \"of.agent_question_answered\", \"of.permission_request\", \"of.ask_withdrawn\", \"of.ask_amended\", \"of.ask_reassigned\", \"of.ask_escalated\", \"of.ask_ref\", \"of.decision_accepted\", \"of.agent_question_judged\", \"of.human_prompt\", \"of.turn_end\", \"of.session_end\", \"of.state_declared\", \"of.redacted\"]\n    cmd: [\"/usr/bin/python3\", \"{}\", \"asks\"]\n    log_file: listen.log\n",
                step_py.display()
            ));
        }
        listen_yaml.push_str(&format!(
            "  - name: waits\n    version: \"2\"\n    any_event: true\n    only_when_dirty: true\n    interval_s: 300\n    timeout_s: 120\n    cmd: [\"/usr/bin/python3\", \"{}\", \"waits\"]\n    log_file: listen.log\n",
            step_py.display()
        ));
        if let Some(ref lbin) = opts.legacy_of_bin {
            if !opts.use_lua_asks {
                listen_yaml.push_str(&format!(
                    "  - name: pulse\n    version: \"1\"\n    interval_s: 300\n    timeout_s: 280\n    cmd: [\"/usr/bin/python3\", \"{}\", \"pulse\", \"--quiet\"]\n    log_file: pulse.log\n",
                    lbin.display()
                ));
            }
            listen_yaml.push_str(&format!(
                "  - name: archive\n    version: \"1\"\n    interval_s: 3600\n    nice: 15\n    timeout_s: 600\n    cmd: [\"/usr/bin/python3\", \"{}\", \"archive\", \"--quiet\", \"--budget\", \"60\"]\n    log_file: archive.log\n",
                lbin.display()
            ));
        }
    }
    files.insert(cfg_dir.join("listen.yaml"), (listen_yaml, 0o600));

    let env_block = format!(
        "Environment=OF_AUTOMATION=1\nEnvironment=SSH_AUTH_SOCK=\nEnvironment=PATH={}:/usr/local/bin:/usr/bin:/bin\n",
        bin_dir.display()
    );

    // 2. of-supervisor.service
    if opts.include_supervisor {
        let sup_unit = format!(
            "[Unit]\nDescription=Organic Framework v2 Rust Supervisor ({org})\nAfter=network.target\n\n\
[Service]\nType=simple\nWorkingDirectory={proj}\n{env_block}Environment=HOME={home}\n\
ExecStart={of_rs} up --project {proj} --org {org} --bind {bind} --socket {sd}/doors/hook.sock\n\
Restart=always\nRestartSec=2\nStandardOutput=journal\nStandardError=journal\n\n\
[Install]\nWantedBy=default.target\n",
            org = opts.org,
            home = home.display(),
            bind = opts.bind
        );
        files.insert(unit_dir.join("of-supervisor.service"), (sup_unit, 0o644));
    }

    // 3. of-relay.service
    let term_arg = opts
        .terminal_bin
        .as_deref()
        .map(|t| format!(" --terminal-bin {t}"))
        .unwrap_or_default();
    let relay_unit = format!(
        "[Unit]\nDescription=Organic Framework relay (v2 Rust)\nAfter=of-server.service\n\n\
[Service]\nExecStart={of_rs} relay{term_arg}\nRestart=always\nRestartSec=5\n{env_block}\
StandardOutput=append:{sd}/relay.log\nStandardError=append:{sd}/relay.log\n\n\
[Install]\nWantedBy=default.target\n"
    );
    files.insert(unit_dir.join("of-relay.service"), (relay_unit, 0o644));

    // 4. of-listen.service + watchdog
    let listen_unit = format!(
        "[Unit]\nDescription=Organic Framework listen (v2 Rust + Lua)\nAfter=of-server.service\n\n\
[Service]\nExecStart={of_rs} listen --config {}/listen.yaml\nRestart=always\nRestartSec=5\n{env_block}\
StandardOutput=append:{sd}/listen.log\nStandardError=append:{sd}/listen.log\n\n\
[Install]\nWantedBy=default.target\n",
        cfg_dir.display()
    );
    files.insert(unit_dir.join("of-listen.service"), (listen_unit, 0o644));

    let lw_unit = format!(
        "[Unit]\nDescription=Organic Framework listen-watchdog (v2 Rust)\nPartOf=of-listen-watchdog.timer\n\n\
[Service]\nExecStart={of_rs} watchdog --name of-listen --unit of-listen.service --state-file {sd}/listen-watchdog.json --heartbeat-file {sd}/listen.heartbeat --stale-secs 120 --ticks-file {sd}/listen.ticks --ticks-stale-secs 900\n\
Type=oneshot\n{env_block}StandardOutput=append:{sd}/listen-watchdog.log\nStandardError=append:{sd}/listen-watchdog.log\n"
    );
    files.insert(unit_dir.join("of-listen-watchdog.service"), (lw_unit, 0o644));
    files.insert(
        unit_dir.join("of-listen-watchdog.timer"),
        (
            "[Unit]\nDescription=Check the Organic Framework listener\n\n[Timer]\nOnBootSec=60\nOnUnitActiveSec=60\n\n[Install]\nWantedBy=timers.target\n".into(),
            0o644,
        ),
    );

    // 5. Optional of-server.service + watchdog + backup
    if opts.include_coord {
        let srv_unit = format!(
            "[Unit]\nDescription=Organic Framework coordination server (v2 Rust)\nAfter=network.target\n\n\
[Service]\nExecStart={of_rs} coord --config {}/server.yaml\nRestart=always\nRestartSec=5\n{env_block}\
StandardOutput=append:{sd}/server.log\nStandardError=append:{sd}/server.log\n\n\
[Install]\nWantedBy=default.target\n",
            cfg_dir.display()
        );
        files.insert(unit_dir.join("of-server.service"), (srv_unit, 0o644));

        let sw_unit = format!(
            "[Unit]\nDescription=Organic Framework server-watchdog (v2 Rust)\nPartOf=of-server-watchdog.timer\n\n\
[Service]\nExecStart={of_rs} watchdog --name of-server --unit of-server.service --state-file {sd}/server/watchdog.json --http-unix {sd}/server/http.sock --http-path /v1/health\n\
Type=oneshot\n{env_block}StandardOutput=append:{sd}/server-watchdog.log\nStandardError=append:{sd}/server-watchdog.log\n"
        );
        files.insert(unit_dir.join("of-server-watchdog.service"), (sw_unit, 0o644));
        files.insert(
            unit_dir.join("of-server-watchdog.timer"),
            (
                "[Unit]\nDescription=Check the Organic Framework server\n\n[Timer]\nOnBootSec=60\nOnUnitActiveSec=60\n\n[Install]\nWantedBy=timers.target\n".into(),
                0o644,
            ),
        );

        let bk_unit = format!(
            "[Unit]\nDescription=Organic Framework server-backup (v2 Rust)\nPartOf=of-server-backup.timer\n\n\
[Service]\nExecStart={of_rs} backup --db {sd}/server/server.db --backup-dir {sd}/server/backups --keep-days 14\n\
Type=oneshot\n{env_block}StandardOutput=append:{sd}/server-backup.log\nStandardError=append:{sd}/server-backup.log\n"
        );
        files.insert(unit_dir.join("of-server-backup.service"), (bk_unit, 0o644));
        files.insert(
            unit_dir.join("of-server-backup.timer"),
            (
                "[Unit]\nDescription=Back up the Organic Framework server\n\n[Timer]\nOnCalendar=*-*-* 03:30:00 UTC\nPersistent=true\n\n[Install]\nWantedBy=timers.target\n".into(),
                0o644,
            ),
        );
    }

    // 6. Native Rust wrapper shims (~/.local/bin/{of,of-hook,of-statusline})
    let of_wrapper_path = bin_dir.join("of");
    let of_bak_path = bin_dir.join("of.pre-v2-bak");
    let fallback_line = if let Some(p) = opts.legacy_dispatch.as_deref() {
        format!("exec \"/usr/bin/python3\" \"{}\" \"of\" \"$@\"", p.display())
    } else if let Some(p) = opts.legacy_of_bin.as_deref() {
        if p == of_wrapper_path {
            "echo \"of: legacy fallback points back to wrapper; pass --legacy-of-bin or --legacy-dispatch\" >&2; exit 1".to_string()
        } else {
            format!("exec \"{}\" \"$@\"", p.display())
        }
    } else {
        format!(
            "if [ -x \"{bak}\" ]; then exec \"{bak}\" \"$@\"; else echo \"of: unhandled subcommand '$1' (pass --legacy-of-bin or --legacy-dispatch to services install)\" >&2; exit 1; fi",
            bak = of_bak_path.display()
        )
    };
    let of_shim = format!(
        "#!/bin/sh\n# Native Rust fast-path dispatcher (generated by `of-rs services install`).\n\
if [ \"${{OF_USE_PYTHON:-0}}\" != \"1\" ] && [ -x \"{of_rs}\" ]; then\n\
  case \"$1\" in\n\
    status)\n\
      case \"$2\" in working|waiting|idle|done)\n\
        use_rs=1; s=0; skip=0\n\
        for a in \"$@\"; do\n\
          if [ \"$s\" = \"0\" ]; then s=1; continue; fi\n\
          if [ \"$skip\" = \"1\" ]; then skip=0; continue; fi\n\
          case \"$a\" in --on|--from|--note|--answered|--done-task|--reopen-task|--org) skip=1 ;; --on=*|--from=*|--note=*|--answered=*|--done-task=*|--reopen-task=*|--org=*) ;; -*) use_rs=0 ;; esac\n\
        done\n\
        [ \"$use_rs\" = \"1\" ] && exec \"{of_rs}\" cli \"$@\" ;;\n\
      esac ;;\n\
    asks)\n\
      use_rs=1; s=0\n\
      for a in \"$@\"; do if [ \"$s\" = \"0\" ]; then s=1; continue; fi; case \"$a\" in --chat|--all|--org) ;; -*|answer|answered|withdraw|reassign|deliver|deny|reopen|check) use_rs=0 ;; esac; done\n\
      [ \"$use_rs\" = \"1\" ] && exec \"{of_rs}\" cli \"$@\" ;;\n\
    who)\n\
      use_rs=1; s=0; skip=0\n\
      for a in \"$@\"; do if [ \"$s\" = \"0\" ]; then s=1; continue; fi; if [ \"$skip\" = \"1\" ]; then skip=0; continue; fi; case \"$a\" in --org) skip=1 ;; --org=*|--json) ;; -*) use_rs=0 ;; esac; done\n\
      [ \"$use_rs\" = \"1\" ] && exec \"{of_rs}\" cli \"$@\" ;;\n\
    send)\n\
      use_rs=1; for a in \"$@\"; do case \"$a\" in -h|--help|--grant|--file|--dry-run) use_rs=0 ;; esac; done\n\
      [ \"$use_rs\" = \"1\" ] && exec \"{of_rs}\" cli \"$@\" ;;\n\
    inbox)\n\
      use_rs=0; for a in \"$@\"; do [ \"$a\" = \"--mine\" ] && use_rs=1; done\n\
      for a in \"$@\"; do case \"$a\" in -h|--help|--taken|--all|--json) use_rs=0 ;; esac; done\n\
      [ \"$use_rs\" = \"1\" ] && exec \"{of_rs}\" cli \"$@\" ;;\n\
    ask)\n\
      use_rs=1; s=0\n\
      for a in \"$@\"; do if [ \"$s\" = \"0\" ]; then s=1; continue; fi; case \"$a\" in --options|--options=*|--to|--to=*|--from|--from=*|--blocking|--tags|--tags=*|--due|--due=*|--org|--org=*) ;; -*) use_rs=0 ;; esac; done\n\
      [ \"$use_rs\" = \"1\" ] && exec \"{of_rs}\" cli \"$@\" ;;\n\
  esac\n\
fi\n\
{fallback_line}\n"
    );
    files.insert(of_wrapper_path.clone(), (of_shim, 0o755));
    let hook_wrapper_path = bin_dir.join("of-hook");
    let hook_bak_path = bin_dir.join("of-hook.pre-v2-bak");
    let hook_legacy_line = if let Some(p) = opts.legacy_dispatch.as_deref() {
        format!("exec \"/usr/bin/python3\" \"{}\" \"of-hook\" \"$@\"", p.display())
    } else if let Some(p) = opts.legacy_of_bin.as_deref() {
        if p == of_wrapper_path || p == hook_wrapper_path {
            format!("exec \"{of_rs}\" hook-fast \"$@\"")
        } else {
            format!("exec \"{}\" hook \"$@\"", p.display())
        }
    } else {
        format!(
            "if [ -x \"{bak}\" ]; then exec \"{bak}\" \"$@\"; else exec \"{of_rs}\" hook-fast \"$@\"; fi",
            bak = hook_bak_path.display()
        )
    };
    let hook_shim = format!(
        "#!/bin/sh\n# Native Rust fast-path hook shim (generated by `of-rs services install`).\n\
case \"$1\" in\n\
  PreToolUse|before_tool) exec \"{of_rs}\" hook-fast \"$@\" ;;\n\
  *) {hook_legacy_line} ;;\n\
esac\n"
    );
    files.insert(hook_wrapper_path, (hook_shim, 0o755));
    files.insert(
        bin_dir.join("of-statusline"),
        (
            format!("#!/bin/sh\n# Generated by `of-rs services install`.\nexec \"{of_rs}\" statusline\n"),
            0o755,
        ),
    );

    files
}

fn is_generated_v2_file(path: &std::path::Path) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    raw.contains("of-rs services install")
        || raw.contains("of-rs hook-fast")
        || raw.contains("of-rs statusline")
}

pub fn run_services_install(opts: ServicesInstallOpts) -> Result<()> {
    let plan = render_plan(&opts);
    for (path, (content, mode)) in &plan {
        if !opts.apply {
            println!("[dry-run] would write {} ({} bytes, mode {:o})", path.display(), content.len(), mode);
            continue;
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        if let Ok(meta) = fs::symlink_metadata(path) {
            let bak = PathBuf::from(format!("{}.pre-v2-bak", path.display()));
            if !bak.exists() && !is_generated_v2_file(path) {
                if meta.file_type().is_symlink() {
                    #[cfg(unix)]
                    if let Ok(target) = fs::read_link(path) {
                        let _ = std::os::unix::fs::symlink(target, &bak);
                    }
                } else {
                    let _ = fs::copy(path, &bak);
                }
            }
        }
        let tmp = PathBuf::from(format!("{}.tmp.{}", path.display(), std::process::id()));
        fs::write(&tmp, content.as_bytes())?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(*mode))?;
        fs::rename(&tmp, path)?;
        println!("wrote {} (mode {:o})", path.display(), mode);
    }

    if opts.apply && opts.reload {
        let _ = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status();
        let mut timers = vec!["of-listen-watchdog.timer"];
        if opts.include_coord {
            timers.push("of-server-watchdog.timer");
            timers.push("of-server-backup.timer");
        }
        for t in timers {
            let _ = Command::new("systemctl")
                .args(["--user", "enable", "--now", t])
                .status();
        }
        println!("reloaded systemd user units and enabled timers");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn services_install_writes_all_units_listen_yaml_and_wrappers() {
        let dir = std::env::temp_dir().join(format!("of-svc-install-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let opts = ServicesInstallOpts {
            project: dir.join("org"),
            org: "acme".into(),
            bind: "127.0.0.1:7429".into(),
            terminal_bin: Some("/usr/bin/term-mux".into()),
            views_dir: dir.join("packages/of-views"),
            of_rs_bin: dir.join(".local/bin/of-rs"),
            legacy_dispatch: None,
            legacy_step: None,
            legacy_of_bin: None,
            home_dir: dir.clone(),
            include_coord: true,
            include_supervisor: true,
            use_lua_asks: true,
            apply: true,
            reload: false,
        };
        run_services_install(opts).unwrap();

        assert!(dir.join(".config/of/listen.yaml").is_file());
        assert!(dir.join(".config/systemd/user/of-supervisor.service").is_file());
        assert!(dir.join(".config/systemd/user/of-server.service").is_file());
        assert!(dir.join(".config/systemd/user/of-relay.service").is_file());
        assert!(dir.join(".config/systemd/user/of-listen.service").is_file());
        assert!(dir.join(".config/systemd/user/of-server-backup.timer").is_file());
        assert!(dir.join(".local/bin/of").is_file());
        assert!(dir.join(".local/bin/of-hook").is_file());
        assert!(dir.join(".local/bin/of-statusline").is_file());

        let of_shim = fs::read_to_string(dir.join(".local/bin/of")).unwrap();
        assert!(of_shim.contains("--done-task"));
        assert!(of_shim.contains("--reopen-task"));
        assert!(of_shim.contains("--org=*|--json"));

        let ly = fs::read_to_string(dir.join(".config/of/listen.yaml")).unwrap();
        let parsed: crate::listen::ListenConfig = serde_yaml::from_str(&ly).unwrap();
        assert_eq!(parsed.folds.len(), 6);
        assert_eq!(parsed.lua_views.len(), 2);
        assert_eq!(parsed.screen_checks.len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
