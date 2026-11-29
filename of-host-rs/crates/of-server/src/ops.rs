//! Native Rust operational utilities (`of-rs watchdog` and `of-rs backup`).
//!
//! 100% zero-opinion drop-in replacements for legacy Python watchdog & SQLite backup timers:
//! - `of-rs watchdog`: probes either an HTTP-over-Unix-socket `/v1/health` endpoint OR
//!   stat-only heartbeat/ticks files; restarts a systemd user service after sustained failure
//!   with rate-limiting (`restart_gap`) and symlink-safe private state persistence.
//! - `of-rs backup`: performs a consistent online SQLite backup (`rusqlite::backup::Backup`)
//!   into `<backup_dir>/<UTC YYYY-MM-DD>/<db_name>` with 0700/0600 permissions and date retention.

use anyhow::{anyhow, bail, Context, Result};
use chrono::{Duration as ChronoDuration, Utc};
use rusqlite::{backup::Backup, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct WatchdogOpts {
    pub name: String,
    pub unit: String,
    pub state_file: PathBuf,
    pub http_unix: Option<PathBuf>,
    pub http_path: String,
    pub heartbeat_file: Option<PathBuf>,
    pub stale_secs: u64,
    pub ticks_file: Option<PathBuf>,
    pub ticks_stale_secs: u64,
    pub every_secs: u64,
    pub failing_for_secs: u64,
    pub restart_gap_secs: u64,
    pub probe_timeout_secs: u64,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct WatchState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_ok: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_check: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failing_since: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fails: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_restart: Option<f64>,
}

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn now_stamp() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn probe_http_unix(sock: &Path, http_path: &str, timeout: Duration) -> bool {
    let mut stream = match UnixStream::connect(sock) {
        Ok(s) => s,
        Err(_) => return false,
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        http_path
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 256];
    let n = match stream.read(&mut buf) {
        Ok(n) if n > 0 => n,
        _ => return false,
    };
    let head = String::from_utf8_lossy(&buf[..n]);
    head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200")
}

fn file_age_secs(path: &Path, now: f64) -> Option<f64> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() {
        return None;
    }
    let mtime = meta.modified().ok()?;
    let secs = mtime.duration_since(UNIX_EPOCH).ok()?.as_secs_f64();
    Some((now - secs).max(0.0))
}

fn probe_heartbeat(
    hb: &Path,
    stale_secs: u64,
    ticks: Option<&Path>,
    ticks_stale_secs: u64,
    now: f64,
) -> bool {
    let hb_age = match file_age_secs(hb, now) {
        Some(a) => a,
        None => return false,
    };
    if hb_age > stale_secs as f64 {
        return false;
    }
    if let Some(tp) = ticks {
        if let Some(ta) = file_age_secs(tp, now) {
            if ta > ticks_stale_secs as f64 {
                return false;
            }
        }
    }
    true
}

#[cfg(target_os = "macos")]
fn current_uid() -> u32 {
    extern "C" {
        fn getuid() -> u32;
    }
    unsafe { getuid() }
}

#[cfg(target_os = "macos")]
fn service_main_pid(unit: &str) -> Option<u32> {
    let target = format!("gui/{}/{}", current_uid(), unit);
    let out = Command::new("launchctl")
        .args(["print", &target])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("pid = ") {
            if let Ok(pid) = rest.trim().parse::<u32>() {
                if pid > 0 {
                    return Some(pid);
                }
            }
        }
    }
    None
}

#[cfg(not(target_os = "macos"))]
fn service_main_pid(unit: &str) -> Option<u32> {
    let out = Command::new("systemctl")
        .args(["--user", "show", unit, "--property=MainPID", "--value"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let pid: u32 = s.parse().ok()?;
    if pid == 0 {
        None
    } else {
        Some(pid)
    }
}

#[cfg(target_os = "macos")]
fn restart_service(unit: &str) -> Result<()> {
    let target = format!("gui/{}/{}", current_uid(), unit);
    let status = Command::new("launchctl")
        .args(["kickstart", "-k", &target])
        .status()
        .with_context(|| format!("running launchctl kickstart -k {target}"))?;
    if !status.success() {
        bail!("launchctl exited with {:?}", status.code());
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn restart_service(unit: &str) -> Result<()> {
    let status = Command::new("systemctl")
        .args(["--user", "restart", unit])
        .status()
        .with_context(|| format!("running systemctl --user restart {unit}"))?;
    if !status.success() {
        bail!("systemctl exited with {:?}", status.code());
    }
    Ok(())
}

fn save_watch_state(path: &Path, st: &WatchState) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(serde_json::to_string(st)?.as_bytes())?;
    f.sync_all().ok();
    drop(f);
    fs::rename(&tmp, path)?;
    Ok(())
}

fn load_watch_state(path: &Path) -> WatchState {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.file_type().is_symlink() {
            if let Ok(raw) = fs::read_to_string(path) {
                if let Ok(st) = serde_json::from_str::<WatchState>(&raw) {
                    return st;
                }
            }
        }
    }
    WatchState::default()
}

pub fn eval_watchdog<FProbe, FPid, FRestart>(
    opts: &WatchdogOpts,
    now: f64,
    probe_fn: FProbe,
    pid_fn: FPid,
    restart_fn: FRestart,
) -> Result<&'static str>
where
    FProbe: FnOnce() -> bool,
    FPid: FnOnce() -> Option<u32>,
    FRestart: FnOnce() -> Result<()>,
{
    let mut st = load_watch_state(&opts.state_file);
    let gap = st.last_check.map(|lc| now - lc);
    st.last_check = Some(now);

    if probe_fn() {
        if let Some(fs_at) = st.failing_since {
            let dur = (now - fs_at).max(0.0) as u64;
            let restarted = st
                .last_restart
                .map(|lr| lr >= fs_at)
                .unwrap_or(false);
            println!(
                "{} {} answers again after {} s{}",
                now_stamp(),
                opts.name,
                dur,
                if restarted { " and a restart" } else { "" }
            );
        }
        let clean = WatchState {
            last_ok: Some(now),
            last_restart: st.last_restart,
            last_check: Some(now),
            failing_since: None,
            fails: None,
        };
        save_watch_state(&opts.state_file, &clean)?;
        return Ok("ok");
    }

    let pid = match pid_fn() {
        Some(p) => p,
        None => {
            st.failing_since = None;
            st.fails = None;
            save_watch_state(&opts.state_file, &st)?;
            return Ok("stopped");
        }
    };

    if st.failing_since.is_none()
        || gap.map(|g| g > (2 * opts.every_secs) as f64).unwrap_or(true)
    {
        st.failing_since = Some(now);
        st.fails = Some(0);
    }
    let fails = st.fails.unwrap_or(0) + 1;
    st.fails = Some(fails);
    let failing = now - st.failing_since.unwrap_or(now);

    if failing < opts.failing_for_secs as f64 {
        save_watch_state(&opts.state_file, &st)?;
        return Ok("failing");
    }

    if let Some(lr) = st.last_restart {
        if now - lr < opts.restart_gap_secs as f64 {
            save_watch_state(&opts.state_file, &st)?;
            return Ok("waiting");
        }
    }

    st.last_restart = Some(now);
    save_watch_state(&opts.state_file, &st)?;
    println!(
        "{} {} (pid {}) unhealthy for {} s ({} checks); restarting {}",
        now_stamp(),
        opts.name,
        pid,
        failing as u64,
        fails,
        opts.unit
    );
    match restart_fn() {
        Ok(()) => Ok("restarted"),
        Err(e) => {
            eprintln!("{} {} restart failed: {:#}", now_stamp(), opts.name, e);
            Ok("restart_failed")
        }
    }
}

pub fn run_watchdog(opts: WatchdogOpts) -> Result<()> {
    let now = now_epoch();
    let timeout = Duration::from_secs(opts.probe_timeout_secs.max(1));
    let probe_fn = || {
        if let Some(ref sock) = opts.http_unix {
            probe_http_unix(sock, &opts.http_path, timeout)
        } else if let Some(ref hb) = opts.heartbeat_file {
            probe_heartbeat(
                hb,
                opts.stale_secs,
                opts.ticks_file.as_deref(),
                opts.ticks_stale_secs,
                now,
            )
        } else {
            false
        }
    };
    let pid_fn = || service_main_pid(&opts.unit);
    let restart_fn = || restart_service(&opts.unit);
    let res = eval_watchdog(&opts, now, probe_fn, pid_fn, restart_fn)?;
    println!("{res}");
    Ok(())
}

#[derive(Debug, Clone)]
pub struct BackupOpts {
    pub db_path: PathBuf,
    pub backup_dir: PathBuf,
    pub keep_days: i64,
    pub today_override: Option<String>,
}

fn is_yyyy_mm_dd(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
}

pub fn run_backup(opts: BackupOpts) -> Result<Vec<String>> {
    if !opts.db_path.is_file() {
        bail!("no sqlite store at {}", opts.db_path.display());
    }
    if fs::symlink_metadata(&opts.db_path)?.file_type().is_symlink() {
        bail!("refusing to back up symlink {}", opts.db_path.display());
    }

    let day = opts
        .today_override
        .clone()
        .unwrap_or_else(|| Utc::now().format("%Y-%m-%d").to_string());
    let dest_dir = opts.backup_dir.join(&day);
    fs::create_dir_all(&dest_dir)?;
    let _ = fs::set_permissions(&opts.backup_dir, fs::Permissions::from_mode(0o700));
    let _ = fs::set_permissions(&dest_dir, fs::Permissions::from_mode(0o700));

    let db_name = opts
        .db_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("server.db");
    let target = dest_dir.join(db_name);
    let tmp = dest_dir.join(format!("{}.{}.partial", db_name, std::process::id()));
    let _ = fs::remove_file(&tmp);

    // Create private partial file before SQLite writes to it
    {
        let _ = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
    }

    let backup_res: Result<()> = (|| {
        let src = Connection::open_with_flags(&opts.db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        src.busy_timeout(Duration::from_secs(30))?;
        let mut dst = Connection::open(&tmp)?;
        let bk = Backup::new(&src, &mut dst)?;
        bk.run_to_completion(256, Duration::from_millis(5), None)?;
        Ok(())
    })();

    if let Err(e) = backup_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }

    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    fs::rename(&tmp, &target)?;
    let size = fs::metadata(&target)?.len();
    let mut out = vec![format!("{}: {} {} bytes", day, db_name, size)];

    let cutoff = if let Some(ref td) = opts.today_override {
        let parsed = chrono::NaiveDate::parse_from_str(td, "%Y-%m-%d")
            .map_err(|e| anyhow!("invalid day {}: {}", td, e))?;
        (parsed - ChronoDuration::days(opts.keep_days))
            .format("%Y-%m-%d")
            .to_string()
    } else {
        (Utc::now().date_naive() - ChronoDuration::days(opts.keep_days))
            .format("%Y-%m-%d")
            .to_string()
    };

    if let Ok(rd) = fs::read_dir(&opts.backup_dir) {
        let mut names: Vec<String> = rd
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(String::from))
            .collect();
        names.sort();
        for name in names {
            if is_yyyy_mm_dd(&name) && name < cutoff {
                let p = opts.backup_dir.join(&name);
                if fs::symlink_metadata(&p)
                    .map(|m| m.is_dir() && !m.file_type().is_symlink())
                    .unwrap_or(false)
                {
                    fs::remove_dir_all(&p)?;
                    out.push(format!("removed {} from {}", name, opts.backup_dir.display()));
                }
            }
        }
    }

    for line in &out {
        println!("{line}");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchdog_restarts_after_sustained_failure_and_respects_gap() {
        let dir = std::env::temp_dir().join(format!("of-wd-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let opts = WatchdogOpts {
            name: "demo".into(),
            unit: "demo.service".into(),
            state_file: dir.join("wd.json"),
            http_unix: None,
            http_path: "/v1/health".into(),
            heartbeat_file: None,
            stale_secs: 120,
            ticks_file: None,
            ticks_stale_secs: 900,
            every_secs: 60,
            failing_for_secs: 180,
            restart_gap_secs: 900,
            probe_timeout_secs: 5,
        };

        assert_eq!(eval_watchdog(&opts, 1000.0, || true, || Some(42), || Ok(())).unwrap(), "ok");
        assert_eq!(eval_watchdog(&opts, 1060.0, || false, || Some(42), || Ok(())).unwrap(), "failing");
        assert_eq!(eval_watchdog(&opts, 1120.0, || false, || Some(42), || Ok(())).unwrap(), "failing");
        assert_eq!(eval_watchdog(&opts, 1240.0, || false, || Some(42), || Ok(())).unwrap(), "restarted");
        // Within restart_gap -> waiting
        assert_eq!(eval_watchdog(&opts, 1300.0, || false, || Some(42), || Ok(())).unwrap(), "waiting");
        // Recovers
        assert_eq!(eval_watchdog(&opts, 1360.0, || true, || Some(42), || Ok(())).unwrap(), "ok");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sqlite_online_backup_copies_db_and_prunes_old_days() {
        let dir = std::env::temp_dir().join(format!("of-bk-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("server.db");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch("CREATE TABLE t (x INT); INSERT INTO t VALUES (7);").unwrap();
        }
        let backups = dir.join("backups");
        fs::create_dir_all(backups.join("2026-11-01")).unwrap();
        fs::create_dir_all(backups.join("2026-11-25")).unwrap();

        let out = run_backup(BackupOpts {
            db_path: db,
            backup_dir: backups.clone(),
            keep_days: 14,
            today_override: Some("2026-11-28".into()),
        })
        .unwrap();
        assert!(out[0].contains("2026-11-28: server.db"));
        assert!(!backups.join("2026-11-01").exists());
        assert!(backups.join("2026-11-25").exists());
        let restored = Connection::open(backups.join("2026-11-28/server.db")).unwrap();
        let val: i64 = restored.query_row("SELECT x FROM t", [], |r| r.get(0)).unwrap();
        assert_eq!(val, 7);

        let _ = fs::remove_dir_all(&dir);
    }
}
