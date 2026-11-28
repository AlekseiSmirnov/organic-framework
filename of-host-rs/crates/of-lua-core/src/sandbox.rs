//! OS sandbox spawner for running jailed workers inside Linux `bwrap` or macOS Seatbelt (`sandbox-exec`).

use anyhow::Result;
use std::path::Path;
use std::process::Command;

#[cfg(target_os = "macos")]
fn sb_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\r', '\n'], "")
}

/// Build a `Command` that launches `bin` inside a minimal read-only OS sandbox
/// exposing only `project` (read-only), `bin` (read-only), and optional Unix socket directory.
pub fn jailed_worker_command(bin: &Path, project: &Path, socket_dir: Option<&Path>) -> Result<Command> {
    #[cfg(target_os = "linux")]
    {
        let mut cmd = Command::new("bwrap");
        cmd.args([
            "--unshare-all",
            "--unshare-user",
            "--disable-userns",
            "--die-with-parent",
            "--new-session",
            "--clearenv",
            "--setenv", "PATH", "/usr/bin:/bin",
            "--ro-bind", "/usr", "/usr",
            "--ro-bind", "/bin", "/bin",
            "--ro-bind", "/lib", "/lib",
            "--ro-bind-try", "/lib64", "/lib64",
            "--dev", "/dev",
            "--proc", "/proc",
            "--tmpfs", "/tmp",
            "--ro-bind",
        ])
        .arg(project)
        .arg(project)
        .arg("--ro-bind")
        .arg(bin)
        .arg(bin);
        if let Some(sd) = socket_dir {
            cmd.arg("--bind").arg(sd).arg(sd);
        }
        cmd.arg("--").arg(bin);
        Ok(cmd)
    }

    #[cfg(target_os = "macos")]
    {
        let bin_s = sb_escape(&bin.display().to_string());
        let proj_s = sb_escape(&project.display().to_string());
        // Import bsd.sb BEFORE (deny default) so deny-default governs user paths cleanly
        let mut profile = String::from("(version 1)\n(import \"bsd.sb\")\n(deny default)\n");
        profile.push_str(&format!("(allow process-exec (literal \"{bin_s}\"))\n"));
        profile.push_str(&format!("(allow file-read* (literal \"{bin_s}\"))\n"));
        profile.push_str("(allow file-read-metadata)\n");
        profile.push_str(&format!("(allow file-read* (subpath \"{proj_s}\"))\n"));
        if let Some(sd) = socket_dir {
            let sd_s = sb_escape(&sd.display().to_string());
            profile.push_str(&format!(
                "(allow file-read* file-write* (subpath \"{sd_s}\"))\n\
                 (allow network-bind network-inbound network-outbound (local unix-socket (subpath \"{sd_s}\")))\n"
            ));
        }
        let mut cmd = Command::new("sandbox-exec");
        cmd.arg("-p").arg(profile).arg(bin);
        Ok(cmd)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (bin, project, socket_dir);
        anyhow::bail!("unsupported OS for jailed_worker_command")
    }
}
