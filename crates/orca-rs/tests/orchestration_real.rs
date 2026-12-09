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
    spawn_runtime_with_args(harness, fakes, &[])
}

/// Like [`spawn_runtime`], with extra `serve` arguments (a config file, say).
fn spawn_runtime_with_args(harness: &mut Harness, fakes: &Path, args: &[&str]) -> Result<()> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_orca-rs"));
    command.arg("serve").args(args);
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
# Real terminal panes export ORCA_PANE_KEY, and the stock CLI reads it to bind a
# worker_done to its assignee. Record it so the test can prove the binding.
if [ -n "${ORCA_PANE_KEY:-}" ] && [ -n "${ORCA_TERMINAL_HANDLE:-}" ]; then
  printf '%s' "$ORCA_PANE_KEY" > "$ORCA_USER_DATA_PATH/fake-pane-$ORCA_TERMINAL_HANDLE"
fi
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
    ORCA_TERMINAL_HANDLE="$ORCA_TERMINAL_HANDLE" ORCA_PANE_KEY="${ORCA_PANE_KEY:-}" \
    @NODE@ @JS@ "$@"
}

# Report a hook the way the managed hook script does, so the runtime sees the
# agent's status change (for example a turn that ended without worker_done).
hook() {
  [ -n "${ORCA_AGENT_HOOK_SCRIPT:-}" ] || return 0
  printf '%s' "$1" | "$ORCA_AGENT_HOOK_SCRIPT" claude >/dev/null 2>&1 || :
}

send_done() {
  cli orchestration send --from "$ORCA_TERMINAL_HANDLE" --type worker_done \
    --subject "done" --body "did it. found it. nothing left." \
    --task-id "$task" --dispatch-id "$disp" --outcome succeeded --json
}

mode=@MODE@
if [ "$mode" = "done" ]; then send_done; fi
if [ "$mode" = "exit" ]; then exit 0; fi
if [ "$mode" = "idle" ]; then
  hook '{"hook_event_name":"Stop"}'
  sleep 120
fi
if [ "$mode" = "ask-idle" ]; then
  cli orchestration ask --from "$ORCA_TERMINAL_HANDLE" --question "Which branch?" --json
  hook '{"hook_event_name":"Stop"}'
  sleep 120
fi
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
# Go idle (escalated by the monitor), then exit as soon as the test says so.
if [ "$mode" = "idle-wait" ]; then
  hook '{"hook_event_name":"Stop"}'
  while [ ! -f "$ORCA_USER_DATA_PATH/fake-exit" ]; do sleep 0.2; done
  exit 0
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

/// Run the CLI expecting a structured failure and return its error code.
fn orca_error(harness: &Harness, args: &[&str]) -> Result<String> {
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let output = harness.run_cli(&args)?;
    let envelope = output.json().unwrap_or_else(|error| {
        panic!(
            "orca {args:?} printed no JSON envelope ({error}); stdout: {} stderr: {}",
            output.stdout, output.stderr
        )
    });
    if envelope["ok"] == true {
        bail!(
            "orca {args:?} unexpectedly succeeded: {}",
            envelope["result"]
        );
    }
    Ok(envelope["error"]["code"]
        .as_str()
        .unwrap_or_default()
        .to_owned())
}

fn string_at<'a>(value: &'a Value, pointer: &str) -> Result<&'a str> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .with_context(|| format!("{pointer} is not a string in {value}"))
}

/// The pane key the runtime injected into a fake worker's terminal.
///
/// The fake records `ORCA_PANE_KEY` at startup; a real terminal carries the
/// same variable, and the stock CLI reads it to bind a `worker_done`.
fn pane_key_for(harness: &Harness, handle: &str) -> Result<String> {
    let path = harness.data_dir().join(format!("fake-pane-{handle}"));
    let found = wait_until(Duration::from_secs(20), || {
        Ok(std::fs::read_to_string(&path)
            .ok()
            .filter(|text| !text.is_empty())
            .map(Value::String))
    })?;
    found
        .as_str()
        .map(str::to_owned)
        .context("the fake worker recorded no pane key")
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
    // A worker in a worktree it just created stays open for the user, which is
    // how the stock CLI decides to retain this Dispatch.
    assert_eq!(started["keptOpen"], true, "{started}");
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
// TC-09e: an idle worker is reported, never settled
// ---------------------------------------------------------------------------

/// Whether a mailbox message is about a Dispatch, string or structured payload.
fn message_mentions(message: &Value, dispatch: &str) -> bool {
    message["payload"]
        .as_str()
        .is_some_and(|payload| payload.contains(dispatch))
        || message["payload"]["dispatchId"].as_str() == Some(dispatch)
}

/// Count the escalations a Dispatch has caused, reading the coordinator box.
fn escalations_for(harness: &Harness, fixture: &Fixture, dispatch: &str) -> Result<usize> {
    let checked = orca(
        harness,
        &[
            "orchestration",
            "check",
            "--terminal",
            &fixture.coordinator,
            "--peek",
            "--json",
        ],
    )?;
    Ok(checked["messages"]
        .as_array()
        .map(|messages| {
            messages
                .iter()
                .filter(|message| {
                    message["type"] == "escalation" && message_mentions(message, dispatch)
                })
                .count()
        })
        .unwrap_or(0))
}

#[test]
fn tc09e_an_idle_worker_is_reported_but_left_running() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let node = harness.cli().node.clone();
    let js = harness.cli().js.clone();
    let fakes = install_agent(harness.data_dir(), &node, &js, "idle")?;
    spawn_runtime(&mut harness, &fakes)?;
    let fixture = fixture(&harness)?;
    run_create(&harness, &fixture, "watch an idle worker")?;
    let task = task_create(&harness, &fixture, "Go idle without reporting.", "Idle")?;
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

    // The coordinator is told, once.
    wait_until(Duration::from_secs(20), || {
        Ok((escalations_for(&harness, &fixture, &dispatch)? == 1).then_some(Value::Null))
    })?;

    // The turn ended; the process did not. Nothing is settled.
    let shown = orca(
        &harness,
        &[
            "orchestration",
            "worker-show",
            "--dispatch",
            &dispatch,
            "--json",
        ],
    )?;
    assert_eq!(shown["state"], "running", "{shown}");
    assert_eq!(task_status(&harness, &fixture, &task)?, "dispatched");

    // A later idle turn is not reported again until someone writes to it.
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(escalations_for(&harness, &fixture, &dispatch)?, 1);
    Ok(())
}

#[test]
fn tc09n_an_idle_worker_that_then_exits_fails_its_dispatch() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let node = harness.cli().node.clone();
    let js = harness.cli().js.clone();
    let fakes = install_agent(harness.data_dir(), &node, &js, "idle-wait")?;
    spawn_runtime(&mut harness, &fakes)?;
    let fixture = fixture(&harness)?;
    run_create(&harness, &fixture, "idle then exit")?;
    let task = task_create(
        &harness,
        &fixture,
        "Go idle, then exit without reporting.",
        "Idle exit",
    )?;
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

    // The first turn ends and the coordinator is told, exactly as in TC-09e.
    wait_until(Duration::from_secs(20), || {
        Ok((escalations_for(&harness, &fixture, &dispatch)? == 1).then_some(Value::Null))
    })?;
    let shown = orca(
        &harness,
        &[
            "orchestration",
            "worker-show",
            "--dispatch",
            &dispatch,
            "--json",
        ],
    )?;
    assert_eq!(shown["state"], "running", "{shown}");

    // Now the process really ends. The earlier escalation must not hide the
    // exit: the Dispatch fails and the Task returns to `ready`.
    std::fs::write(harness.data_dir().join("fake-exit"), "")?;
    let failed = wait_worker_state(&harness, &dispatch, &["failed"], Duration::from_secs(25))?;
    assert_eq!(failed["state"], "failed", "{failed}");
    assert_eq!(task_status(&harness, &fixture, &task)?, "ready");
    Ok(())
}

#[test]
fn tc09e_a_worker_waiting_on_its_question_is_not_escalated() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let node = harness.cli().node.clone();
    let js = harness.cli().js.clone();
    let fakes = install_agent(harness.data_dir(), &node, &js, "ask-idle")?;
    spawn_runtime(&mut harness, &fakes)?;
    let fixture = fixture(&harness)?;
    run_create(&harness, &fixture, "wait on a question")?;
    let task = task_create(&harness, &fixture, "Ask, then go quiet.", "Waiting")?;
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

    // Wait until the question lands, so the idle turn that follows is the one
    // the monitor must leave alone.
    wait_until(Duration::from_secs(20), || {
        let checked = orca(
            &harness,
            &[
                "orchestration",
                "check",
                "--terminal",
                &fixture.coordinator,
                "--peek",
                "--json",
            ],
        )?;
        let asked = checked["messages"]
            .as_array()
            .is_some_and(|messages| messages.iter().any(|message| message["type"] == "question"));
        Ok(asked.then_some(checked))
    })?;
    std::thread::sleep(Duration::from_secs(5));
    // The Stop hook landed: the worker really is idle, waiting on its answer.
    let agents = raw(&harness, "agent.list", json!({}), contract())?
        .map_err(|error| anyhow::anyhow!("agent.list failed: {error}"))?;
    assert!(
        agents["agents"].as_array().is_some_and(
            |agents| !agents.is_empty() && agents.iter().all(|agent| agent["state"] == "idle")
        ),
        "{agents}"
    );
    assert_eq!(escalations_for(&harness, &fixture, &dispatch)?, 0);
    let shown = orca(
        &harness,
        &[
            "orchestration",
            "worker-show",
            "--dispatch",
            &dispatch,
            "--json",
        ],
    )?;
    assert_eq!(shown["state"], "running", "{shown}");
    Ok(())
}

// ---------------------------------------------------------------------------
// TC-09f: worker_done is bound to its assignee, and a replay writes nothing
// ---------------------------------------------------------------------------

#[test]
fn tc09f_worker_done_is_bound_to_the_assignee_and_replayed_without_writes() -> Result<()> {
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
    run_create(&harness, &fixture, "verify a report")?;
    let task = task_create(
        &harness,
        &fixture,
        "Report from the right terminal.",
        "Report",
    )?;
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
    let shown = orca(
        &harness,
        &[
            "orchestration",
            "worker-show",
            "--dispatch",
            &dispatch,
            "--json",
        ],
    )?;
    let handle = string_at(&shown, "/terminal")?.to_owned();

    let report = json!({ "taskId": task, "dispatchId": dispatch, "outcome": "succeeded" });
    let send = |from: &str, extra: Value| -> Result<Value> {
        let mut params = json!({ "from": from, "type": "worker_done", "payload": report });
        if let Value::Object(extra) = extra {
            for (key, value) in extra {
                params[key] = value;
            }
        }
        raw(&harness, "orchestration.send", params, contract())?
            .map_err(|error| anyhow::anyhow!("send failed: {error}"))
    };

    let pane_key = pane_key_for(&harness, &handle)?;

    // A different terminal cannot report for the assignee.
    let wrong_sender = send(&fixture.coordinator, json!({}))?;
    assert_eq!(
        wrong_sender["lifecycle"]["action"], "rejected",
        "{wrong_sender}"
    );
    assert_eq!(wrong_sender["lifecycle"]["code"], "sender_not_assignee");

    // The assignee handle alone is public in worker-list, so it is not proof:
    // with no sender pane key the report is refused (the live forgery).
    let forged = send(&handle, json!({}))?;
    assert_eq!(forged["lifecycle"]["action"], "rejected", "{forged}");
    assert_eq!(forged["lifecycle"]["code"], "sender_not_assignee");
    assert!(
        !forged["lifecycle"]["reason"]
            .as_str()
            .unwrap_or_default()
            .contains(&pane_key),
        "the rejection must not echo the assignee pane key: {forged}"
    );

    // The assignee handle with the wrong pane is refused too.
    let wrong_pane = send(&handle, json!({ "senderPaneKey": "pane-not-this-worker" }))?;
    assert_eq!(
        wrong_pane["lifecycle"]["action"], "rejected",
        "{wrong_pane}"
    );
    assert_eq!(wrong_pane["lifecycle"]["code"], "sender_not_assignee");

    // A malformed report is rejected before any lookup.
    let mut invalid = json!({ "from": handle, "type": "worker_done", "payload": report });
    invalid["payload"] = json!({ "taskId": task, "dispatchId": dispatch, "outcome": "done" });
    let invalid = raw(&harness, "orchestration.send", invalid, contract())?
        .map_err(|error| anyhow::anyhow!("send failed: {error}"))?;
    assert_eq!(invalid["lifecycle"]["code"], "invalid_outcome");

    // The assignee settles it when it proves its pane.
    let proof = json!({ "senderPaneKey": pane_key.clone() });
    let settled = send(&handle, proof.clone())?;
    assert_eq!(settled["lifecycle"]["action"], "settled", "{settled}");
    assert_eq!(settled["lifecycle"]["outcome"], "succeeded");
    assert_eq!(settled["lifecycle"]["duplicate"], false);

    // The same report again is a no-op, not an error.
    let duplicate = send(&handle, proof.clone())?;
    assert_eq!(duplicate["lifecycle"]["action"], "settled", "{duplicate}");
    assert_eq!(duplicate["lifecycle"]["duplicate"], true);

    // Only one worker_done message exists, so the replay wrote nothing.
    let checked = orca(
        &harness,
        &[
            "orchestration",
            "check",
            "--terminal",
            &fixture.coordinator,
            "--peek",
            "--json",
        ],
    )?;
    let count = checked["messages"]
        .as_array()
        .map(|messages| {
            messages
                .iter()
                .filter(|message| {
                    message["type"] == "worker_done" && message_mentions(message, &dispatch)
                })
                .count()
        })
        .unwrap_or(0);
    assert_eq!(count, 1, "{checked}");

    // A settled mailbox is not a target: mail there would never be read.
    let inactive = raw(
        &harness,
        "orchestration.send",
        json!({
            "from": fixture.coordinator,
            "to": format!("dispatch:{dispatch}"),
            "subject": "late",
            "body": "hello?",
        }),
        contract(),
    )?
    .err()
    .context("send to a settled dispatch must fail")?;
    assert_eq!(inactive["code"], "dispatch_inactive", "{inactive}");

    let missing = raw(
        &harness,
        "orchestration.send",
        json!({
            "from": fixture.coordinator,
            "to": "dispatch:dispatch_missing",
            "subject": "late",
            "body": "hello?",
        }),
        contract(),
    )?
    .err()
    .context("send to a missing dispatch must fail")?;
    assert_eq!(missing["code"], "dispatch_not_found", "{missing}");

    // Releasing a settled worker closes it; a late repeat of the same report is
    // still the same settlement, not `inactive_dispatch`.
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
    let after_release = send(&handle, proof)?;
    assert_eq!(
        after_release["lifecycle"]["action"], "settled",
        "{after_release}"
    );
    assert_eq!(after_release["lifecycle"]["duplicate"], true);
    Ok(())
}

// ---------------------------------------------------------------------------
// TC-09p: a duplicate worker_done is a receipt the stock CLI can print
// ---------------------------------------------------------------------------

/// Send a `worker_done` through the stock CLI, the way a worker's shell does.
fn cli_worker_done(
    harness: &Harness,
    task: &str,
    dispatch: &str,
    from: &str,
    pane_key: &str,
) -> Result<orca_conformance::harness::CliOutput> {
    let args: Vec<String> = [
        "orchestration",
        "send",
        "--from",
        from,
        "--type",
        "worker_done",
        "--subject",
        "done",
        "--body",
        "did it.",
        "--task-id",
        task,
        "--dispatch-id",
        dispatch,
        "--outcome",
        "succeeded",
        "--json",
    ]
    .iter()
    .map(|arg| (*arg).to_owned())
    .collect();
    harness.run_cli_with_env(&args, &[("ORCA_PANE_KEY".to_string(), pane_key.to_owned())])
}

#[test]
fn tc09p_a_duplicate_worker_done_is_a_receipt_the_cli_can_print() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let node = harness.cli().node.clone();
    let js = harness.cli().js.clone();
    let fakes = install_agent(harness.data_dir(), &node, &js, "idle")?;
    spawn_runtime(&mut harness, &fakes)?;
    let fixture = fixture(&harness)?;
    run_create(&harness, &fixture, "duplicate receipts")?;
    let task = task_create(&harness, &fixture, "Report twice.", "Duplicate")?;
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
    let shown = orca(
        &harness,
        &[
            "orchestration",
            "worker-show",
            "--dispatch",
            &dispatch,
            "--json",
        ],
    )?;
    let handle = string_at(&shown, "/terminal")?.to_owned();
    let pane_key = pane_key_for(&harness, &handle)?;

    let first = cli_worker_done(&harness, &task, &dispatch, &handle, &pane_key)?;
    assert!(
        first.status.success(),
        "the first worker_done must exit 0: stdout {} stderr {}",
        first.stdout,
        first.stderr
    );
    let first = first.json()?;
    assert_eq!(first["ok"], true, "{first}");
    // The stock formatter flattens the receipt: `lifecycle` is the action and
    // `messageId` the id of the stored message. It throws when the receipt has
    // no `message`, `relay` or `messages`.
    assert_eq!(first["result"]["lifecycle"], "settled", "{first}");
    let message_id = first["result"]["messageId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .context("the receipt has no messageId")?
        .to_owned();

    // A duplicate before the release must also exit 0 and name the original
    // message: the stock formatter needs `message.id` and throws without it.
    let before = cli_worker_done(&harness, &task, &dispatch, &handle, &pane_key)?;
    assert!(
        before.status.success(),
        "a duplicate before release must exit 0: stdout {} stderr {}",
        before.stdout,
        before.stderr
    );
    let before = before.json()?;
    assert_eq!(before["ok"], true, "{before}");
    assert_eq!(before["result"]["lifecycle"], "settled", "{before}");
    assert_eq!(
        before["result"]["messageId"],
        message_id.as_str(),
        "{before}"
    );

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

    // After the release the terminal row is gone; the stored assignee pane key
    // still proves the sender, so the replay is the same duplicate receipt.
    let after = cli_worker_done(&harness, &task, &dispatch, &handle, &pane_key)?;
    assert!(
        after.status.success(),
        "a duplicate after release must exit 0: stdout {} stderr {}",
        after.stdout,
        after.stderr
    );
    let after = after.json()?;
    assert_eq!(after["ok"], true, "{after}");
    assert_eq!(after["result"]["lifecycle"], "settled", "{after}");
    assert_eq!(after["result"]["messageId"], message_id.as_str(), "{after}");

    // The duplicate did not re-apply the report: the task is still completed.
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
    let status = tasks["tasks"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["id"] == task.as_str()))
        .and_then(|row| row["status"].as_str());
    assert_eq!(status, Some("completed"), "{tasks}");
    Ok(())
}

// ---------------------------------------------------------------------------
// TC-09q: a report from the public handle alone is refused once the row is gone
// ---------------------------------------------------------------------------

#[test]
fn tc09q_a_report_from_the_handle_alone_is_refused_without_the_terminal_row() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let node = harness.cli().node.clone();
    let js = harness.cli().js.clone();
    let fakes = install_agent(harness.data_dir(), &node, &js, "idle")?;
    spawn_runtime(&mut harness, &fakes)?;
    let fixture = fixture(&harness)?;
    run_create(&harness, &fixture, "stored pane key")?;
    let task = task_create(&harness, &fixture, "Bind to the stored key.", "Bind")?;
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
    let shown = orca(
        &harness,
        &[
            "orchestration",
            "worker-show",
            "--dispatch",
            &dispatch,
            "--json",
        ],
    )?;
    let handle = string_at(&shown, "/terminal")?.to_owned();
    // Wait for the fake to carry the pane key, then remove the terminal row.
    let _ = pane_key_for(&harness, &handle)?;
    let _ = orca(
        &harness,
        &["terminal", "close", "--terminal", &handle, "--json"],
    )?;
    let listed = orca(&harness, &["terminal", "list", "--json"])?;
    assert!(
        !listed["terminals"]
            .as_array()
            .map(|rows| rows.iter().any(|row| row["handle"] == handle.as_str()))
            .unwrap_or(false),
        "the assignee row must be gone before the report: {listed}"
    );

    // `from` is public in worker-list, and the old fallback would accept it
    // now that the terminal row is gone. The stored pane key has no fallback.
    let sent = raw(
        &harness,
        "orchestration.send",
        json!({
            "from": handle,
            "type": "worker_done",
            "payload": {"taskId": task, "dispatchId": dispatch, "outcome": "succeeded"},
        }),
        contract(),
    )?
    .map_err(|error| anyhow::anyhow!("send failed: {error}"))?;
    assert_eq!(sent["lifecycle"]["action"], "rejected", "{sent}");
    assert_eq!(sent["lifecycle"]["code"], "sender_not_assignee", "{sent}");

    // An empty, whitespace-only or explicitly null sender pane key is no proof
    // either, even with the assignee's public handle. Each must fail closed
    // rather than fall back to `from`.
    for (label, pane) in [
        ("empty", json!("")),
        ("whitespace-only", json!("   ")),
        ("null", Value::Null),
    ] {
        let refused = raw(
            &harness,
            "orchestration.send",
            json!({
                "from": handle,
                "type": "worker_done",
                "payload": {"taskId": task, "dispatchId": dispatch, "outcome": "succeeded"},
                "senderPaneKey": pane,
            }),
            contract(),
        )?
        .map_err(|error| anyhow::anyhow!("{label} send failed: {error}"))?;
        assert_eq!(
            refused["lifecycle"]["action"], "rejected",
            "{label}: {refused}"
        );
        assert_eq!(
            refused["lifecycle"]["code"], "sender_not_assignee",
            "{label}: {refused}"
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// TC-09g: release closes only a settled, unkept worker
// ---------------------------------------------------------------------------

#[test]
fn tc09g_release_respects_keep_open_and_settlement() -> Result<()> {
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
    run_create(&harness, &fixture, "release housekeeping")?;

    let start = |keep_open: bool, spec: &str| -> Result<(String, Value)> {
        let task = task_create(&harness, &fixture, spec, "Release")?;
        let worktree = format!("id:{}", fixture.worktree_id);
        let mut args = vec![
            "orchestration",
            "worker-start",
            "--task",
            &task,
            "--agent",
            "claude",
            "--worktree",
            &worktree,
            "--from",
            &fixture.coordinator,
            "--timeout-ms",
            "30000",
        ];
        if keep_open {
            args.push("--keep-open");
        }
        args.push("--json");
        let started = orca(&harness, &args)?;
        Ok((string_at(&started, "/dispatchId")?.to_owned(), started))
    };
    let settle = |dispatch: &str| -> Result<()> {
        wait_until(Duration::from_secs(30), || {
            let value = orca(
                &harness,
                &[
                    "orchestration",
                    "worker-show",
                    "--dispatch",
                    dispatch,
                    "--json",
                ],
            )?;
            Ok((value["state"] == "completed").then_some(value))
        })?;
        Ok(())
    };

    // Kept open only defers the close: release is the user's "done with this
    // chat", and stock's retain is `user_requested`, not the tab-level
    // `user_kept`, so a settled kept worker releases like any other.
    let (kept, _) = start(true, "Keep me open.")?;
    settle(&kept)?;
    let released = orca(
        &harness,
        &[
            "orchestration",
            "worker-release",
            "--dispatch",
            &kept,
            "--json",
        ],
    )?;
    assert_eq!(released["state"], "released", "{released}");
    assert_eq!(
        released["processAction"], "closed_agent_terminal",
        "{released}"
    );
    let shown = orca(
        &harness,
        &[
            "orchestration",
            "worker-show",
            "--dispatch",
            &kept,
            "--json",
        ],
    )?;
    assert_eq!(shown["terminalState"], "released", "{shown}");

    // A second release is a no-op, not another close.
    let again = orca(
        &harness,
        &[
            "orchestration",
            "worker-release",
            "--dispatch",
            &kept,
            "--json",
        ],
    )?;
    assert_eq!(again["state"], "already_released", "{again}");

    // An unkept worker releases the same way.
    let (plain, _) = start(false, "Close me.")?;
    // An existing worktree is not kept open by default; only --keep-open asks.
    let shown = orca(
        &harness,
        &[
            "orchestration",
            "worker-show",
            "--dispatch",
            &plain,
            "--json",
        ],
    )?;
    assert_eq!(shown["terminalState"], "active", "{shown}");
    settle(&plain)?;
    let released = orca(
        &harness,
        &[
            "orchestration",
            "worker-release",
            "--dispatch",
            &plain,
            "--json",
        ],
    )?;
    assert_eq!(released["state"], "released", "{released}");

    // An unknown Dispatch is not silently accepted.
    assert_eq!(
        orca_error(
            &harness,
            &[
                "orchestration",
                "worker-release",
                "--dispatch",
                "dispatch_missing",
                "--json",
            ],
        )?,
        "dispatch_not_found",
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// TC-09i: a Task with another live Dispatch refuses the first report
// ---------------------------------------------------------------------------

#[test]
fn tc09i_a_task_with_another_active_dispatch_refuses_a_report() -> Result<()> {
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
    run_create(&harness, &fixture, "two dispatches")?;
    let task = task_create(&harness, &fixture, "Two workers, one task.", "Twice")?;
    let worktree = format!("id:{}", fixture.worktree_id);
    let start = |from: &str| -> Result<(String, String)> {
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
                &worktree,
                "--from",
                from,
                "--timeout-ms",
                "30000",
                "--json",
            ],
        )?;
        let dispatch = string_at(&started, "/dispatchId")?.to_owned();
        let shown = orca(
            &harness,
            &[
                "orchestration",
                "worker-show",
                "--dispatch",
                &dispatch,
                "--json",
            ],
        )?;
        Ok((dispatch, string_at(&shown, "/terminal")?.to_owned()))
    };
    let (first, first_handle) = start(&fixture.coordinator)?;
    let (second, _) = start(&fixture.coordinator)?;
    assert_ne!(first, second);
    let first_pane = pane_key_for(&harness, &first_handle)?;

    // The older Dispatch reports while the newer one is still live, so the
    // Task already has an active supervised Dispatch. Stock refuses the report.
    let rejected = raw(
        &harness,
        "orchestration.send",
        json!({
            "from": first_handle,
            "senderPaneKey": first_pane,
            "type": "worker_done",
            "payload": {
                "taskId": task,
                "dispatchId": first,
                "outcome": "succeeded",
            },
        }),
        contract(),
    )?
    .map_err(|error| anyhow::anyhow!("send failed: {error}"))?;
    assert_eq!(rejected["lifecycle"]["action"], "rejected", "{rejected}");
    assert_eq!(rejected["lifecycle"]["code"], "inactive_dispatch");
    assert!(
        rejected["lifecycle"]["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains(&second)),
        "the refusal must name the live Dispatch: {rejected}"
    );

    // The refusal wrote nothing: the older Dispatch is still running.
    let shown = orca(
        &harness,
        &[
            "orchestration",
            "worker-show",
            "--dispatch",
            &first,
            "--json",
        ],
    )?;
    assert_eq!(shown["state"], "running", "{shown}");
    assert_eq!(task_status(&harness, &fixture, &task)?, "dispatched");
    Ok(())
}

// ---------------------------------------------------------------------------
// TC-09h: the wake line reaches an agent terminal but never a shell
// ---------------------------------------------------------------------------

#[test]
fn tc09h_a_wake_line_reaches_agents_but_never_a_shell() -> Result<()> {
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
    let run = run_create(&harness, &fixture, "wake lines")?;

    // An agent terminal with no Dispatch is a coordinator the monitor may wake.
    let agent = orca(
        &harness,
        &[
            "terminal",
            "create",
            "--worktree",
            &format!("id:{}", fixture.worktree_id),
            "--command",
            &fakes.join("claude").display().to_string(),
            "--json",
        ],
    )?;
    let agent_handle = string_at(&agent, "/terminal/handle")?.to_owned();
    wait_until(Duration::from_secs(20), || {
        let read = orca(
            &harness,
            &["terminal", "read", "--terminal", &agent_handle, "--json"],
        )?;
        let ready = read["output"]
            .as_str()
            .is_some_and(|output| output.contains("FAKE-AGENT claude ready"));
        Ok(ready.then_some(read))
    })?;

    let send = |to: &str| -> Result<()> {
        orca(
            &harness,
            &[
                "orchestration",
                "send",
                "--from",
                &fixture.coordinator,
                "--to",
                to,
                "--run",
                &run,
                "--subject",
                "wake",
                "--body",
                "check in",
                "--json",
            ],
        )?;
        Ok(())
    };
    let expected = format!(
        "You have 1 orchestration message. Run `orca orchestration check --terminal {agent_handle}`."
    );
    send(&agent_handle)?;
    wait_until(Duration::from_secs(20), || {
        let read = orca(
            &harness,
            &["terminal", "read", "--terminal", &agent_handle, "--json"],
        )?;
        let woke = read["output"]
            .as_str()
            .is_some_and(|output| output.contains(expected.as_str()));
        Ok(woke.then_some(read))
    })?;

    // A plain shell is never written to: the line is a command there.
    send(&fixture.coordinator)?;
    std::thread::sleep(Duration::from_secs(2));
    let read = orca(
        &harness,
        &[
            "terminal",
            "read",
            "--terminal",
            &fixture.coordinator,
            "--json",
        ],
    )?;
    assert!(
        !read.to_string().contains("orchestration message"),
        "a shell must not be woken with a command line: {read}"
    );
    Ok(())
}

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

    // The same id under a different method is a mismatch, not a replay.
    let mismatch = raw(
        &harness,
        "orchestration.taskCreate",
        json!({ "spec": "other", "taskTitle": "Other", "from": fixture.coordinator }),
        extra,
    )?
    .err()
    .context("a different method under a used request id must fail")?;
    assert_eq!(mismatch["code"], "request_mismatch", "{mismatch}");

    // A worker-start replay keeps its stored result: the stock CLI's
    // --retry-request must print the same Dispatch, not a null or a second agent.
    run_create(&harness, &fixture, "replay a start")?;
    let task = task_create(&harness, &fixture, "Start once.", "Replay")?;
    let worktree = format!("id:{}", fixture.worktree_id);
    let request = "3f1c2b7e-3a41-4c8e-9f2d-0a1b2c3d4e5f";
    let start = || -> Result<Value> {
        orca(
            &harness,
            &[
                "orchestration",
                "worker-start",
                "--task",
                &task,
                "--agent",
                "claude",
                "--worktree",
                &worktree,
                "--from",
                &fixture.coordinator,
                "--timeout-ms",
                "30000",
                "--retry-request",
                request,
                "--json",
            ],
        )
    };
    let first = start()?;
    let second = start()?;
    assert_eq!(second["dispatchId"], first["dispatchId"], "{second}");
    assert_eq!(second["state"], "ready", "{second}");
    let listed = orca(&harness, &["orchestration", "worker-list", "--json"])?;
    let started = listed["workers"]
        .as_array()
        .map(|workers| {
            workers
                .iter()
                .filter(|worker| worker["taskId"] == task.as_str())
                .count()
        })
        .unwrap_or(0);
    assert_eq!(
        started, 1,
        "a replay must not launch a second worker: {listed}"
    );

    // A different Task under the same request id is a mismatch, not a replay:
    // no second worker may launch from a reused id.
    let other_task = task_create(&harness, &fixture, "A different task.", "Other")?;
    let mut reused = contract();
    reused["orchestrationRequestId"] = json!(request);
    let param_mismatch = raw(
        &harness,
        "orchestration.workerStart",
        json!({
            "task": other_task,
            "agent": "claude",
            "worktree": worktree,
            "from": fixture.coordinator,
        }),
        reused,
    )?
    .err()
    .context("the same request id with different params must fail")?;
    assert_eq!(
        param_mismatch["code"], "request_mismatch",
        "{param_mismatch}"
    );
    let listed = orca(&harness, &["orchestration", "worker-list", "--json"])?;
    assert_eq!(
        listed["workers"].as_array().map(Vec::len),
        Some(1),
        "the mismatched request must launch nothing: {listed}"
    );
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

    // A keep-open worker is retained for the user: a live kept worker cannot be
    // released, and the terminal stays open instead of being closed.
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
    // Release is post-completion cleanup: a worker that is still running is
    // refused, and its terminal is left alone.
    assert_eq!(
        orca_error(
            &harness,
            &[
                "orchestration",
                "worker-release",
                "--dispatch",
                &kept_dispatch,
                "--json",
            ],
        )?,
        "dispatch_inactive",
    );
    let live = orca(
        &harness,
        &[
            "orchestration",
            "worker-show",
            "--dispatch",
            &kept_dispatch,
            "--json",
        ],
    )?;
    assert_eq!(live["state"], "running", "{live}");
    // A retained worker is still the runtime's to cancel: stop ends it.
    let stopped_kept = orca(
        &harness,
        &[
            "orchestration",
            "worker-stop",
            "--dispatch",
            &kept_dispatch,
            "--json",
        ],
    )?;
    assert_eq!(stopped_kept["state"], "stopped", "{stopped_kept}");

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

// ---------------------------------------------------------------------------
// Auto-release (stock's `auto_release_at = settle + 2 min`)
// ---------------------------------------------------------------------------

/// Point the runtime at a config with a short auto-release delay.
fn auto_release_args(harness: &Harness, seconds: u64) -> Result<(PathBuf, String)> {
    let path = harness.data_dir().join("auto-release.toml");
    std::fs::write(
        &path,
        format!("[server]\nauto_release_seconds = {seconds}\n"),
    )?;
    let text = path.display().to_string();
    Ok((path, text))
}

/// Start a fake worker on the fixture's existing worktree.
fn start_worker(
    harness: &Harness,
    fixture: &Fixture,
    spec: &str,
    keep_open: bool,
) -> Result<String> {
    let task = task_create(harness, fixture, spec, "Auto release")?;
    let worktree = format!("id:{}", fixture.worktree_id);
    let mut args = vec![
        "orchestration",
        "worker-start",
        "--task",
        &task,
        "--agent",
        "claude",
        "--worktree",
        &worktree,
        "--from",
        &fixture.coordinator,
        "--timeout-ms",
        "30000",
    ];
    if keep_open {
        args.push("--keep-open");
    }
    args.push("--json");
    let started = orca(harness, &args)?;
    Ok(string_at(&started, "/dispatchId")?.to_owned())
}

fn wait_worker_state(
    harness: &Harness,
    dispatch: &str,
    states: &[&str],
    timeout: Duration,
) -> Result<Value> {
    wait_until(timeout, || {
        let value = orca(
            harness,
            &[
                "orchestration",
                "worker-show",
                "--dispatch",
                dispatch,
                "--json",
            ],
        )?;
        Ok(states
            .contains(&value["state"].as_str().unwrap_or_default())
            .then_some(value))
    })
}

#[test]
fn tc09j_auto_release_closes_a_settled_worker() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let node = harness.cli().node.clone();
    let js = harness.cli().js.clone();
    let fakes = install_agent(harness.data_dir(), &node, &js, "done")?;
    let (_config, config_path) = auto_release_args(&harness, 2)?;
    spawn_runtime_with_args(&mut harness, &fakes, &["--config", &config_path])?;
    let fixture = fixture(&harness)?;
    run_create(&harness, &fixture, "auto release")?;
    let dispatch = start_worker(&harness, &fixture, "Finish, then be closed.", false)?;

    // Record the terminal and its child before the release removes the row.
    let shown = orca(
        &harness,
        &[
            "orchestration",
            "worker-show",
            "--dispatch",
            &dispatch,
            "--json",
        ],
    )?;
    let handle = string_at(&shown, "/terminal")?.to_owned();
    let terminal = orca(
        &harness,
        &["terminal", "show", "--terminal", &handle, "--json"],
    )?;
    let pid = terminal["terminal"]["pid"]
        .as_u64()
        .with_context(|| format!("terminal show returned no pid: {terminal}"))?;

    // Settles first, then its terminal is closed without a worker-release.
    let shown = wait_worker_state(&harness, &dispatch, &["released"], Duration::from_secs(20))?;
    assert_eq!(shown["state"], "released", "{shown}");
    assert_eq!(shown["terminalState"], "released", "{shown}");

    // Auto-release removes the terminal row and its child process, not just
    // the dispatch state.
    let listed = orca(&harness, &["terminal", "list", "--json"])?;
    assert!(
        !listed["terminals"]
            .as_array()
            .map(|rows| rows.iter().any(|row| row["handle"] == handle.as_str()))
            .unwrap_or(false),
        "the released worker's terminal row must be gone: {listed}"
    );
    let alive = kill(Pid::from_raw(pid as i32), None).is_ok();
    assert!(
        !alive,
        "the released worker's child process {pid} must have exited"
    );
    Ok(())
}

#[test]
fn tc09k_keep_open_skips_auto_release() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let node = harness.cli().node.clone();
    let js = harness.cli().js.clone();
    let fakes = install_agent(harness.data_dir(), &node, &js, "done")?;
    let (_config, config_path) = auto_release_args(&harness, 2)?;
    spawn_runtime_with_args(&mut harness, &fakes, &["--config", &config_path])?;
    let fixture = fixture(&harness)?;
    run_create(&harness, &fixture, "keep open")?;
    let dispatch = start_worker(&harness, &fixture, "Stay open for the user.", true)?;

    wait_worker_state(&harness, &dispatch, &["completed"], Duration::from_secs(20))?;
    // Twice the deadline later it is still retained, not closed.
    std::thread::sleep(Duration::from_secs(5));
    let shown = wait_worker_state(&harness, &dispatch, &["completed"], Duration::from_secs(1))?;
    assert_eq!(shown["state"], "completed", "{shown}");
    assert_eq!(shown["terminalState"], "retained", "{shown}");
    assert_eq!(shown["autoReleaseAt"], Value::Null, "{shown}");
    Ok(())
}

#[test]
fn tc09l_retain_after_settle_cancels_auto_release() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let node = harness.cli().node.clone();
    let js = harness.cli().js.clone();
    let fakes = install_agent(harness.data_dir(), &node, &js, "done")?;
    let (_config, config_path) = auto_release_args(&harness, 5)?;
    spawn_runtime_with_args(&mut harness, &fakes, &["--config", &config_path])?;
    let fixture = fixture(&harness)?;
    run_create(&harness, &fixture, "retain")?;
    let dispatch = start_worker(&harness, &fixture, "Retain me after settling.", false)?;

    let shown = wait_worker_state(&harness, &dispatch, &["completed"], Duration::from_secs(20))?;
    assert_ne!(shown["autoReleaseAt"], Value::Null, "{shown}");
    let retained = orca(
        &harness,
        &[
            "orchestration",
            "worker-retain",
            "--dispatch",
            &dispatch,
            "--json",
        ],
    )?;
    assert_eq!(retained["state"], "retained", "{retained}");

    // Past the original deadline, the retained worker stays open.
    std::thread::sleep(Duration::from_secs(7));
    let shown = wait_worker_state(&harness, &dispatch, &["completed"], Duration::from_secs(1))?;
    assert_eq!(shown["state"], "completed", "{shown}");
    assert_eq!(shown["terminalState"], "retained", "{shown}");
    Ok(())
}

#[test]
fn tc09m_auto_release_survives_a_runtime_restart() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let node = harness.cli().node.clone();
    let js = harness.cli().js.clone();
    let fakes = install_agent(harness.data_dir(), &node, &js, "done")?;
    let (_config, config_path) = auto_release_args(&harness, 6)?;
    spawn_runtime_with_args(&mut harness, &fakes, &["--config", &config_path])?;
    let fixture = fixture(&harness)?;
    run_create(&harness, &fixture, "restart release")?;
    let dispatch = start_worker(&harness, &fixture, "Survive a restart.", false)?;
    wait_worker_state(&harness, &dispatch, &["completed"], Duration::from_secs(20))?;

    // Restart before the persisted deadline; the new monitor must still honour it.
    harness.stop_runtime();
    spawn_runtime_with_args(&mut harness, &fakes, &["--config", &config_path])?;
    let shown = wait_worker_state(&harness, &dispatch, &["released"], Duration::from_secs(25))?;
    assert_eq!(shown["state"], "released", "{shown}");
    assert_eq!(shown["terminalState"], "released", "{shown}");
    Ok(())
}
