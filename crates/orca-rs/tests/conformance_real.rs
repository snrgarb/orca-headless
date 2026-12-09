//! Conformance tests against the **real** `orca-rs serve` binary.
//!
//! These live in the `orca-rs` crate because only an integration test of the
//! crate that owns the binary gets `CARGO_BIN_EXE_orca-rs`. Every runtime starts
//! in the harness's temp `ORCA_USER_DATA_PATH` with a temp socket, and the
//! harness kills it on drop.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use orca_conformance::{Harness, RuntimeFile};
use serde_json::json;

/// Spawn `orca-rs serve` under the harness's isolated data folder.
fn spawn_runtime(harness: &mut Harness) -> Result<()> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_orca-rs"));
    command.arg("serve");
    harness.spawn_runtime(&mut command)?;
    Ok(())
}

fn advertised_capabilities() -> serde_json::Value {
    json!(orca_proto::CAPABILITIES)
}

#[test]
fn real_runtime_status_get_matches_the_discovery_file() -> Result<()> {
    let mut harness = Harness::new()?;
    spawn_runtime(&mut harness)?;
    let runtime_file = harness.runtime_file()?;

    // Raw status.get: independent of the CLI being installed.
    let frame = json!({
        "id": "real-status",
        "authToken": runtime_file.auth_token,
        "method": "status.get",
    });
    let (reply, _closed) = harness.raw_request(&frame)?;
    assert_eq!(reply["ok"], true, "reply: {reply}");
    assert_eq!(
        reply["result"]["runtimeId"].as_str(),
        Some(runtime_file.runtime_id.as_str())
    );
    assert_eq!(reply["result"]["graphStatus"], "ready");
    assert_eq!(reply["result"]["runtimeProtocolVersion"], 3);
    assert_eq!(reply["result"]["minCompatibleRuntimeClientVersion"], 2);
    assert_eq!(reply["result"]["appVersion"], "1.4.279");
    assert_eq!(
        reply["result"]["capabilities"],
        advertised_capabilities(),
        "the runtime must advertise only what it implements"
    );
    assert_eq!(
        reply["_meta"]["runtimeId"],
        runtime_file.runtime_id.as_str()
    );

    if !harness.cli_available() {
        eprintln!(
            "skipping the `orca status --json` half of TC-01: {}",
            harness.cli().unavailable_reason()
        );
        return Ok(());
    }

    let output = harness.run_cli(&["status".into(), "--json".into()])?;
    assert_eq!(
        output.exit_code(),
        Some(0),
        "orca status --json failed; stderr: {}",
        output.stderr
    );

    let envelope = output.json()?;
    assert_eq!(envelope["ok"], true);
    let runtime = &envelope["result"]["runtime"];
    assert_eq!(
        runtime["runtimeId"].as_str(),
        Some(runtime_file.runtime_id.as_str()),
        "runtimeId must match orca-runtime.json"
    );
    assert_eq!(runtime["state"], "ready");
    assert_eq!(envelope["result"]["graph"]["state"], "ready");
    assert_eq!(
        runtime["capabilities"],
        advertised_capabilities(),
        "the CLI must report exactly what the runtime advertised"
    );
    Ok(())
}

#[test]
fn real_runtime_refuses_bad_tokens_and_closes_the_connection() -> Result<()> {
    let mut harness = Harness::new()?;
    spawn_runtime(&mut harness)?;
    let runtime_file = harness.runtime_file()?;

    let wrong = json!({
        "id": "tc02-wrong-token",
        "authToken": "definitely-not-the-token",
        "method": "status.get",
    });
    let (reply, closed) = harness.raw_request(&wrong)?;
    assert_eq!(reply["ok"], false, "reply: {reply}");
    assert_eq!(reply["id"], "tc02-wrong-token");
    assert_eq!(reply["error"]["code"], "unauthorized", "reply: {reply}");
    assert_eq!(reply["error"]["message"], "Invalid auth token");
    assert_eq!(
        reply["_meta"]["runtimeId"].as_str(),
        Some(runtime_file.runtime_id.as_str())
    );
    assert!(closed, "the runtime must close after refusing credentials");

    let missing = json!({
        "id": "tc02-missing-token",
        "authToken": "",
        "method": "status.get",
    });
    let (reply, closed) = harness.raw_request(&missing)?;
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["code"], "unauthorized");
    assert_eq!(reply["error"]["message"], "Missing auth token");
    assert!(closed, "the runtime must close the connection");

    let good = json!({
        "id": "tc02-good-token",
        "authToken": runtime_file.auth_token,
        "method": "status.get",
    });
    let (reply, _closed) = harness.raw_request(&good)?;
    assert_eq!(reply["ok"], true, "reply: {reply}");
    Ok(())
}

#[test]
fn real_runtime_answers_unimplemented_methods_with_method_not_found() -> Result<()> {
    let mut harness = Harness::new()?;
    spawn_runtime(&mut harness)?;
    let runtime_file = harness.runtime_file()?;

    let frame = json!({
        "id": "real-unsupported",
        "authToken": runtime_file.auth_token,
        "method": "computer.getAppState",
        "params": {"app": "x"},
    });
    let (reply, _closed) = harness.raw_request(&frame)?;
    assert_eq!(reply["ok"], false, "reply: {reply}");
    assert_eq!(reply["error"]["code"], "method_not_found");
    assert!(reply["error"]["message"]
        .as_str()
        .is_some_and(|message| message.contains("not supported by orca-rs")));

    if !harness.cli_available() {
        eprintln!(
            "skipping the CLI half of TC-13: {}",
            harness.cli().unavailable_reason()
        );
        return Ok(());
    }

    let output = harness.run_cli(&[
        "computer".into(),
        "get-app-state".into(),
        "--app".into(),
        "x".into(),
        "--json".into(),
    ])?;
    assert_eq!(
        output.exit_code(),
        Some(1),
        "not-supported must exit 1, not panic. stdout: {} stderr: {}",
        output.stdout,
        output.stderr
    );
    let envelope = output.json()?;
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["error"]["code"], "method_not_found");
    assert!(
        output.stderr.is_empty() || !output.stderr.contains("panicked"),
        "the CLI must not crash"
    );
    Ok(())
}

#[test]
fn sigterm_removes_the_discovery_file_and_the_socket() -> Result<()> {
    let dir = tempfile::tempdir()?;
    std::fs::create_dir_all(dir.path().join("xdg/run"))?;

    let child = Command::new(env!("CARGO_BIN_EXE_orca-rs"))
        .arg("serve")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir.path())
        .env("ORCA_USER_DATA_PATH", dir.path())
        .env("XDG_CONFIG_HOME", dir.path().join("xdg"))
        .env("XDG_RUNTIME_DIR", dir.path().join("xdg/run"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("spawn orca-rs serve")?;
    let mut child = ChildGuard(child);

    let runtime_file = wait_for_runtime(dir.path())?;
    let socket = runtime_file
        .unix_endpoint()
        .context("runtime file has no unix endpoint")?
        .to_owned();
    assert_eq!(
        std::fs::metadata(&socket)?.permissions().mode() & 0o777,
        0o600,
        "the unix socket must be private"
    );
    assert_eq!(
        std::fs::metadata(dir.path())?.permissions().mode() & 0o777,
        0o700,
        "the data directory must be private"
    );

    kill(Pid::from_raw(child.0.id() as i32), Signal::SIGTERM).context("send SIGTERM")?;
    let status = wait_for_exit(&mut child.0, Duration::from_secs(10))?;
    assert_eq!(status.code(), Some(0), "clean shutdown exits 0");
    assert!(
        !RuntimeFile::path(dir.path()).exists(),
        "orca-runtime.json must be removed on SIGTERM"
    );
    assert!(
        !Path::new(&socket).exists(),
        "the unix socket must be removed on SIGTERM"
    );
    Ok(())
}

/// Spawn `orca-rs serve` with an isolated environment pointed at `dir`.
fn spawn_isolated_serve(dir: &Path) -> Result<Child> {
    Command::new(env!("CARGO_BIN_EXE_orca-rs"))
        .arg("serve")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir)
        .env("ORCA_USER_DATA_PATH", dir)
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .env("XDG_RUNTIME_DIR", dir.join("xdg/run"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawn orca-rs serve")
}

/// Read a finished child's captured stderr.
fn read_stderr(child: &mut Child) -> Option<String> {
    use std::io::Read;
    let mut stderr = child.stderr.take()?;
    let mut text = String::new();
    stderr.read_to_string(&mut text).ok()?;
    Some(text)
}

/// Two runtimes starting together on one data dir: the lock lets exactly one
/// serve and the other exits non-zero with a clear error.
#[test]
fn two_runtimes_starting_together_only_one_serves() -> Result<()> {
    let harness = Harness::new()?;
    let dir = harness.data_dir().to_path_buf();

    // Spawn both before either can finish startup.
    let mut first = ChildGuard(spawn_isolated_serve(&dir)?);
    let mut second = ChildGuard(spawn_isolated_serve(&dir)?);

    // The winner publishes the runtime file and accepts on its socket.
    let runtime_file = wait_for_runtime(&dir)?;

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut loser_status: Option<ExitStatus> = None;
    let mut loser_is_first = false;
    while Instant::now() < deadline {
        if let Some(status) = first.0.try_wait()? {
            loser_status = Some(status);
            loser_is_first = true;
            break;
        }
        if let Some(status) = second.0.try_wait()? {
            loser_status = Some(status);
            loser_is_first = false;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let status = loser_status.context("neither runtime exited; both took the lock")?;
    assert!(!status.success(), "the losing runtime must exit non-zero");

    let (survivor, loser) = if loser_is_first {
        (&mut second, &mut first)
    } else {
        (&mut first, &mut second)
    };
    assert!(
        survivor.0.try_wait()?.is_none(),
        "exactly one runtime must keep serving"
    );
    let stderr = read_stderr(&mut loser.0).unwrap_or_default();
    assert!(
        stderr.contains("already running"),
        "unexpected loser stderr: {stderr}"
    );

    // The survivor really serves: raw status.get and, when installed, the
    // stock `orca status --json` through the harness.
    let frame = json!({
        "id": "race-status",
        "authToken": runtime_file.auth_token,
        "method": "status.get",
    });
    let (reply, _closed) = harness.raw_request(&frame)?;
    assert_eq!(reply["ok"], true, "reply: {reply}");

    if harness.cli_available() {
        let output = harness.run_cli(&["status".into(), "--json".into()])?;
        assert_eq!(
            output.exit_code(),
            Some(0),
            "orca status --json failed; stderr: {}",
            output.stderr
        );
    }
    Ok(())
}

/// Kill the child if an assertion bails out early.
struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for_runtime(data_dir: &Path) -> Result<RuntimeFile> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(file) = RuntimeFile::read(data_dir) {
            if let Some(endpoint) = file.unix_endpoint() {
                if std::os::unix::net::UnixStream::connect(endpoint).is_ok() {
                    return Ok(file);
                }
            }
        }
        if Instant::now() > deadline {
            bail!(
                "runtime did not publish {} within 20s",
                RuntimeFile::path(data_dir).display()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_exit(child: &mut Child, timeout: Duration) -> Result<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("orca-rs did not exit within {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
