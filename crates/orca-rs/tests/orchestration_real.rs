//! Orchestration tests against the real `orca-rs serve`, `orca-ptyd` and the
//! stock Orca 1.4.279 CLI.
//!
//! No real agent is ever started and no live Orca runtime is touched: every
//! test gets a temporary data dir and a fake agent registered under the names
//! the stock CLI launches. The fake reads the injected preamble, then drives
//! the stock CLI from inside its own terminal exactly as a real worker would:
//! it sends `ask`, reads the reply with `check`, and finishes with
//! `worker_done`.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use orca_conformance::Harness;
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// Runtime, daemon and the fake worker
// ---------------------------------------------------------------------------

fn spawn_runtime(harness: &mut Harness, fakes: &Path) -> Result<()> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_orca-rs"));
    command.arg("serve");
    let ptyd = Path::new(env!("CARGO_BIN_EXE_orca-rs")).with_file_name("orca-ptyd");
    let mut env = vec![(
        "PATH".to_string(),
        format!("{}:/usr/bin:/bin", fakes.display()),
    )];
    if ptyd.is_file() {
        env.push(("ORCA_PTYD_BIN".to_string(), ptyd.display().to_string()));
    }
    harness.spawn_runtime_with_env(&mut command, &env)?;
    Ok(())
}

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

/// A fake worker agent. It behaves like a real one in the only way these tests
/// care about: it waits for the preamble, parses its Task and Dispatch ids, and
/// drives the stock CLI from inside its terminal.
fn fake_agent(node: &Path, js: &Path, mode: &str) -> String {
    FAKE_AGENT
        .replace("@NODE@", &shell_single_quote(node))
        .replace("@JS@", &shell_single_quote(js))
        .replace("@MODE@", mode)
}

fn shell_single_quote(path: &Path) -> String {
    path.display().to_string().replace('\'', "'\\''")
}

const FAKE_AGENT: &str = r#"#!/bin/sh
# A fake orchestration worker for orca-rs tests. Never a real agent binary.
echo "FAKE-AGENT claude ready"
text=""
intask=0
while IFS= read -r line; do
  text="$text$line
"
  case "$line" in
    *"=== TASK ==="*) intask=1 ;;
  esac
  if [ "$intask" = 1 ]; then break; fi
done
task=$(printf '%s' "$text" | sed -n 's/.*Your task ID is: \([A-Za-z0-9_]*\).*/\1/p' | head -1)
disp=$(printf '%s' "$text" | sed -n 's/.*--dispatch-id \([A-Za-z0-9_]*\).*/\1/p' | head -1)
echo "WORKER task=$task dispatch=$disp"

cli() {
  env -i PATH=/usr/bin:/bin HOME="$HOME" ORCA_USER_DATA_PATH="$ORCA_USER_DATA_PATH" \
    ORCA_TERMINAL_HANDLE="$ORCA_TERMINAL_HANDLE" @NODE@ @JS@ "$@"
}

send_done() {
  cli orchestration send --from "$ORCA_TERMINAL_HANDLE" --type worker_done \
    --subject "done" --body "did it. found it. nothing left." \
    --task-id "$task" --dispatch-id "$disp" --outcome succeeded --json
}

mode=@MODE@
if [ "$mode" = "done" ]; then send_done; fi
if [ "$mode" = "exit" ]; then exit 0; fi
if [ "$mode" = "ask" ]; then
  cli orchestration ask --from "$ORCA_TERMINAL_HANDLE" --question "Which branch?" --json
  n=0
  while [ "$n" -lt 10 ]; do
    out=$(cli orchestration check --terminal "$ORCA_TERMINAL_HANDLE" --wait --timeout-ms 3000 --json)
    printf '%s' "$out" | grep -q '"type":"reply"' && break
    n=$((n+1))
  done
  send_done
fi
if [ "$mode" = "sleep" ]; then sleep 120; fi
while IFS= read -r line; do :; done
"#;

fn install_agent(data_dir: &Path, node: &Path, js: &Path, mode: &str) -> Result<PathBuf> {
    let dir = data_dir.join("fake-agents");
    std::fs::create_dir_all(&dir)?;
    for name in ["claude", "codex", "opencode"] {
        let path = dir.join(name);
        std::fs::write(&path, fake_agent(node, js, mode))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(dir)
}

// ---------------------------------------------------------------------------
// CLI and fixture helpers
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
    coordinator: String,
}

fn fixture(harness: &Harness) -> Result<Fixture> {
    let repo_path = harness.data_dir().join("orch-project");
    let repo_text = repo_path.display().to_string();
    init_repo(&repo_path)?;
    orca(harness, &["repo", "add", "--path", &repo_text, "--json"])?;
    let created = orca(
        harness,
        &[
            "worktree",
            "create",
            "--repo",
            "name:orch-project",
            "--name",
            "coordination",
            "--json",
        ],
    )?;
    let worktree_id = string_at(&created, "/worktree/id")?.to_owned();
    let terminal = orca(
        harness,
        &[
            "terminal",
            "create",
            "--worktree",
            &format!("id:{worktree_id}"),
            "--json",
        ],
    )?;
    Ok(Fixture {
        coordinator: string_at(&terminal, "/terminal/handle")?.to_owned(),
        worktree_id,
    })
}

fn orca(harness: &Harness, args: &[&str]) -> Result<Value> {
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let output = harness.run_cli(&args)?;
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

fn string_at<'a>(value: &'a Value, pointer: &str) -> Result<&'a str> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .with_context(|| format!("{pointer} is not a string in {value}"))
}

fn run_create(harness: &Harness, fixture: &Fixture, objective: &str) -> Result<String> {
    let created = orca(
        harness,
        &[
            "orchestration",
            "run-create",
            "--objective",
            objective,
            "--from",
            &fixture.coordinator,
            "--json",
        ],
    )?;
    Ok(string_at(&created, "/runId")?.to_owned())
}

fn task_create(harness: &Harness, fixture: &Fixture, spec: &str, title: &str) -> Result<String> {
    let created = orca(
        harness,
        &[
            "orchestration",
            "task-create",
            "--spec",
            spec,
            "--task-title",
            title,
            "--from",
            &fixture.coordinator,
            "--json",
        ],
    )?;
    Ok(string_at(&created, "/taskId")?.to_owned())
}

fn wait_until<F>(timeout: Duration, mut check: F) -> Result<Value>
where
    F: FnMut() -> Result<Option<Value>>,
{
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = check()? {
            return Ok(value);
        }
        if Instant::now() > deadline {
            bail!("condition was not met within {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ---------------------------------------------------------------------------
// Raw RPC, for methods the CLI does not expose directly
// ---------------------------------------------------------------------------

fn raw(
    harness: &Harness,
    method: &str,
    params: Value,
    extra: Value,
) -> Result<Result<Value, Value>> {
    let runtime = harness.runtime_file()?;
    let mut frame = json!({
        "id": format!("raw-{method}"),
        "authToken": runtime.auth_token,
        "method": method,
        "params": params,
    });
    if let Value::Object(extra) = extra {
        for (key, value) in extra {
            frame[key] = value;
        }
    }
    let endpoint = runtime
        .unix_endpoint()
        .context("runtime file has no unix transport")?
        .to_owned();
    let mut stream = UnixStream::connect(&endpoint).context("connect to runtime socket")?;
    stream.set_read_timeout(Some(Duration::from_secs(120)))?;
    stream.write_all(frame.to_string().as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            bail!("runtime closed the connection without a reply");
        }
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        let reply: Value = serde_json::from_str(text)?;
        if reply.get("_keepalive").is_some() {
            continue;
        }
        if reply["ok"] != true {
            return Ok(Err(reply["error"].clone()));
        }
        return Ok(Ok(reply["result"].clone()));
    }
}

fn contract() -> Value {
    json!({ "orchestrationContractVersion": 1 })
}

// ---------------------------------------------------------------------------
// TC-09: the full coordinator workflow
// ---------------------------------------------------------------------------

#[test]
fn tc09_worker_start_done_check_and_release() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let node = harness.cli().node.clone();
    let js = harness.cli().js.clone();
    let fakes = install_agent(harness.data_dir(), &node, &js, "done")?;
    spawn_runtime(&mut harness, &fakes)?;
    let fixture = fixture(&harness)?;
    run_create(&harness, &fixture, "ship the thing")?;
    let task = task_create(&harness, &fixture, "Say hello, then finish.", "Hello")?;

    let started = orca(
        &harness,
        &[
            "orchestration",
            "worker-start",
            "--task",
            &task,
            "--agent",
            "claude",
            "--worktree",
            "new-child",
            "--repo",
            "name:orch-project",
            "--name",
            "tc09-worker",
            "--from",
            &fixture.coordinator,
            "--timeout-ms",
            "30000",
            "--json",
        ],
    )?;
    assert_eq!(started["state"], "ready", "{started}");
    let dispatch = string_at(&started, "/dispatchId")?.to_owned();

    // The worker sends worker_done from inside its terminal. The CLI verifies
    // the settlement itself, so a successful start receipt plus a completed
    // dispatch is the full round trip.
    let shown = wait_until(Duration::from_secs(30), || {
        let value = orca(
            &harness,
            &[
                "orchestration",
                "worker-show",
                "--dispatch",
                &dispatch,
                "--json",
            ],
        )?;
        Ok((value["state"] == "completed").then_some(value))
    })?;
    assert_eq!(shown["state"], "completed", "{shown}");

    let tasks = orca(
        &harness,
        &[
            "orchestration",
            "task-list",
            "--from",
            &fixture.coordinator,
            "--json",
        ],
    )?;
    let row = tasks["tasks"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["id"] == task.as_str()))
        .context("the task is still listed")?;
    assert_eq!(row["status"], "completed", "{row}");

    // The mail reaches the coordinator's `check`, whose read flag the CLI
    // renders as an integer.
    let checked = orca(
        &harness,
        &[
            "orchestration",
            "check",
            "--terminal",
            &fixture.coordinator,
            "--json",
        ],
    )?;
    let messages = checked["messages"].as_array().context("messages array")?;
    assert!(
        messages
            .iter()
            .any(|message| message["type"] == "worker_done"),
        "{checked}"
    );

    // worker-read is sourced from the worker terminal.
    let read = orca(
        &harness,
        &[
            "orchestration",
            "worker-read",
            "--dispatch",
            &dispatch,
            "--json",
        ],
    )?;
    assert_eq!(read["source"], "terminal", "{read}");
    let tail = read["terminal"]["tail"]
        .as_array()
        .context("tail array")?
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(tail.contains("=== TASK ==="), "{tail}");
    assert!(tail.contains("Say hello, then finish."), "{tail}");

    let released = orca(
        &harness,
        &[
            "orchestration",
            "worker-release",
            "--dispatch",
            &dispatch,
            "--json",
        ],
    )?;
    assert_eq!(released["state"], "released", "{released}");
    Ok(())
}

// ---------------------------------------------------------------------------
// TC-09b: a worker asks, the coordinator replies, the worker finishes
// ---------------------------------------------------------------------------

#[test]
fn tc09b_worker_question_is_answered_and_the_worker_completes() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let node = harness.cli().node.clone();
    let js = harness.cli().js.clone();
    let fakes = install_agent(harness.data_dir(), &node, &js, "ask")?;
    spawn_runtime(&mut harness, &fakes)?;
    let fixture = fixture(&harness)?;
    run_create(&harness, &fixture, "answer a question")?;
    let task = task_create(&harness, &fixture, "Ask, then finish.", "Question")?;

    let started = orca(
        &harness,
        &[
            "orchestration",
            "worker-start",
            "--task",
            &task,
            "--agent",
            "claude",
            "--worktree",
            "current",
            "--from",
            &fixture.coordinator,
            "--timeout-ms",
            "30000",
            "--json",
        ],
    );
    // `current` needs an active worktree; this test uses the explicit one.
    let started = match started {
        Ok(started) => started,
        Err(_) => orca(
            &harness,
            &[
                "orchestration",
                "worker-start",
                "--task",
                &task,
                "--agent",
                "claude",
                "--worktree",
                &format!("id:{}", fixture.worktree_id),
                "--from",
                &fixture.coordinator,
                "--timeout-ms",
                "30000",
                "--json",
            ],
        )?,
    };
    assert_eq!(started["state"], "ready", "{started}");
    let dispatch = string_at(&started, "/dispatchId")?.to_owned();

    // The coordinator sees the question without consuming it, replies, and the
    // worker's `check --wait` then receives the reply.
    let question = wait_until(Duration::from_secs(30), || {
        let inbox = orca(
            &harness,
            &[
                "orchestration",
                "inbox",
                "--terminal",
                &fixture.coordinator,
                "--json",
            ],
        )?;
        let found = inbox["messages"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["type"] == "question").cloned());
        Ok(found)
    })?;
    let message_id = string_at(&question, "/id")?.to_owned();
    let replied = orca(
        &harness,
        &[
            "orchestration",
            "reply",
            "--id",
            &message_id,
            "--body",
            "main",
            "--from",
            &fixture.coordinator,
            "--json",
        ],
    )?;
    assert!(
        replied["messageId"]
            .as_str()
            .is_some_and(|id| !id.is_empty() && id != message_id),
        "{replied}"
    );

    let shown = wait_until(Duration::from_secs(40), || {
        let value = orca(
            &harness,
            &[
                "orchestration",
                "worker-show",
                "--dispatch",
                &dispatch,
                "--json",
            ],
        )?;
        Ok((value["state"] == "completed").then_some(value))
    })?;
    assert_eq!(shown["state"], "completed", "{shown}");
    Ok(())
}

// ---------------------------------------------------------------------------
// TC-09c: a worker exits without `worker_done`
// ---------------------------------------------------------------------------

#[test]
fn tc09c_a_worker_that_exits_without_reporting_is_escalated() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let node = harness.cli().node.clone();
    let js = harness.cli().js.clone();
    let fakes = install_agent(harness.data_dir(), &node, &js, "exit")?;
    spawn_runtime(&mut harness, &fakes)?;
    let fixture = fixture(&harness)?;
    run_create(&harness, &fixture, "watch a worker die")?;
    let task = task_create(&harness, &fixture, "Exit without reporting.", "Vanish")?;

    let started = orca(
        &harness,
        &[
            "orchestration",
            "worker-start",
            "--task",
            &task,
            "--agent",
            "claude",
            "--worktree",
            &format!("id:{}", fixture.worktree_id),
            "--from",
            &fixture.coordinator,
            "--timeout-ms",
            "30000",
            "--json",
        ],
    )?;
    let dispatch = string_at(&started, "/dispatchId")?.to_owned();

    let shown = wait_until(Duration::from_secs(20), || {
        let value = orca(
            &harness,
            &[
                "orchestration",
                "worker-show",
                "--dispatch",
                &dispatch,
                "--json",
            ],
        )?;
        Ok((value["state"] == "failed").then_some(value))
    })?;
    assert_eq!(shown["state"], "failed", "{shown}");
    assert!(
        shown["lastError"]
            .as_str()
            .is_some_and(|error| error.contains("exited")),
        "{shown}"
    );

    // The task returns to `ready` so a coordinator can retry it.
    let tasks = orca(
        &harness,
        &[
            "orchestration",
            "task-list",
            "--from",
            &fixture.coordinator,
            "--json",
        ],
    )?;
    let row = tasks["tasks"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["id"] == task.as_str()))
        .context("the task is still listed")?;
    assert_eq!(row["status"], "ready", "{row}");
    Ok(())
}

// ---------------------------------------------------------------------------
// TC-09d: a replay-safe retry
// ---------------------------------------------------------------------------

#[test]
fn tc09d_a_replayed_mutation_returns_the_stored_result_once() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let node = harness.cli().node.clone();
    let js = harness.cli().js.clone();
    let fakes = install_agent(harness.data_dir(), &node, &js, "done")?;
    spawn_runtime(&mut harness, &fakes)?;
    let fixture = fixture(&harness)?;

    let params = json!({ "objective": "replay me", "from": fixture.coordinator });
    let mut extra = contract();
    extra["orchestrationRequestId"] = json!("req-replay-1");
    let first = raw(
        &harness,
        "orchestration.runCreate",
        params.clone(),
        extra.clone(),
    )?
    .map_err(|error| anyhow::anyhow!("runCreate failed: {error}"))?;
    let second = raw(
        &harness,
        "orchestration.runCreate",
        params.clone(),
        extra.clone(),
    )?
    .map_err(|error| anyhow::anyhow!("runCreate retry failed: {error}"))?;
    assert_eq!(first["runId"], second["runId"], "replay must be stable");

    let runs = orca(&harness, &["orchestration", "run-list", "--json"])?;
    assert_eq!(runs["runs"].as_array().map(Vec::len), Some(1), "{runs}");
    Ok(())
}

// ---------------------------------------------------------------------------
// TC-13: unsupported methods and flags fail cleanly
// ---------------------------------------------------------------------------

#[test]
fn tc13_unsupported_orchestration_methods_fail_cleanly() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let node = harness.cli().node.clone();
    let js = harness.cli().js.clone();
    let fakes = install_agent(harness.data_dir(), &node, &js, "done")?;
    spawn_runtime(&mut harness, &fakes)?;

    for method in [
        "orchestration.federationAttachStart",
        "orchestration.peerRunCancel",
        "orchestration.workerDockStop",
    ] {
        let error = raw(&harness, method, json!({}), contract())?
            .err()
            .with_context(|| format!("{method} unexpectedly succeeded"))?;
        assert_eq!(error["code"], "method_not_found", "{method}: {error}");
    }

    // A mutation without the contract envelope is refused, not applied.
    let missing = raw(
        &harness,
        "orchestration.taskCreate",
        json!({ "spec": "x" }),
        json!({}),
    )?
    .err()
    .context("taskCreate without a contract must fail")?;
    assert_eq!(missing["code"], "orchestration_migration_required");
    Ok(())
}

// ---------------------------------------------------------------------------
// `check --wait`: wake on mail, and time out on its own
// ---------------------------------------------------------------------------

#[test]
fn check_wait_wakes_on_mail_and_times_out() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let node = harness.cli().node.clone();
    let js = harness.cli().js.clone();
    let fakes = install_agent(harness.data_dir(), &node, &js, "done")?;
    spawn_runtime(&mut harness, &fakes)?;
    let fixture = fixture(&harness)?;
    let run = run_create(&harness, &fixture, "wait for mail")?;

    let child = spawn_check_wait(&harness, &fixture.coordinator, 20_000)?;
    std::thread::sleep(Duration::from_millis(800));
    orca(
        &harness,
        &[
            "orchestration",
            "send",
            "--from",
            &fixture.coordinator,
            "--to",
            &format!("run:{run}"),
            "--subject",
            "woke",
            "--body",
            "now",
            "--json",
        ],
    )?;
    let output = wait_child(child, Duration::from_secs(15))?;
    assert!(
        output.contains("\"type\":\"status\"") || output.contains("\"woke\""),
        "check --wait did not return the new mail: {output}"
    );

    // With no mail it times out and says so instead of hanging.
    let timed_out = orca(
        &harness,
        &[
            "orchestration",
            "check",
            "--terminal",
            &fixture.coordinator,
            "--wait",
            "--timeout-ms",
            "300",
            "--json",
        ],
    )?;
    assert_eq!(timed_out["timedOut"], true, "{timed_out}");
    Ok(())
}

fn spawn_check_wait(harness: &Harness, terminal: &str, timeout_ms: u64) -> Result<Child> {
    let mut command = Command::new(&harness.cli().node);
    command
        .arg(&harness.cli().js)
        .args([
            "orchestration",
            "check",
            "--terminal",
            terminal,
            "--wait",
            "--timeout-ms",
            &timeout_ms.to_string(),
            "--json",
        ])
        .current_dir(harness.cwd())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    orca_conformance::cli::apply_isolated_env(&mut command, harness.data_dir());
    command.spawn().context("spawn check --wait")
}

fn wait_child(mut child: Child, timeout: Duration) -> Result<String> {
    let deadline = Instant::now() + timeout;
    loop {
        if child.try_wait()?.is_some() {
            let mut stdout = child.stdout.take().context("the child has no stdout")?;
            let mut output = String::new();
            std::io::Read::read_to_string(&mut stdout, &mut output)?;
            return Ok(output);
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            bail!("the CLI child did not finish within {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ---------------------------------------------------------------------------
// Readiness, gates, retention, group sends, stop and reset
// ---------------------------------------------------------------------------

#[test]
fn deps_gates_keep_open_group_sends_stop_and_reset() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let node = harness.cli().node.clone();
    let js = harness.cli().js.clone();
    let fakes = install_agent(harness.data_dir(), &node, &js, "sleep")?;
    spawn_runtime(&mut harness, &fakes)?;
    let fixture = fixture(&harness)?;
    run_create(&harness, &fixture, "housekeeping")?;

    // Tasks: a dependency keeps a task pending until its parent completes.
    let parent = task_create(&harness, &fixture, "parent", "Parent")?;
    let child = orca(
        &harness,
        &[
            "orchestration",
            "task-create",
            "--spec",
            "child",
            "--task-title",
            "Child",
            "--deps",
            &format!("[\"{parent}\"]"),
            "--from",
            &fixture.coordinator,
            "--json",
        ],
    )?;
    let child = string_at(&child, "/taskId")?.to_owned();
    let ready = orca(
        &harness,
        &[
            "orchestration",
            "task-list",
            "--ready",
            "--from",
            &fixture.coordinator,
            "--json",
        ],
    )?;
    assert!(
        !ready["tasks"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["id"] == child.as_str())),
        "a task with an unfinished dependency must not be ready: {ready}"
    );
    orca(
        &harness,
        &[
            "orchestration",
            "task-update",
            "--id",
            &parent,
            "--status",
            "completed",
            "--from",
            &fixture.coordinator,
            "--json",
        ],
    )?;
    let ready = orca(
        &harness,
        &[
            "orchestration",
            "task-list",
            "--ready",
            "--from",
            &fixture.coordinator,
            "--json",
        ],
    )?;
    assert!(
        ready["tasks"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["id"] == child.as_str())),
        "the dependency is complete, so the task must be ready: {ready}"
    );

    // Gates block the task and resolving the last one releases it.
    let gated = task_create(&harness, &fixture, "gated", "Gated")?;
    let gate = orca(
        &harness,
        &[
            "orchestration",
            "gate-create",
            "--task",
            &gated,
            "--question",
            "Proceed?",
            "--from",
            &fixture.coordinator,
            "--json",
        ],
    )?;
    let gate_id = string_at(&gate, "/gateId")?.to_owned();
    let blocked = task_status(&harness, &fixture, &gated)?;
    assert_eq!(blocked, "blocked", "an open gate must block its task");
    orca(
        &harness,
        &[
            "orchestration",
            "gate-resolve",
            "--id",
            &gate_id,
            "--resolution",
            "yes",
            "--from",
            &fixture.coordinator,
            "--json",
        ],
    )?;
    assert_eq!(task_status(&harness, &fixture, &gated)?, "ready");

    // A keep-open worker stays retained after it settles.
    let kept_task = task_create(&harness, &fixture, "kept", "Kept")?;
    let kept = orca(
        &harness,
        &[
            "orchestration",
            "worker-start",
            "--task",
            &kept_task,
            "--agent",
            "claude",
            "--worktree",
            &format!("id:{}", fixture.worktree_id),
            "--from",
            &fixture.coordinator,
            "--timeout-ms",
            "30000",
            "--keep-open",
            "--json",
        ],
    )?;
    let kept_dispatch = string_at(&kept, "/dispatchId")?.to_owned();
    let retained = wait_until(Duration::from_secs(20), || {
        let value = orca(
            &harness,
            &[
                "orchestration",
                "worker-show",
                "--dispatch",
                &kept_dispatch,
                "--json",
            ],
        )?;
        Ok((value["terminalState"] == "retained").then_some(value))
    })?;
    assert_eq!(retained["terminalState"], "retained", "{retained}");
    orca(
        &harness,
        &[
            "orchestration",
            "worker-release",
            "--dispatch",
            &kept_dispatch,
            "--json",
        ],
    )?;

    // A group send reaches the Run's live worker.
    let stopped_task = task_create(&harness, &fixture, "long", "Long")?;
    let stopped = orca(
        &harness,
        &[
            "orchestration",
            "worker-start",
            "--task",
            &stopped_task,
            "--agent",
            "claude",
            "--worktree",
            &format!("id:{}", fixture.worktree_id),
            "--from",
            &fixture.coordinator,
            "--timeout-ms",
            "30000",
            "--json",
        ],
    )?;
    let stopped_dispatch = string_at(&stopped, "/dispatchId")?.to_owned();
    let worker_handle = orca(
        &harness,
        &[
            "orchestration",
            "worker-show",
            "--dispatch",
            &stopped_dispatch,
            "--json",
        ],
    )?;
    let worker_handle = string_at(&worker_handle, "/terminal")?.to_owned();
    let sent = raw(
        &harness,
        "orchestration.send",
        json!({
            "from": fixture.coordinator,
            "to": "@all",
            "subject": "all hands",
            "body": "status?",
        }),
        contract(),
    )?
    .map_err(|error| anyhow::anyhow!("group send failed: {error}"))?;
    assert!(
        sent["recipients"].as_u64().unwrap_or(0) >= 1,
        "a group send must reach at least the live worker: {sent}"
    );
    let worker_inbox = orca(
        &harness,
        &[
            "orchestration",
            "inbox",
            "--terminal",
            &worker_handle,
            "--json",
        ],
    )?;
    assert!(
        worker_inbox["messages"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["subject"] == "all hands")),
        "{worker_inbox}"
    );

    // worker-stop kills the sleeping fake and fences the Dispatch.
    let stopped_result = orca(
        &harness,
        &[
            "orchestration",
            "worker-stop",
            "--dispatch",
            &stopped_dispatch,
            "--json",
        ],
    )?;
    assert_eq!(stopped_result["state"], "stopped", "{stopped_result}");
    let shown = orca(
        &harness,
        &[
            "orchestration",
            "worker-show",
            "--dispatch",
            &stopped_dispatch,
            "--json",
        ],
    )?;
    assert_eq!(shown["state"], "stopped", "{shown}");

    // reset --messages clears the mailbox.
    let reset = orca(
        &harness,
        &["orchestration", "reset", "--messages", "--json"],
    )?;
    assert!(
        reset["removed"]["messages"].as_u64().unwrap_or(0) >= 1,
        "{reset}"
    );
    let checked = orca(
        &harness,
        &[
            "orchestration",
            "check",
            "--terminal",
            &fixture.coordinator,
            "--json",
        ],
    )?;
    assert_eq!(
        checked["messages"].as_array().map(Vec::len),
        Some(0),
        "{checked}"
    );
    Ok(())
}

fn task_status(harness: &Harness, fixture: &Fixture, task: &str) -> Result<String> {
    let tasks = orca(
        harness,
        &[
            "orchestration",
            "task-list",
            "--from",
            &fixture.coordinator,
            "--json",
        ],
    )?;
    let row = tasks["tasks"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["id"] == task))
        .with_context(|| format!("task {task} is still listed: {tasks}"))?;
    Ok(row["status"].as_str().unwrap_or_default().to_owned())
}
