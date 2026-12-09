//! Launching the daemon process.
//!
//! The default launch is a plain detached process: `setsid` so it is not in the
//! runtime's session or process group, its standard streams redirected to a log
//! file, and no wait — so a runtime restart or crash cannot take it down. When
//! `systemd_scope` is set the daemon is launched through
//! `systemd-run --user --scope` instead, which survives a `KillMode` restart of
//! the runtime's unit. That path is off by default and not used by tests.

use std::fs::{self, OpenOptions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};

use crate::{DEFAULT_SCROLLBACK_BYTES, LOG_FILE};

/// How a spawned daemon should be launched.
#[derive(Debug, Clone, Default)]
pub struct SpawnOptions {
    /// Launch through `systemd-run --user --scope` instead of a plain child.
    pub systemd_scope: bool,
    /// Pass an explicit default scrollback to the daemon.
    pub scrollback_bytes: Option<usize>,
    /// Log file; defaults to `orca-ptyd.log` in the data directory.
    pub log: Option<PathBuf>,
}

/// Spawn a detached daemon for `data_dir` and return its pid.
pub fn spawn_daemon(data_dir: &Path, options: &SpawnOptions) -> Result<u32> {
    fs::create_dir_all(data_dir).with_context(|| format!("create {}", data_dir.display()))?;
    fs::set_permissions(data_dir, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("restrict {}", data_dir.display()))?;
    let binary = daemon_binary()?;
    let log_path = options
        .log
        .clone()
        .unwrap_or_else(|| data_dir.join(LOG_FILE));
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&log_path)
        .with_context(|| format!("open daemon log {}", log_path.display()))?;
    let stderr = log.try_clone().context("duplicate daemon log handle")?;

    let scrollback = options.scrollback_bytes.unwrap_or(DEFAULT_SCROLLBACK_BYTES);
    let daemon_args = [
        "--data-dir".to_string(),
        data_dir.display().to_string(),
        "--scrollback".to_string(),
        scrollback.to_string(),
    ];

    let mut command = launch_command(&binary, &daemon_args, options.systemd_scope);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(stderr));
    strip_orca_environment(&mut command, std::env::vars_os());
    let mut child = command
        .spawn()
        .with_context(|| format!("spawn {} for {}", binary.display(), data_dir.display()))?;
    let pid = child.id();
    // The daemon may already have detached from this process (`setsid`), but
    // the launcher is still its parent: reap it in the background so a runtime
    // that lives for days never accumulates a zombie. When the runtime exits
    // first, the thread dies with it and the daemon is reparented.
    let reaper = std::thread::Builder::new()
        .name("orca-ptyd-reaper".to_string())
        .spawn(move || {
            let _ = child.wait();
        });
    if let Err(error) = reaper {
        tracing::warn!(%error, "could not start the orca-ptyd reaper thread");
    }
    Ok(pid)
}

/// Build the command that launches the daemon.
///
/// Split out from [`spawn_daemon`] so the `systemd-run` path can be asserted
/// without starting a process (the test suite must never create a real scope).
fn launch_command(binary: &Path, daemon_args: &[String], systemd_scope: bool) -> Command {
    if systemd_scope {
        let mut command = Command::new("systemd-run");
        command.args([
            "--user",
            "--scope",
            "--quiet",
            "--collect",
            "--",
            &binary.display().to_string(),
        ]);
        command.args(daemon_args);
        return command;
    }
    let mut command = Command::new(binary);
    command.args(daemon_args);
    // Detach from the runtime's session and process group.
    unsafe {
        command.pre_exec(|| {
            let _ = nix::unistd::setsid();
            Ok(())
        });
    }
    command
}

/// `ORCA_*` variables the daemon itself reads. It gets its data directory and
/// scrollback as arguments and reads no others, so this list is empty: the
/// daemon's environment is fixed at its first spawn and it outlives every
/// runtime, so it must never carry the coordinator's tokens or paths.
const DAEMON_ENV_ALLOWED: &[&str] = &[];

/// Drop every `ORCA_*` the daemon does not explicitly need from its environment.
fn strip_orca_environment(
    command: &mut Command,
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) {
    for (key, _) in vars {
        if let Some(key) = key.to_str() {
            if key.starts_with("ORCA_") && !DAEMON_ENV_ALLOWED.contains(&key) {
                command.env_remove(key);
            }
        }
    }
}

/// Resolve the daemon binary: `ORCA_PTYD_BIN`, a sibling of the current
/// executable, or `orca-ptyd` on `PATH`.
pub fn daemon_binary() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("ORCA_PTYD_BIN") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
        bail!("ORCA_PTYD_BIN={} is not a file", path.display());
    }
    if let Ok(executable) = std::env::current_exe() {
        // The daemon normally sits next to the runtime. Cargo may place test
        // binaries a few directories down (`target/debug/build/.../out`), so
        // walk up the ancestors as well.
        for directory in executable.ancestors().skip(1).take(6) {
            let candidate = directory.join("orca-ptyd");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&path) {
            let candidate = directory.join("orca-ptyd");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    bail!("cannot find orca-ptyd; set ORCA_PTYD_BIN or put it on PATH")
}

#[cfg(test)]
mod tests {
    use super::{launch_command, strip_orca_environment};
    use std::ffi::{OsStr, OsString};
    use std::path::Path;
    use std::process::Command;

    fn os(text: &str) -> OsString {
        OsString::from(text)
    }

    #[test]
    fn the_default_launch_is_the_daemon_binary() {
        let args = vec!["--data-dir".to_string(), "/tmp/d".to_string()];
        let command = launch_command(Path::new("/opt/orca-rs/bin/orca-ptyd"), &args, false);
        assert_eq!(
            command.get_program(),
            OsStr::new("/opt/orca-rs/bin/orca-ptyd")
        );
        let argv: Vec<_> = command.get_args().map(OsStr::to_owned).collect();
        assert_eq!(argv, [OsStr::new("--data-dir"), OsStr::new("/tmp/d")]);
    }

    #[test]
    fn the_scope_launch_goes_through_systemd_run() {
        let args = vec!["--data-dir".to_string(), "/tmp/d".to_string()];
        let command = launch_command(Path::new("/opt/bin/orca-ptyd"), &args, true);
        assert_eq!(command.get_program(), OsStr::new("systemd-run"));
        let argv: Vec<_> = command.get_args().map(OsStr::to_owned).collect();
        assert_eq!(
            argv,
            [
                OsStr::new("--user"),
                OsStr::new("--scope"),
                OsStr::new("--quiet"),
                OsStr::new("--collect"),
                OsStr::new("--"),
                OsStr::new("/opt/bin/orca-ptyd"),
                OsStr::new("--data-dir"),
                OsStr::new("/tmp/d"),
            ]
        );
    }

    #[test]
    fn the_daemon_environment_drops_every_orca_variable() {
        let mut command = Command::new("/bin/true");
        strip_orca_environment(
            &mut command,
            [
                (os("ORCA_AGENT_HOOK_TOKEN"), os("secret")),
                (os("ORCA_USER_DATA"), os("/home/user/.config/orca")),
                (os("ORCA_PTYD_BIN"), os("/tmp/orca-ptyd")),
                (os("PATH"), os("/usr/bin:/bin")),
            ],
        );
        let mut removed = command
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        removed.sort();
        assert_eq!(
            removed,
            vec!["ORCA_AGENT_HOOK_TOKEN", "ORCA_PTYD_BIN", "ORCA_USER_DATA"]
        );
        assert!(!command
            .get_envs()
            .any(|(key, _)| key.to_string_lossy() == "PATH"));
    }
}
