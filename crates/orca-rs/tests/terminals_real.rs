//! Terminal-family tests against the real `orca-rs serve` and `orca-ptyd`.
//!
//! Every case runs in the harness's isolated `ORCA_USER_DATA_PATH` with its own
//! socket and a `ptyd` guard that kills the daemon even when a test panics. No
//! test touches `~/.config/orca`, the real sockets, or the user's systemd units.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use orca_conformance::Harness;
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// Runtime and daemon lifecycle
// ---------------------------------------------------------------------------

/// Spawn `orca-rs serve`, optionally with a config file and a known `orca-ptyd`.
fn spawn_runtime(harness: &mut Harness, config: Option<&Path>) -> Result<()> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_orca-rs"));
    command.arg("serve");
    if let Some(config) = config {
        command.arg("--config").arg(config);
    }
    let ptyd = Path::new(env!("CARGO_BIN_EXE_orca-rs")).with_file_name("orca-ptyd");
    let env = if ptyd.is_file() {
        vec![("ORCA_PTYD_BIN".to_string(), ptyd.display().to_string())]
    } else {
        Vec::new()
    };
    harness.spawn_runtime_with_env(&mut command, &env)?;
    Ok(())
}

/// Kill the harness's terminal daemon on drop, including after a panic.
struct PtydGuard {
    data_dir: PathBuf,
}

impl PtydGuard {
    fn new(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_path_buf(),
        }
    }
}

impl Drop for PtydGuard {
    fn drop(&mut self) {
        for pid in ptyd_pids(&self.data_dir) {
            let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
        }
    }
}

/// The pids whose command line runs `orca-ptyd` for this data directory.
fn ptyd_pids(data_dir: &Path) -> Vec<i32> {
    let needle = data_dir.display().to_string();
    let mut pids = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return pids;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        let Ok(raw) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let args: Vec<&[u8]> = raw.split(|byte| *byte == 0).collect();
        let is_ptyd = args
            .first()
            .is_some_and(|arg| String::from_utf8_lossy(arg).ends_with("orca-ptyd"));
        let for_us = args
            .iter()
            .any(|arg| String::from_utf8_lossy(arg) == needle);
        if is_ptyd && for_us {
            pids.push(pid);
        }
    }
    pids
}

// ---------------------------------------------------------------------------
// CLI helpers
// ---------------------------------------------------------------------------

fn init_repo(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)?;
    let git = |args: &[&str]| -> Result<()> {
        let output = Command::new("git")
            .args(args)
            .current_dir(path)
            .env("GIT_AUTHOR_NAME", "orca-rs tests")
            .env("GIT_AUTHOR_EMAIL", "tests@example.com")
            .env("GIT_COMMITTER_NAME", "orca-rs tests")
            .env("GIT_COMMITTER_EMAIL", "tests@example.com")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .with_context(|| format!("run git {args:?}"))?;
        if !output.status.success() {
            bail!(
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    };
    git(&["init", "-b", "main"])?;
    git(&["commit", "--allow-empty", "-m", "init"])
}

struct Fixture {
    worktree_id: String,
    path: PathBuf,
}

/// One repo and one worktree to create terminals in.
fn fixture(harness: &Harness) -> Result<Fixture> {
    let repo_path = harness.data_dir().join("terminal-project");
    let repo_text = repo_path.display().to_string();
    init_repo(&repo_path)?;
    orca(harness, &["repo", "add", "--path", &repo_text, "--json"])?;
    let created = orca(
        harness,
        &[
            "worktree",
            "create",
            "--repo",
            "name:terminal-project",
            "--name",
            "terminals",
            "--json",
        ],
    )?;
    Ok(Fixture {
        worktree_id: string_at(&created, "/worktree/id")?.to_owned(),
        path: PathBuf::from(string_at(&created, "/worktree/path")?),
    })
}

/// Run a CLI command that must succeed and return its `result`.
fn orca(harness: &Harness, args: &[&str]) -> Result<Value> {
    orca_in(harness, harness.cwd(), args)
}

fn orca_in(harness: &Harness, cwd: &Path, args: &[&str]) -> Result<Value> {
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let output = harness.run_cli_in(cwd, &args)?;
    let envelope = output.json().unwrap_or_else(|error| {
        panic!(
            "orca {args:?} printed no JSON envelope ({error}); stdout: {} stderr: {}",
            output.stdout, output.stderr
        )
    });
    if envelope["ok"] != true {
        bail!(
            "orca {args:?} failed: {} (stderr: {})",
            envelope["error"],
            output.stderr.trim()
        );
    }
    Ok(envelope["result"].clone())
}

/// Run a CLI command that must fail and return its error object.
fn orca_error(harness: &Harness, args: &[&str]) -> Result<Value> {
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let output = harness.run_cli(&args)?;
    let envelope = output.json()?;
    if envelope["ok"] != false {
        bail!("orca {args:?} unexpectedly succeeded: {envelope}");
    }
    Ok(envelope["error"].clone())
}

fn string_at<'a>(value: &'a Value, pointer: &str) -> Result<&'a str> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .with_context(|| format!("{pointer} is not a string in {value}"))
}

fn worktree_arg(fixture: &Fixture) -> String {
    format!("id:{}", fixture.worktree_id)
}

fn create_terminal(harness: &Harness, fixture: &Fixture, extra: &[&str]) -> Result<String> {
    let worktree = worktree_arg(fixture);
    let mut args = vec![
        "terminal".to_string(),
        "create".to_string(),
        "--worktree".to_string(),
        worktree,
        "--json".to_string(),
    ];
    args.extend(extra.iter().map(|arg| (*arg).to_owned()));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let created = orca_in(harness, &fixture.path, &args)?;
    Ok(string_at(&created, "/terminal/handle")?.to_owned())
}

fn send(harness: &Harness, handle: &str, text: &str, enter: bool) -> Result<Value> {
    let mut args = vec![
        "terminal",
        "send",
        "--terminal",
        handle,
        "--text",
        text,
        "--json",
    ];
    if enter {
        args.push("--enter");
    }
    orca(harness, &args)
}

/// Read until `needle` appears, then return the read result.
fn read_until(
    harness: &Harness,
    handle: &str,
    cursor: Option<u64>,
    needle: &str,
    timeout: Duration,
) -> Result<Value> {
    let deadline = Instant::now() + timeout;
    let cursor_text = cursor.map(|cursor| cursor.to_string());
    loop {
        let mut args = vec![
            "terminal".to_string(),
            "read".to_string(),
            "--terminal".to_string(),
            handle.to_owned(),
            "--json".to_string(),
        ];
        if let Some(cursor) = &cursor_text {
            args.push("--cursor".to_string());
            args.push(cursor.clone());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let last = orca(harness, &args)?;
        if last["output"].as_str().unwrap_or_default().contains(needle) {
            return Ok(last);
        }
        if Instant::now() > deadline {
            bail!("terminal {handle} never printed {needle:?}; last read: {last}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn terminal_rows(list: &Value) -> Vec<&Value> {
    list["terminals"]
        .as_array()
        .map(|rows| rows.iter().collect())
        .unwrap_or_default()
}

fn row_for<'a>(list: &'a Value, handle: &str) -> Option<&'a Value> {
    terminal_rows(list)
        .into_iter()
        .find(|row| row["handle"].as_str() == Some(handle))
}

// ---------------------------------------------------------------------------
// Raw RPC (the keepalive assertion needs the lines the CLI hides)
// ---------------------------------------------------------------------------

fn frame(harness: &Harness, method: &str, params: Option<&Value>) -> Result<Value> {
    let runtime = harness.runtime_file()?;
    let mut frame = json!({
        "id": format!("raw-{method}"),
        "authToken": runtime.auth_token,
        "method": method,
    });
    if let Some(params) = params {
        frame["params"] = params.clone();
    }
    Ok(frame)
}

fn raw(harness: &Harness, method: &str, params: Option<&Value>) -> Result<Value> {
    let (reply, _) = raw_with_keepalives(harness, method, params, Duration::from_secs(40))?;
    if reply["ok"] != true {
        bail!("{method} failed: {}", reply["error"]);
    }
    Ok(reply["result"].clone())
}

fn raw_error(harness: &Harness, method: &str, params: Option<&Value>) -> Result<Value> {
    let (reply, _) = raw_with_keepalives(harness, method, params, Duration::from_secs(10))?;
    if reply["ok"] != false {
        bail!("{method} unexpectedly succeeded: {reply}");
    }
    Ok(reply["error"].clone())
}

/// Exchange one raw frame, skipping (and counting) `{"_keepalive":true}` lines.
fn raw_with_keepalives(
    harness: &Harness,
    method: &str,
    params: Option<&Value>,
    timeout: Duration,
) -> Result<(Value, u32)> {
    let frame = frame(harness, method, params)?;
    let runtime = harness.runtime_file()?;
    let endpoint = runtime
        .unix_endpoint()
        .context("runtime file has no unix transport")?
        .to_owned();
    let mut stream = UnixStream::connect(&endpoint).context("connect to runtime socket")?;
    stream.set_read_timeout(Some(timeout))?;
    stream.write_all(frame.to_string().as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut keepalives = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).context("read runtime reply")? == 0 {
            bail!("runtime closed the connection without a reply");
        }
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(text).context("parse runtime reply")?;
        if value.get("_keepalive").is_some() {
            keepalives += 1;
            continue;
        }
        return Ok((value, keepalives));
    }
}

// ---------------------------------------------------------------------------
// TC-05: create, send, read, cursors, rename, pane title
// ---------------------------------------------------------------------------

#[test]
fn tc05_create_send_and_cursor_reads() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    spawn_runtime(&mut harness, None)?;
    let fixture = fixture(&harness)?;

    let handle = create_terminal(
        &harness,
        &fixture,
        &["--title", "first", "--command", "printf 'alpha\\n'"],
    )?;
    assert!(handle.starts_with("term_"), "handle shape: {handle}");

    let shown = orca(
        &harness,
        &["terminal", "show", "--terminal", &handle, "--json"],
    )?;
    assert_eq!(shown["terminal"]["handle"], handle.as_str());
    assert_eq!(shown["terminal"]["connected"], true);
    assert_eq!(shown["terminal"]["writable"], true);
    assert_eq!(
        shown["terminal"]["worktreePath"],
        fixture.path.display().to_string()
    );

    let first = read_until(&harness, &handle, None, "alpha", Duration::from_secs(10))?;
    let cursor = first["cursor"]
        .as_u64()
        .with_context(|| format!("read returned no cursor: {first}"))?;
    assert!(
        first["terminal"]["latestCursor"].as_str().is_some(),
        "read reports the latest cursor: {first}"
    );

    let sent = send(&harness, &handle, "printf 'beta\\n'", true)?;
    assert_eq!(sent["send"]["accepted"], true);
    assert_eq!(sent["send"]["handle"], handle.as_str());
    // The CLI synthesises an old-host receipt when the capability is absent;
    // the runtime's own reply must not promise one.
    let raw_sent = raw(
        &harness,
        "terminal.send",
        Some(&json!({ "terminal": handle, "text": "", "enter": true })),
    )?;
    assert_eq!(raw_sent["send"]["accepted"], true);
    assert!(
        raw_sent["send"].get("prompt").is_none(),
        "no prompt-delivery capability is advertised, so no receipt is promised: {raw_sent}"
    );

    // A cursor read returns only the bytes produced after it.
    let second = read_until(
        &harness,
        &handle,
        Some(cursor),
        "beta",
        Duration::from_secs(10),
    )?;
    let second_output = second["output"].as_str().unwrap_or_default();
    assert!(
        !second_output.contains("alpha"),
        "a cursor read repeated old output: {second_output:?}"
    );

    let renamed = orca(
        &harness,
        &[
            "terminal",
            "rename",
            "--terminal",
            &handle,
            "--title",
            "renamed",
            "--json",
        ],
    )?;
    assert_eq!(renamed["rename"]["title"], "renamed");
    assert_eq!(renamed["terminal"]["title"], "renamed");

    let titled = orca(
        &harness,
        &[
            "terminal",
            "set-pane-title",
            "--terminal",
            &handle,
            "--title",
            "pane-x",
            "--json",
        ],
    )?;
    assert_eq!(titled["paneTitle"]["title"], "pane-x");
    assert_eq!(titled["terminal"]["paneTitle"], "pane-x");

    let listed = orca(
        &harness,
        &[
            "terminal",
            "list",
            "--worktree",
            &worktree_arg(&fixture),
            "--json",
        ],
    )?;
    let row =
        row_for(&listed, &handle).with_context(|| format!("{handle} missing from {listed}"))?;
    assert_eq!(row["connected"], true);
    assert_eq!(row["title"], "renamed");
    assert_eq!(row["paneTitle"], "pane-x");
    assert_eq!(row["worktreePath"], fixture.path.display().to_string());

    orca(
        &harness,
        &["terminal", "close", "--terminal", &handle, "--json"],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// TC-06: wait for exit and keepalives
// ---------------------------------------------------------------------------

#[test]
fn tc06_wait_for_exit_streams_keepalives() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    // A one-second keepalive makes several frames fit inside a short wait.
    let config = harness.data_dir().join("keepalive.toml");
    std::fs::write(&config, "[server]\nkeepalive_seconds = 1\n")?;
    spawn_runtime(&mut harness, Some(&config))?;
    let fixture = fixture(&harness)?;

    let handle = create_terminal(
        &harness,
        &fixture,
        &["--command", "sleep 3; echo ready; exit"],
    )?;
    let waited = orca(
        &harness,
        &[
            "terminal",
            "wait",
            "--terminal",
            &handle,
            "--for",
            "exit",
            "--timeout-ms",
            "60000",
            "--json",
        ],
    )?;
    assert_eq!(waited["wait"]["satisfied"], true, "wait: {waited}");
    assert_eq!(waited["wait"]["condition"], "exit");
    assert_eq!(waited["wait"]["status"], "exited");
    assert_eq!(waited["wait"]["exitCode"], 0);

    // The same wait over a raw socket proves the runtime emits keepalives
    // instead of holding the connection silent.
    let second = create_terminal(&harness, &fixture, &["--command", "sleep 4; exit"])?;
    let started = Instant::now();
    let (reply, keepalives) = raw_with_keepalives(
        &harness,
        "terminal.wait",
        Some(&json!({ "terminal": second, "for": "exit", "timeoutMs": 30000 })),
        Duration::from_secs(40),
    )?;
    let elapsed = started.elapsed();
    assert_eq!(reply["ok"], true, "wait: {reply}");
    assert_eq!(reply["result"]["wait"]["satisfied"], true);
    assert!(
        keepalives >= 2,
        "expected several keepalives during a {}s wait, saw {keepalives}",
        elapsed.as_secs()
    );
    assert!(
        elapsed >= Duration::from_secs(3),
        "the wait returned before the child exited: {elapsed:?}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// TC-08: the same terminals survive a runtime SIGTERM and SIGKILL
// ---------------------------------------------------------------------------

fn restart_case(signal: Signal) -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    spawn_runtime(&mut harness, None)?;
    let fixture = fixture(&harness)?;

    let mut records = Vec::new();
    for index in 0..3 {
        let handle = create_terminal(
            &harness,
            &fixture,
            &[
                "--title",
                &format!("survivor-{index}"),
                "--command",
                "while true; do echo tick; sleep 1; done",
            ],
        )?;
        let shown = orca(
            &harness,
            &["terminal", "show", "--terminal", &handle, "--json"],
        )?;
        let pid = shown["terminal"]["pid"]
            .as_u64()
            .with_context(|| format!("show returned no pid: {shown}"))?;
        records.push((handle, pid));
    }
    let first = &records[0].0;
    read_until(&harness, first, None, "tick", Duration::from_secs(10))?;

    let ptyd_before = ptyd_pids(harness.data_dir());
    assert_eq!(
        ptyd_before.len(),
        1,
        "expected one terminal daemon before the restart, saw {ptyd_before:?}"
    );
    let runtime_pid = harness.runtime_pid().context("runtime has no pid")?;
    kill(Pid::from_raw(runtime_pid as i32), signal).context("signal the runtime")?;
    harness.wait_runtime();

    assert_eq!(
        ptyd_pids(harness.data_dir()),
        ptyd_before,
        "the terminal daemon must outlive a {signal} runtime"
    );

    spawn_runtime(&mut harness, None)?;
    let listed = orca(&harness, &["terminal", "list", "--json"])?;
    for (handle, pid) in &records {
        let row = row_for(&listed, handle)
            .with_context(|| format!("{handle} did not survive the restart: {listed}"))?;
        assert_eq!(row["connected"], true, "{handle} is still connected");
        let shown = orca(
            &harness,
            &["terminal", "show", "--terminal", handle, "--json"],
        )?;
        assert_eq!(
            shown["terminal"]["pid"].as_u64(),
            Some(*pid),
            "{handle} must be the same child after the restart"
        );
        let read = orca(
            &harness,
            &["terminal", "read", "--terminal", handle, "--json"],
        )?;
        assert!(
            read["output"].as_str().unwrap_or_default().contains("tick"),
            "{handle} kept its scrollback: {read}"
        );
    }
    assert_eq!(
        ptyd_pids(harness.data_dir()),
        ptyd_before,
        "the restarted runtime reattached to the same daemon"
    );

    orca(
        &harness,
        &[
            "terminal",
            "close",
            "--all",
            "--worktree",
            &worktree_arg(&fixture),
            "--json",
        ],
    )?;
    Ok(())
}

#[test]
fn tc08_terminals_survive_runtime_sigterm_and_sigkill() -> Result<()> {
    restart_case(Signal::SIGTERM)?;
    restart_case(Signal::SIGKILL)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// TC-13: split and focus are refused, never faked
// ---------------------------------------------------------------------------

#[test]
fn tc13_split_and_focus_are_method_not_found() -> Result<()> {
    let mut harness = Harness::new()?;
    let _guard = PtydGuard::new(harness.data_dir());
    spawn_runtime(&mut harness, None)?;

    for (method, params) in [
        ("terminal.split", json!({ "terminal": "term_deadbeef" })),
        (
            "terminal.focus",
            json!({ "terminal": "term_deadbeef", "navigation": "host" }),
        ),
    ] {
        let error = raw_error(&harness, method, Some(&params))?;
        assert_eq!(
            error["code"], "method_not_found",
            "{method} must be a clean method_not_found: {error}"
        );
    }

    // The result shapes of split/focus are not promised either.
    let status = raw(&harness, "status.get", None)?;
    let capabilities = status["capabilities"]
        .as_array()
        .context("capabilities is an array")?;
    for absent in [
        "terminal.split-retry.v1",
        "terminal.create-shell-selection.v1",
        "terminal.prompt-delivery.v1",
    ] {
        assert!(
            !capabilities.iter().any(|cap| cap == absent),
            "{absent} is not implemented and must not be advertised: {status}"
        );
    }
    // A malformed request is a clean error, not a panic or a hang.
    let error = raw_error(&harness, "terminal.read", Some(&json!({ "terminal": 7 })))?;
    assert_eq!(error["code"], "invalid_argument");
    raw(&harness, "status.get", None)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Interrupt reaches the foreground child
// ---------------------------------------------------------------------------

#[test]
fn interrupt_reaches_the_foreground_child() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    spawn_runtime(&mut harness, None)?;
    let fixture = fixture(&harness)?;

    let handle = create_terminal(
        &harness,
        &fixture,
        &["--command", "sh -c 'echo started; sleep 30; echo finished'"],
    )?;
    read_until(&harness, &handle, None, "started", Duration::from_secs(10))?;

    let interrupted = orca(
        &harness,
        &[
            "terminal",
            "send",
            "--terminal",
            &handle,
            "--interrupt",
            "--json",
        ],
    )?;
    assert_eq!(interrupted["send"]["accepted"], true);

    // The shell survives and takes another command; the interrupted job does
    // not reach its second echo.
    send(&harness, &handle, "sh -c 'echo alive'", true)?;
    let output = read_until(&harness, &handle, None, "alive", Duration::from_secs(10))?;
    let text = output["output"].as_str().unwrap_or_default();
    // The echoed command line mentions `finished`; only a line of its own
    // proves the job reached its second echo.
    assert!(
        !text.lines().any(|line| line.trim() == "finished"),
        "the interrupted job ran to completion: {text:?}"
    );

    let waited = orca(
        &harness,
        &[
            "terminal",
            "wait",
            "--terminal",
            &handle,
            "--for",
            "exit",
            "--timeout-ms",
            "2000",
            "--json",
        ],
    )?;
    assert_eq!(
        waited["wait"]["satisfied"], false,
        "the shell is still running"
    );

    orca(
        &harness,
        &["terminal", "close", "--terminal", &handle, "--json"],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Resolution, environment injection, close/stop/closeAll
// ---------------------------------------------------------------------------

#[test]
fn resolve_environment_and_lifecycle() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    spawn_runtime(&mut harness, None)?;
    let fixture = fixture(&harness)?;

    let first = create_terminal(&harness, &fixture, &[])?;
    std::thread::sleep(Duration::from_millis(10));
    let second = create_terminal(&harness, &fixture, &[])?;

    // The environment inside the PTY is what a CLI run there resolves with.
    send(
        &harness,
        &second,
        "printf 'ENV:%s|%s|%s|%s\\n' \"$ORCA_TERMINAL_HANDLE\" \"$ORCA_WORKTREE_ID\" \"$ORCA_USER_DATA_PATH\" \"$ORCA_PANE_KEY\"",
        true,
    )?;
    let read = read_until(&harness, &second, None, "ENV:", Duration::from_secs(10))?;
    let line = read["output"]
        .as_str()
        .unwrap_or_default()
        .lines()
        .find(|line| line.starts_with("ENV:") && !line.contains("%s"))
        .with_context(|| format!("no environment line in {read}"))?;
    let fields: Vec<&str> = line
        .trim_end()
        .trim_start_matches("ENV:")
        .split('|')
        .collect();
    assert_eq!(fields.len(), 4, "environment line: {line:?}");
    assert_eq!(fields[0], second, "ORCA_TERMINAL_HANDLE");
    assert_eq!(fields[1], fixture.worktree_id, "ORCA_WORKTREE_ID");
    assert_eq!(
        fields[2],
        harness.data_dir().display().to_string(),
        "ORCA_USER_DATA_PATH must be this runtime's data dir"
    );
    assert!(
        fields[3].starts_with("pane-"),
        "ORCA_PANE_KEY: {:?}",
        fields[3]
    );

    let active = raw(
        &harness,
        "terminal.resolveActive",
        Some(&json!({ "worktree": worktree_arg(&fixture), "requireUnambiguous": true })),
    )?;
    assert_eq!(
        active["handle"]
            .as_str()
            .or(active["terminal"]["handle"].as_str()),
        Some(second.as_str()),
        "the newest live terminal is active: {active}"
    );

    let identity = raw(
        &harness,
        "terminal.resolveIdentity",
        Some(&json!({ "terminal": first })),
    )?;
    assert_eq!(identity["identity"]["live"], true, "{identity}");

    let pane = raw(
        &harness,
        "terminal.resolvePane",
        Some(&json!({ "paneKey": fields[3] })),
    )?;
    assert_eq!(
        pane["terminal"]["handle"].as_str(),
        Some(second.as_str()),
        "{pane}"
    );

    // close removes one terminal durably.
    orca(
        &harness,
        &["terminal", "close", "--terminal", &first, "--json"],
    )?;
    let listed = orca(
        &harness,
        &[
            "terminal",
            "list",
            "--worktree",
            &worktree_arg(&fixture),
            "--json",
        ],
    )?;
    assert!(
        row_for(&listed, &first).is_none(),
        "closed terminal listed: {listed}"
    );
    assert!(row_for(&listed, &second).is_some());
    let error = orca_error(
        &harness,
        &["terminal", "show", "--terminal", &first, "--json"],
    )?;
    assert_eq!(error["code"], "terminal_not_found");

    // stop ends the process but keeps the record, so a later read can explain
    // what happened.
    let third = create_terminal(&harness, &fixture, &[])?;
    let stopped = orca(
        &harness,
        &[
            "terminal",
            "stop",
            "--worktree",
            &worktree_arg(&fixture),
            "--json",
        ],
    )?;
    assert!(stopped["stopped"].as_u64().unwrap_or(0) >= 1, "{stopped}");
    let shown = orca(
        &harness,
        &["terminal", "show", "--terminal", &third, "--json"],
    )?;
    assert_eq!(shown["terminal"]["connected"], false, "{shown}");
    assert_eq!(shown["terminal"]["status"], "exited");

    // closeAll removes every remaining record for the worktree.
    let closed = orca(
        &harness,
        &[
            "terminal",
            "close",
            "--all",
            "--worktree",
            &worktree_arg(&fixture),
            "--json",
        ],
    )?;
    assert!(closed["closed"].as_u64().unwrap_or(0) >= 1, "{closed}");
    let listed = orca(
        &harness,
        &[
            "terminal",
            "list",
            "--worktree",
            &worktree_arg(&fixture),
            "--json",
        ],
    )?;
    assert!(
        terminal_rows(&listed).is_empty(),
        "closeAll left records behind: {listed}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Environment isolation
// ---------------------------------------------------------------------------

/// Variables a runtime launched from an Orca terminal would already carry. The
/// PTY must see none of them; `ORCA_USER_DATA_PATH` here is poison on purpose,
/// which is why the runtime is started with `--data-dir`.
const POISON_ENV: &[(&str, &str)] = &[
    ("ORCA_TERMINAL_HANDLE", "term_poison"),
    ("ORCA_AGENT_HOOK_TOKEN", "poison"),
    ("ORCA_USER_DATA", "/nonexistent"),
    ("ORCA_USER_DATA_PATH", "/nonexistent"),
    ("ORCA_ENVIRONMENT", "poison"),
];

/// The `ORCA_*` variables a terminal is allowed to see, injected by the runtime.
const INJECTED_ENV: &[&str] = &[
    "ORCA_TERMINAL_HANDLE",
    "ORCA_PANE_KEY",
    "ORCA_WORKTREE_ID",
    "ORCA_WORKSPACE_ID",
    "ORCA_WORKTREE_PATH",
    "ORCA_USER_DATA_PATH",
];

fn spawn_poisoned_runtime(harness: &mut Harness) -> Result<()> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_orca-rs"));
    command
        .arg("serve")
        .arg("--data-dir")
        .arg(harness.data_dir());
    let ptyd = Path::new(env!("CARGO_BIN_EXE_orca-rs")).with_file_name("orca-ptyd");
    let mut env = POISON_ENV
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect::<Vec<_>>();
    if ptyd.is_file() {
        env.push(("ORCA_PTYD_BIN".to_string(), ptyd.display().to_string()));
    }
    harness.spawn_runtime_with_env(&mut command, &env)?;
    Ok(())
}

/// A child process to end when the test finishes, including after a panic.
struct ChildGuard(u32);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = kill(Pid::from_raw(self.0 as i32), Signal::SIGKILL);
    }
}

fn environment_lines(output: &str) -> Vec<&str> {
    output
        .lines()
        .skip_while(|line| !line.contains("ENVBEGIN"))
        .skip(1)
        .take_while(|line| !line.contains("ENVEND"))
        .collect()
}

#[test]
fn terminals_do_not_inherit_the_runtime_orca_environment() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    spawn_poisoned_runtime(&mut harness)?;
    let fixture = fixture(&harness)?;
    let handle = create_terminal(&harness, &fixture, &[])?;

    // Print a sentinel around `env` so a prompt or echoed command cannot blur
    // where the environment starts and ends.
    send(
        &harness,
        &handle,
        "printf 'ENVBEGIN\\n'; env; printf 'ENVEND\\n'",
        true,
    )?;
    let read = read_until(&harness, &handle, None, "ENVEND", Duration::from_secs(10))?;
    let output = read["output"].as_str().unwrap_or_default();
    let lines = environment_lines(output);
    assert!(!lines.is_empty(), "no environment in {output:?}");

    let mut seen = std::collections::BTreeMap::new();
    for line in lines {
        if let Some((key, value)) = line.split_once('=') {
            if key.starts_with("ORCA_") {
                seen.insert(key.to_string(), value.to_string());
            }
        }
    }
    let expected = INJECTED_ENV
        .iter()
        .map(|key| (*key).to_string())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        seen.keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>(),
        expected,
        "a terminal may only see the injected ORCA_* variables: {seen:?}"
    );
    assert_eq!(seen["ORCA_TERMINAL_HANDLE"], handle);
    assert_eq!(seen["ORCA_WORKTREE_ID"], fixture.worktree_id);
    assert_eq!(seen["ORCA_WORKSPACE_ID"], fixture.worktree_id);
    assert_eq!(
        seen["ORCA_WORKTREE_PATH"],
        fixture.path.display().to_string()
    );
    assert_eq!(
        seen["ORCA_USER_DATA_PATH"],
        harness.data_dir().display().to_string(),
        "the injected data path must be this runtime's, not the poison value"
    );
    assert!(
        seen["ORCA_PANE_KEY"].starts_with("pane-"),
        "ORCA_PANE_KEY: {:?}",
        seen["ORCA_PANE_KEY"]
    );
    // The injected pane key is this terminal's own, not a stale one.
    let pane = raw(
        &harness,
        "terminal.resolvePane",
        Some(&json!({ "paneKey": seen["ORCA_PANE_KEY"] })),
    )?;
    assert_eq!(pane["terminal"]["handle"].as_str(), Some(handle.as_str()));
    for (key, value) in POISON_ENV {
        assert!(
            !output.contains(value),
            "{key}={value} leaked into the terminal"
        );
    }

    // The daemon outlives runtimes and fixes its environment at the first
    // spawn, so it must not carry the coordinator's variables either.
    let pids = ptyd_pids(harness.data_dir());
    assert!(!pids.is_empty(), "no orca-ptyd for the terminal");
    for pid in pids {
        let environ = std::fs::read(format!("/proc/{pid}/environ"))
            .with_context(|| format!("read /proc/{pid}/environ"))?;
        let entries = environ
            .split(|byte| *byte == 0)
            .filter_map(|entry| String::from_utf8(entry.to_vec()).ok())
            .collect::<Vec<_>>();
        for entry in &entries {
            assert!(!entry.starts_with("ORCA_"), "orca-ptyd inherited {entry:?}");
        }
    }
    Ok(())
}

#[test]
fn a_read_only_list_does_not_restart_a_dead_daemon() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    spawn_runtime(&mut harness, None)?;
    let fixture = fixture(&harness)?;
    let handle = create_terminal(&harness, &fixture, &[])?;
    let shown = orca(
        &harness,
        &["terminal", "show", "--terminal", &handle, "--json"],
    )?;
    let child = shown["terminal"]["pid"]
        .as_u64()
        .context("show did not return the child pid")?;
    let _child = ChildGuard(child as u32);

    // Kill the daemon under the live runtime. Its child goes with it.
    let pids = ptyd_pids(harness.data_dir());
    assert!(
        !pids.is_empty(),
        "the terminal should have started orca-ptyd"
    );
    for pid in &pids {
        kill(Pid::from_raw(*pid), Signal::SIGKILL).context("kill orca-ptyd")?;
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ptyd_pids(harness.data_dir()).is_empty() {
        if Instant::now() > deadline {
            bail!("orca-ptyd did not die");
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    // A read-only list must not bring a replacement daemon up, and must report
    // the row honestly rather than a stale "running".
    let listed = orca(
        &harness,
        &[
            "terminal",
            "list",
            "--worktree",
            &worktree_arg(&fixture),
            "--json",
        ],
    )?;
    let row = row_for(&listed, &handle).with_context(|| format!("terminal missing: {listed}"))?;
    assert_eq!(row["connected"], false, "{row}");
    assert_eq!(row["orphaned"], true, "{row}");
    assert_eq!(row["status"], "exited", "{row}");
    assert!(
        ptyd_pids(harness.data_dir()).is_empty(),
        "terminal list started a new orca-ptyd"
    );

    // The daemon status command says the same, and also does not spawn one.
    let status = orca(&harness, &["terminal-daemon", "status", "--json"])?;
    assert_eq!(
        string_at(&status, "/daemon/verdict")?,
        "exited",
        "status must report the daemon gone, not live: {status}"
    );
    assert!(status["severed"].is_null(), "{status}");
    assert!(
        ptyd_pids(harness.data_dir()).is_empty(),
        "terminal-daemon status started a new orca-ptyd"
    );
    Ok(())
}
