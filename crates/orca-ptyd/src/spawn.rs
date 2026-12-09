//! Launching the daemon process.
//!
//! The default launch is a plain detached process: `setsid` so it is not in the
//! runtime's session or process group, its standard streams redirected to a log
//! file, and no wait — so a runtime restart or crash cannot take it down. When
//! `systemd_scope` is set the daemon is launched through
//! `systemd-run --user --scope` instead, which survives a `KillMode` restart of
//! the runtime's unit. That path is off by default. When the launcher cannot
//! start, or exits before the daemon answers, the plain spawn is used instead
//! and the reason is logged. Tests exercise the fallback with a fake launcher
//! and never create a real scope.

use std::fs::{self, OpenOptions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};

use crate::{DEFAULT_SCROLLBACK_BYTES, LOG_FILE};

/// The scope launcher. Spelled out once so the error messages name it.
const SYSTEMD_RUN: &str = "systemd-run";

/// How long to watch a freshly spawned scope launcher for an early exit.
///
/// `systemd-run --scope` registers the scope and then execs the daemon in the
/// same process, so it does not exit while the daemon runs. An exit inside this
/// window means the scope never started (no user bus, no systemd, a bad
/// argument), which is a launcher failure, not a slow daemon.
const SCOPE_START_GRACE: Duration = Duration::from_millis(400);

/// How often to look for that early exit.
const SCOPE_POLL: Duration = Duration::from_millis(10);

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
///
/// With [`SpawnOptions::systemd_scope`] the daemon is launched through
/// `systemd-run --user --scope`. If that launcher cannot start, or exits before
/// the daemon answers (no user bus, no systemd, a bad argument), this logs a
/// warning naming `systemd-run` and falls back to the plain detached spawn
/// instead of leaving the caller to time out.
pub fn spawn_daemon(data_dir: &Path, options: &SpawnOptions) -> Result<u32> {
    fs::create_dir_all(data_dir).with_context(|| format!("create {}", data_dir.display()))?;
    fs::set_permissions(data_dir, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("restrict {}", data_dir.display()))?;
    let binary = daemon_binary()?;
    let log_path = options
        .log
        .clone()
        .unwrap_or_else(|| data_dir.join(LOG_FILE));
    let scrollback = options.scrollback_bytes.unwrap_or(DEFAULT_SCROLLBACK_BYTES);
    let daemon_args = [
        "--data-dir".to_string(),
        data_dir.display().to_string(),
        "--scrollback".to_string(),
        scrollback.to_string(),
    ];
    spawn_detached(
        &binary,
        Path::new(SYSTEMD_RUN),
        &daemon_args,
        &log_path,
        options.systemd_scope,
    )
    .with_context(|| format!("spawn {} for {}", binary.display(), data_dir.display()))
}

/// Launch the daemon, falling back to the plain spawn when the scope fails.
///
/// Split out, with the launcher path as a parameter, so a test can use a fake
/// or missing `systemd-run` and never touch the user's systemd.
fn spawn_detached(
    binary: &Path,
    systemd_run: &Path,
    daemon_args: &[String],
    log_path: &Path,
    systemd_scope: bool,
) -> Result<u32> {
    if systemd_scope {
        match spawn_once(binary, systemd_run, daemon_args, log_path, true) {
            Ok(pid) => return Ok(pid),
            Err(scope_error) => {
                tracing::warn!(
                    %scope_error,
                    "could not launch orca-ptyd through `systemd-run --user --scope`; \
                     falling back to a plain detached spawn"
                );
                return spawn_once(binary, systemd_run, daemon_args, log_path, false).context(
                    format!(
                        "after `{} --user --scope` failed too",
                        systemd_run.display()
                    ),
                );
            }
        }
    }
    spawn_once(binary, systemd_run, daemon_args, log_path, false)
}

/// One launch attempt: build the command, spawn it, and keep a reaper.
fn spawn_once(
    binary: &Path,
    systemd_run: &Path,
    daemon_args: &[String],
    log_path: &Path,
    systemd_scope: bool,
) -> Result<u32> {
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(log_path)
        .with_context(|| format!("open daemon log {}", log_path.display()))?;
    let stderr = log.try_clone().context("duplicate daemon log handle")?;
    let mut command = launch_command(binary, systemd_run, daemon_args, systemd_scope);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(stderr));
    strip_orca_environment(&mut command, std::env::vars_os());
    let mut child = command.spawn().map_err(|error| {
        if systemd_scope {
            anyhow!(
                "could not run `{} --user --scope`: {error}",
                systemd_run.display()
            )
        } else {
            anyhow!("could not run {}: {error}", binary.display())
        }
    })?;
    let pid = child.id();
    if systemd_scope {
        wait_for_scope_start(&mut child, systemd_run)?;
    }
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

/// Fail fast when the scope launcher exited before the daemon could answer.
///
/// A launcher that dies here leaves nothing to wait for: without this check the
/// caller would poll its full spawn timeout and then blame the daemon.
fn wait_for_scope_start(child: &mut Child, systemd_run: &Path) -> Result<()> {
    let deadline = Instant::now() + SCOPE_START_GRACE;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => bail!(
                "`{} --user --scope` exited with {status} before orca-ptyd answered",
                systemd_run.display()
            ),
            Ok(None) => {}
            Err(error) => bail!(
                "could not observe `{} --user --scope`: {error}",
                systemd_run.display()
            ),
        }
        if Instant::now() >= deadline {
            return Ok(());
        }
        std::thread::sleep(SCOPE_POLL);
    }
}

/// Build the command that launches the daemon.
///
/// Split out from [`spawn_daemon`] so the scope and fallback paths can be
/// asserted without starting a process (the test suite must never create a real
/// scope or touch the user's systemd).
fn launch_command(
    binary: &Path,
    systemd_run: &Path,
    daemon_args: &[String],
    systemd_scope: bool,
) -> Command {
    if systemd_scope {
        let mut command = Command::new(systemd_run);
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
    use super::{launch_command, spawn_detached, strip_orca_environment};
    use std::ffi::{OsStr, OsString};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::{Duration, Instant};

    fn os(text: &str) -> OsString {
        OsString::from(text)
    }

    /// A short-lived stand-in for the daemon: `/bin/sleep` with a long timeout.
    /// It has no children, so killing it leaves nothing behind.
    fn fake_daemon_args() -> Vec<String> {
        vec!["60".to_string()]
    }

    fn fake_launcher(directory: &Path, body: &str) -> anyhow::Result<PathBuf> {
        let path = directory.join("fake-systemd-run");
        std::fs::write(&path, body)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        Ok(path)
    }

    fn kill(pid: u32) {
        let _ = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    }

    #[test]
    fn the_default_launch_is_the_daemon_binary() {
        let args = vec!["--data-dir".to_string(), "/tmp/d".to_string()];
        let command = launch_command(
            Path::new("/opt/orca-rs/bin/orca-ptyd"),
            Path::new("systemd-run"),
            &args,
            false,
        );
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
        let command = launch_command(
            Path::new("/opt/bin/orca-ptyd"),
            Path::new("systemd-run"),
            &args,
            true,
        );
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

    #[test]
    fn a_missing_scope_launcher_falls_back_to_a_plain_spawn() -> anyhow::Result<()> {
        let temp = tempfile::Builder::new()
            .prefix("orca-ptyd-scope-")
            .tempdir()?;
        let log = temp.path().join("daemon.log");
        let missing = temp.path().join("no-such-systemd-run");
        let pid = spawn_detached(
            Path::new("sleep"),
            &missing,
            &fake_daemon_args(),
            &log,
            true,
        )?;
        assert!(
            unsafe { libc::kill(pid as libc::pid_t, 0) } == 0,
            "the plain fallback must have started the daemon"
        );
        kill(pid);
        Ok(())
    }

    #[test]
    fn a_scope_launcher_that_exits_falls_back_without_waiting() -> anyhow::Result<()> {
        let temp = tempfile::Builder::new()
            .prefix("orca-ptyd-scope-")
            .tempdir()?;
        let log = temp.path().join("daemon.log");
        // The launcher records its own pid only after writing the error to the
        // daemon log, so when that file exists the log line is already visible.
        // Waiting on it is a condition, not a sleep that races the write.
        let finished = temp.path().join("launcher-finished");
        let launcher = fake_launcher(
            temp.path(),
            &format!(
                "#!/bin/sh\necho 'Failed to connect to bus' >&2\nprintf '%s' $$ > '{}'\nexit 1\n",
                finished.display()
            ),
        )?;
        let started = Instant::now();
        let pid = spawn_detached(
            Path::new("sleep"),
            &launcher,
            &fake_daemon_args(),
            &log,
            true,
        )?;
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(3),
            "a launcher that exits must not be waited on for the spawn timeout: {elapsed:?}"
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while !finished.exists() {
            assert!(
                Instant::now() < deadline,
                "the fake launcher never ran; the scope grace expired first"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let launcher_pid = std::fs::read_to_string(&finished)?.trim().to_owned();
        assert_ne!(
            pid.to_string(),
            launcher_pid,
            "spawn_detached returned the launcher, not the plain fallback"
        );
        assert!(
            unsafe { libc::kill(pid as libc::pid_t, 0) } == 0,
            "the plain fallback must have started the daemon"
        );
        kill(pid);
        // The launcher's own stderr writes to the same log before it records
        // `finished`; the condition above is what makes the read deterministic.
        let logged = std::fs::read_to_string(&log)?;
        assert!(
            logged.contains("Failed to connect to bus"),
            "the launcher's own error stays in the daemon log: {logged}"
        );
        Ok(())
    }

    #[test]
    fn a_failed_scope_and_plain_spawn_name_systemd_run() -> anyhow::Result<()> {
        let temp = tempfile::Builder::new()
            .prefix("orca-ptyd-scope-")
            .tempdir()?;
        let log = temp.path().join("daemon.log");
        let launcher = fake_launcher(temp.path(), "#!/bin/sh\nexit 1\n")?;
        let missing_daemon = temp.path().join("no-such-orca-ptyd");
        let error = spawn_detached(&missing_daemon, &launcher, &fake_daemon_args(), &log, true)
            .expect_err("every launch attempt fails");
        let message = format!("{error:#}");
        assert!(
            message.contains("systemd-run"),
            "the error names the launcher: {message}"
        );
        assert!(
            message.contains("no-such-orca-ptyd"),
            "the error names the daemon binary: {message}"
        );
        Ok(())
    }
}
