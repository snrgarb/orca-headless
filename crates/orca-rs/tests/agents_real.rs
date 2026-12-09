//! Agent-family tests against the real `orca-rs serve` and `orca-ptyd`.
//!
//! No real agent is ever started. Each test puts small fake `claude`, `codex`
//! and `opencode` executables first on the runtime's `PATH`. The fakes print a
//! banner, report hook events to the runtime, read stdin and exit on request,
//! which is enough to exercise launch, status, read and re-attach.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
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
// Runtime, daemon and fake agents
// ---------------------------------------------------------------------------

fn spawn_runtime(harness: &mut Harness, path_with_fakes: &Path) -> Result<()> {
    spawn_runtime_with_home(harness, path_with_fakes, None)
}

/// Like [`spawn_runtime`], but the runtime (and every PTY it starts) sees
/// `home` as `HOME` instead of the harness data dir. Used to prove an agent
/// launched by the runtime still resolves its own config under its real HOME.
fn spawn_runtime_with_home(
    harness: &mut Harness,
    path_with_fakes: &Path,
    home: Option<&Path>,
) -> Result<()> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_orca-rs"));
    command.arg("serve");
    let ptyd = Path::new(env!("CARGO_BIN_EXE_orca-rs")).with_file_name("orca-ptyd");
    let mut env = vec![(
        "PATH".to_string(),
        format!("{}:/usr/bin:/bin", path_with_fakes.display()),
    )];
    if ptyd.is_file() {
        env.push(("ORCA_PTYD_BIN".to_string(), ptyd.display().to_string()));
    }
    if let Some(home) = home {
        env.push(("HOME".to_string(), home.display().to_string()));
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

/// The fake agent. It reports the status sequence a real agent produces:
/// start, prompt, tool use, then a stop with the assistant's last message.
const FAKE_AGENT: &str = r#"#!/bin/sh
# A fake Phase-1 agent for orca-rs tests. Never a real agent binary.
# `--version` is the one probe the runtime makes outside a PTY; answer it, then
# exit so the opencode version detection is quick and deterministic.
case "${1:-}" in
  --version|-v) echo "2.4.2"; exit 0 ;;
esac

name="${ORCA_AGENT_HOOK_AGENT:-fake}"
banner="FAKE-AGENT $name ready"
echo "$banner"

# Report the config/credential path this agent resolved from its own HOME, so a
# test can prove the launch did not move the agent's config root. The variables
# are honoured exactly as the real agents honour them; the populated-HOME test
# fails if a regression starts setting one.
probe_config() {
  case "$name" in
    claude) path="${CLAUDE_CONFIG_DIR:-$HOME/.claude}/.credentials.json" ;;
    codex) path="${CODEX_HOME:-$HOME/.codex}/auth.json" ;;
    opencode) path="${XDG_DATA_HOME:-$HOME/.local/share}/opencode/state.json" ;;
    *) return 0 ;;
  esac
  if [ -f "$path" ]; then
    echo "FAKE-CONFIG $name path=$path contents=$(cat "$path")"
  else
    echo "FAKE-CONFIG $name path=$path missing"
  fi
}
probe_config

# `--silent-hooks` makes the fake behave like an agent the runtime has no hook
# wiring for (codex): it prints, then goes quiet without reporting anything.
silent=""
for arg in "$@"; do
  if [ "$arg" = "--silent-hooks" ]; then silent=1; fi
done

post_hook() {
  payload="$1"
  [ -z "${silent:-}" ] || return 0
  [ -n "${ORCA_AGENT_HOOK_PORT:-}" ] || return 0
  curl -sS -X POST "http://127.0.0.1:${ORCA_AGENT_HOOK_PORT}/hook/${name}" \
    --connect-timeout 0.5 --max-time 2 \
    -H "Content-Type: application/x-www-form-urlencoded" \
    -H "X-Orca-Agent-Hook-Token: ${ORCA_AGENT_HOOK_TOKEN:-}" \
    --data-urlencode "paneKey=${ORCA_PANE_KEY:-}" \
    --data-urlencode "tabId=${ORCA_TAB_ID:-}" \
    --data-urlencode "launchToken=${ORCA_AGENT_LAUNCH_TOKEN:-}" \
    --data-urlencode "worktreeId=${ORCA_WORKTREE_ID:-}" \
    --data-urlencode "payload=$payload" >/dev/null 2>&1 || :
}

post_hook "{\"hook_event_name\":\"SessionStart\",\"session_id\":\"prov-${name}\",\"transcript_path\":\"/tmp/fake-${name}.jsonl\"}"
post_hook "{\"hook_event_name\":\"UserPromptSubmit\",\"prompt\":\"hello from $name\"}"
post_hook "{\"hook_event_name\":\"PreToolUse\",\"tool_name\":\"Bash\"}"
sleep "${FAKE_AGENT_WORK_SECONDS:-3}"
post_hook "{\"hook_event_name\":\"Stop\",\"last_assistant_message\":\"$name finished its turn\"}"

while IFS= read -r line; do
  echo "fake read: $line"
  if [ "$line" = "exit" ]; then
    post_hook "{\"hook_event_name\":\"SessionEnd\"}"
    break
  fi
  # Report idle immediately after input, the way a fast agent finishes a turn.
  # This is the shape that used to race `terminal send`'s working mark.
  post_hook "{\"hook_event_name\":\"Stop\",\"last_assistant_message\":\"$name finished after input\"}"
done
"#;

fn install_fake_agents(data_dir: &Path) -> Result<PathBuf> {
    let dir = data_dir.join("fake-agents");
    std::fs::create_dir_all(&dir)?;
    for name in ["claude", "codex", "opencode"] {
        let path = dir.join(name);
        std::fs::write(&path, FAKE_AGENT)?;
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
}

fn fixture(harness: &Harness) -> Result<Fixture> {
    let repo_path = harness.data_dir().join("agent-project");
    let repo_text = repo_path.display().to_string();
    init_repo(&repo_path)?;
    orca(harness, &["repo", "add", "--path", &repo_text, "--json"])?;
    let created = orca(
        harness,
        &[
            "worktree",
            "create",
            "--repo",
            "name:agent-project",
            "--name",
            "agents",
            "--json",
        ],
    )?;
    Ok(Fixture {
        worktree_id: string_at(&created, "/worktree/id")?.to_owned(),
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

fn launch_agent(harness: &Harness, fixture: &Fixture, agent: &str) -> Result<Value> {
    orca(
        harness,
        &[
            "agent",
            "launch",
            "--agent",
            agent,
            "--worktree",
            &worktree_arg(fixture),
            "--json",
        ],
    )
}

fn agent_rows(list: &Value) -> Vec<&Value> {
    list["agents"]
        .as_array()
        .map(|rows| rows.iter().collect())
        .unwrap_or_default()
}

fn agent_row<'a>(list: &'a Value, id: &str) -> Option<&'a Value> {
    agent_rows(list)
        .into_iter()
        .find(|row| row["orcaSessionId"].as_str() == Some(id))
}

/// Poll `agent.list` until `id` reports `state`.
fn wait_for_state(harness: &Harness, id: &str, state: &str, timeout: Duration) -> Result<Value> {
    let deadline = Instant::now() + timeout;
    loop {
        let listed = orca(harness, &["agent", "list", "--json"])?;
        let row = agent_row(&listed, id)
            .with_context(|| format!("agent {id} never appeared in {listed}"))?;
        if row["state"].as_str() == Some(state) {
            return Ok(row.clone());
        }
        if Instant::now() > deadline {
            bail!("agent {id} never reached {state:?}; last row: {row}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn terminal_show(harness: &Harness, handle: &str) -> Result<Value> {
    orca(
        harness,
        &["terminal", "show", "--terminal", handle, "--json"],
    )
}

fn terminal_row<'a>(list: &'a Value, handle: &str) -> Option<&'a Value> {
    list["terminals"]
        .as_array()?
        .iter()
        .find(|row| row["handle"].as_str() == Some(handle))
}

// ---------------------------------------------------------------------------
// Raw RPC and loopback hook requests
// ---------------------------------------------------------------------------

fn raw(harness: &Harness, method: &str, params: Option<&Value>) -> Result<Value> {
    let runtime = harness.runtime_file()?;
    let mut frame = json!({
        "id": format!("raw-{method}"),
        "authToken": runtime.auth_token,
        "method": method,
    });
    if let Some(params) = params {
        frame["params"] = params.clone();
    }
    let endpoint = runtime
        .unix_endpoint()
        .context("runtime file has no unix transport")?
        .to_owned();
    let mut stream = UnixStream::connect(&endpoint).context("connect to runtime socket")?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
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
            bail!("{method} failed: {}", reply["error"]);
        }
        return Ok(reply["result"].clone());
    }
}

/// Like [`raw`], but a structured error reply is the expected result.
fn raw_error(harness: &Harness, method: &str, params: &Value) -> Result<Value> {
    let runtime = harness.runtime_file()?;
    let frame = json!({
        "id": format!("raw-{method}"),
        "authToken": runtime.auth_token,
        "method": method,
        "params": params,
    });
    let endpoint = runtime
        .unix_endpoint()
        .context("runtime file has no unix transport")?
        .to_owned();
    let mut stream = UnixStream::connect(&endpoint).context("connect to runtime socket")?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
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
        if reply["ok"] != false {
            bail!("{method} unexpectedly succeeded: {reply}");
        }
        return Ok(reply["error"].clone());
    }
}

/// The endpoint file a launched agent sources, as `(port, token)`.
fn hook_endpoint(harness: &Harness, session_id: &str) -> Result<(String, String)> {
    let path = harness
        .data_dir()
        .join("agent-sessions")
        .join(session_id)
        .join("hook-endpoint.env");
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let mut port = None;
    let mut token = None;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("ORCA_AGENT_HOOK_PORT=") {
            port = Some(value.trim_matches('\'').to_owned());
        }
        if let Some(value) = line.strip_prefix("ORCA_AGENT_HOOK_TOKEN=") {
            token = Some(value.trim_matches('\'').to_owned());
        }
    }
    Ok((
        port.context("endpoint file has no port")?,
        token.context("endpoint file has no token")?,
    ))
}

fn post_hook(port: &str, token: &str, payload: &str) -> Result<u16> {
    let output = Command::new("curl")
        .args([
            "-sS",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            "-X",
            "POST",
            &format!("http://127.0.0.1:{port}/hook/claude"),
            "-H",
            "Content-Type: application/x-www-form-urlencoded",
            "-H",
            &format!("X-Orca-Agent-Hook-Token: {token}"),
            "--data-urlencode",
            &format!("payload={payload}"),
        ])
        .output()
        .context("run curl")?;
    if !output.status.success() {
        bail!(
            "curl failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().parse()?)
}

// ---------------------------------------------------------------------------
// TC-07: fake claude and opencode launch, list and read
// ---------------------------------------------------------------------------

#[test]
fn tc07_fake_agents_report_working_then_idle_and_read_turns() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let fakes = install_fake_agents(harness.data_dir())?;
    spawn_runtime(&mut harness, &fakes)?;
    let fixture = fixture(&harness)?;

    for agent in ["claude", "opencode"] {
        let launched = launch_agent(&harness, &fixture, agent)?;
        assert_eq!(launched["outcome"]["kind"], "terminal", "{launched}");
        assert!(
            launched["outcome"]["handle"]
                .as_str()
                .is_some_and(|handle| handle.starts_with("term_")),
            "{launched}"
        );
        assert_eq!(launched["worktreeId"], fixture.worktree_id.as_str());
        let session_id = string_at(&launched, "/agentSessionId")?.to_owned();

        // The hooks arrive while the fake is still in its tool phase.
        let working = wait_for_state(&harness, &session_id, "working", Duration::from_secs(15))?;
        assert_eq!(working["agent"], agent);
        let idle = wait_for_state(&harness, &session_id, "idle", Duration::from_secs(20))?;
        assert_eq!(
            idle["lastAssistantMessage"],
            format!("{agent} finished its turn")
        );

        let shown = orca(&harness, &["agent", "show", "--id", &session_id, "--json"])?;
        assert_eq!(shown["orcaSessionId"], session_id.as_str());
        assert_eq!(shown["kind"], "terminal");
        assert!(
            shown["places"]
                .as_array()
                .is_some_and(|places| !places.is_empty()),
            "{shown}"
        );

        let read = orca(&harness, &["agent", "read", "--id", &session_id, "--json"])?;
        let entries = read["entries"].as_array().context("entries array")?;
        assert!(
            entries.iter().any(|entry| entry["role"] == "user"
                && entry["text"]
                    .as_str()
                    .is_some_and(|text| text == format!("hello from {agent}"))),
            "{read}"
        );
        assert!(
            entries.iter().any(|entry| entry["role"] == "assistant"
                && entry["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("finished its turn"))),
            "{read}"
        );

        // Rename is the method `chat rename` calls on a terminal session.
        let renamed = raw(
            &harness,
            "agentSession.rename",
            Some(&json!({ "sessionId": session_id, "name": "renamed by test" })),
        )?;
        assert_eq!(renamed["applied"], true);
        let listed = orca(&harness, &["agent", "list", "--json"])?;
        let row = agent_row(&listed, &session_id).context("renamed agent listed")?;
        assert_eq!(row["title"], "renamed by test");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Hook authentication: a token is only good for its own session
// ---------------------------------------------------------------------------

#[test]
fn a_hook_with_a_wrong_token_is_refused() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let fakes = install_fake_agents(harness.data_dir())?;
    spawn_runtime(&mut harness, &fakes)?;
    let fixture = fixture(&harness)?;

    let launched = launch_agent(&harness, &fixture, "claude")?;
    let session_id = string_at(&launched, "/agentSessionId")?.to_owned();
    wait_for_state(&harness, &session_id, "working", Duration::from_secs(15))?;
    let (port, token) = hook_endpoint(&harness, &session_id)?;

    let payload = json!({ "hook_event_name": "PermissionRequest" }).to_string();
    assert_eq!(
        post_hook(&port, "0000000000000000", &payload)?,
        401,
        "a token that names no session must be refused"
    );
    assert_eq!(
        post_hook(&port, &token, &payload)?,
        200,
        "the session's own token must be accepted"
    );

    // The accepted event really did move this session to `waiting`.
    let waiting = wait_for_state(&harness, &session_id, "waiting", Duration::from_secs(10))?;
    assert_eq!(waiting["state"], "waiting");
    Ok(())
}

// ---------------------------------------------------------------------------
// An ended session is not re-registered by a restart
// ---------------------------------------------------------------------------

#[test]
fn an_ended_session_token_stays_unregistered_after_a_restart() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let fakes = install_fake_agents(harness.data_dir())?;
    spawn_runtime(&mut harness, &fakes)?;
    let fixture = fixture(&harness)?;

    // One session ends; one stays live and supplies the new listener's port
    // after the restart.
    let ended = launch_agent(&harness, &fixture, "claude")?;
    let ended_session = string_at(&ended, "/agentSessionId")?.to_owned();
    let ended_handle = string_at(&ended, "/outcome/handle")?.to_owned();
    let live = launch_agent(&harness, &fixture, "claude")?;
    let live_session = string_at(&live, "/agentSessionId")?.to_owned();
    for session in [&ended_session, &live_session] {
        wait_for_state(&harness, session, "idle", Duration::from_secs(25))?;
    }
    let (old_port, ended_token) = hook_endpoint(&harness, &ended_session)?;

    orca(
        &harness,
        &[
            "terminal",
            "send",
            "--terminal",
            &ended_handle,
            "--text",
            "exit",
            "--enter",
            "--json",
        ],
    )?;
    wait_for_state(&harness, &ended_session, "done", Duration::from_secs(15))?;
    assert_eq!(
        post_hook(
            &old_port,
            &ended_token,
            &json!({ "hook_event_name": "PermissionRequest" }).to_string()
        )?,
        401,
        "SessionEnd must unregister the token before any restart"
    );

    let runtime_pid = harness.runtime_pid().context("runtime has no pid")?;
    kill(Pid::from_raw(runtime_pid as i32), Signal::SIGTERM).context("signal the runtime")?;
    harness.wait_runtime();
    spawn_runtime(&mut harness, &fakes)?;

    let (new_port, live_token) = hook_endpoint(&harness, &live_session)?;
    assert_ne!(new_port, old_port, "a restart binds a new ephemeral port");
    let (ended_port, _) = hook_endpoint(&harness, &ended_session)?;
    assert_eq!(
        ended_port, old_port,
        "restore must not refresh an ended session's endpoint file"
    );

    let payload = json!({ "hook_event_name": "PermissionRequest" }).to_string();
    assert_eq!(
        post_hook(&new_port, &ended_token, &payload)?,
        401,
        "an ended session's token must not be accepted after a restart"
    );
    assert_eq!(
        post_hook(&new_port, &live_token, &payload)?,
        200,
        "the live session's token is still registered"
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

// ---------------------------------------------------------------------------
// TC-08: agent sessions and their PTYs survive a runtime restart
// ---------------------------------------------------------------------------

fn restart_case(signal: Signal) -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let fakes = install_fake_agents(harness.data_dir())?;
    spawn_runtime(&mut harness, &fakes)?;
    let fixture = fixture(&harness)?;

    let mut records = Vec::new();
    for agent in ["claude", "codex", "opencode"] {
        let launched = launch_agent(&harness, &fixture, agent)?;
        let handle = string_at(&launched, "/outcome/handle")?.to_owned();
        let session_id = string_at(&launched, "/agentSessionId")?.to_owned();
        let shown = terminal_show(&harness, &handle)?;
        let pid = shown["terminal"]["pid"]
            .as_u64()
            .with_context(|| format!("show returned no pid: {shown}"))?;
        records.push((handle, session_id, pid));
    }
    for (_, session_id, _) in &records {
        wait_for_state(&harness, session_id, "idle", Duration::from_secs(25))?;
    }

    let ptyd_before = ptyd_pids(harness.data_dir());
    assert_eq!(ptyd_before.len(), 1, "one daemon before the restart");
    let runtime_pid = harness.runtime_pid().context("runtime has no pid")?;
    kill(Pid::from_raw(runtime_pid as i32), signal).context("signal the runtime")?;
    harness.wait_runtime();
    assert_eq!(
        ptyd_pids(harness.data_dir()),
        ptyd_before,
        "the terminal daemon outlives a {signal} runtime"
    );

    spawn_runtime(&mut harness, &fakes)?;
    let terminals = orca(&harness, &["terminal", "list", "--json"])?;
    let agents = orca(&harness, &["agent", "list", "--json"])?;
    for (handle, session_id, pid) in &records {
        let row = terminal_row(&terminals, handle)
            .with_context(|| format!("{handle} did not survive the restart: {terminals}"))?;
        assert_eq!(row["connected"], true, "{handle} is still connected");
        let shown = terminal_show(&harness, handle)?;
        assert_eq!(shown["terminal"]["pid"].as_u64(), Some(*pid));
        let originally = agent_row(&agents, session_id).with_context(|| {
            format!("agent {session_id} lost its place after the restart: {agents}")
        })?;
        // The status observed before the stop is what a restarted runtime shows.
        assert_eq!(originally["state"], "idle");
    }
    assert_eq!(
        ptyd_pids(harness.data_dir()),
        ptyd_before,
        "the restarted runtime reattached to the same daemon"
    );

    // The restarted runtime re-registered the old token and rewrote the
    // endpoint file, so a still-running agent keeps reporting without a relaunch.
    let (port, token) = hook_endpoint(&harness, &records[0].1)?;
    assert_eq!(
        post_hook(
            &port,
            &token,
            &json!({ "hook_event_name": "PermissionRequest" }).to_string()
        )?,
        200
    );
    wait_for_state(&harness, &records[0].1, "waiting", Duration::from_secs(10))?;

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
fn tc08_agent_sessions_survive_runtime_sigterm_and_sigkill() -> Result<()> {
    restart_case(Signal::SIGTERM)?;
    restart_case(Signal::SIGKILL)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// TC-tui: wait for tui-idle from hooks, and the non-agent fallback
// ---------------------------------------------------------------------------

#[test]
fn tc_tui_wait_idle_uses_agent_hooks_and_output_quiescence() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let fakes = install_fake_agents(harness.data_dir())?;
    spawn_runtime(&mut harness, &fakes)?;
    let fixture = fixture(&harness)?;

    // An agent command typed into a fresh terminal still reports hooks.
    let created = orca(
        &harness,
        &[
            "terminal",
            "create",
            "--worktree",
            &worktree_arg(&fixture),
            "--command",
            "claude",
            "--json",
        ],
    )?;
    let handle = string_at(&created, "/terminal/handle")?.to_owned();
    let waited = orca(
        &harness,
        &[
            "terminal",
            "wait",
            "--terminal",
            &handle,
            "--for",
            "tui-idle",
            "--timeout-ms",
            "20000",
            "--json",
        ],
    )?;
    assert_eq!(waited["wait"]["satisfied"], true, "{waited}");
    assert_eq!(waited["wait"]["condition"], "tui-idle");
    assert_eq!(waited["wait"]["status"], "idle");
    let listed = orca(&harness, &["agent", "list", "--json"])?;
    assert_eq!(agent_rows(&listed).len(), 1, "{listed}");

    // A non-agent terminal falls back to output quiescence after output.
    let shell = orca(
        &harness,
        &[
            "terminal",
            "create",
            "--worktree",
            &worktree_arg(&fixture),
            "--command",
            "printf 'shell output\\n'",
            "--json",
        ],
    )?;
    let shell_handle = string_at(&shell, "/terminal/handle")?.to_owned();
    let waited = orca(
        &harness,
        &[
            "terminal",
            "wait",
            "--terminal",
            &shell_handle,
            "--for",
            "tui-idle",
            "--timeout-ms",
            "15000",
            "--json",
        ],
    )?;
    assert_eq!(waited["wait"]["satisfied"], true, "{waited}");
    assert_eq!(waited["wait"]["status"], "idle");

    // An agent the runtime has no hook wiring for (codex) falls back to output
    // quiescence instead of hanging to the timeout.
    let silent = orca(
        &harness,
        &[
            "terminal",
            "create",
            "--worktree",
            &worktree_arg(&fixture),
            "--command",
            "codex --silent-hooks",
            "--json",
        ],
    )?;
    let silent_handle = string_at(&silent, "/terminal/handle")?.to_owned();
    let waited = orca(
        &harness,
        &[
            "terminal",
            "wait",
            "--terminal",
            &silent_handle,
            "--for",
            "tui-idle",
            "--timeout-ms",
            "20000",
            "--json",
        ],
    )?;
    assert_eq!(waited["wait"]["satisfied"], true, "{waited}");
    assert_eq!(waited["wait"]["status"], "idle");

    // `send` marks working before the PTY write. A fake that reports idle the
    // instant it reads input must therefore satisfy `tui-idle` promptly
    // instead of being overwritten back to `working` and hanging to timeout.
    let sent_at = Instant::now();
    orca(
        &harness,
        &[
            "terminal",
            "send",
            "--terminal",
            &handle,
            "--text",
            "ping",
            "--enter",
            "--json",
        ],
    )?;
    let after_send = orca(
        &harness,
        &[
            "terminal",
            "wait",
            "--terminal",
            &handle,
            "--for",
            "tui-idle",
            "--timeout-ms",
            "20000",
            "--json",
        ],
    )?;
    assert_eq!(after_send["wait"]["satisfied"], true, "{after_send}");
    assert!(
        sent_at.elapsed() < Duration::from_secs(8),
        "tui-idle after send took {:?}",
        sent_at.elapsed()
    );

    orca(
        &harness,
        &[
            "terminal",
            "send",
            "--terminal",
            &handle,
            "--text",
            "exit",
            "--enter",
            "--json",
        ],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// TC-13: unsupported shapes fail cleanly instead of crashing or hanging
// ---------------------------------------------------------------------------

#[test]
fn tc13_unsupported_agent_shapes_fail_cleanly() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let fakes = install_fake_agents(harness.data_dir())?;
    spawn_runtime(&mut harness, &fakes)?;
    let fixture = fixture(&harness)?;

    // A raw caller asking for a chat surface gets the documented error.
    let error = raw_error(
        &harness,
        "agent.launch",
        &json!({
            "agent": "claude",
            "surface": "chat",
            "target": { "kind": "existing", "worktree": worktree_arg(&fixture) },
        }),
    )?;
    assert_eq!(error["code"], "incompatible_runtime", "{error}");

    // The stock CLI refuses the same flag itself, because the capability is
    // not advertised; either way the answer is a clean envelope.
    let error = orca_error(
        &harness,
        &[
            "agent",
            "launch",
            "--agent",
            "claude",
            "--worktree",
            &worktree_arg(&fixture),
            "--surface",
            "chat",
            "--json",
        ],
    )?;
    assert!(
        error["code"] == "incompatible_runtime" || error["code"] == "method_not_found",
        "{error}"
    );

    // `--prompt` is refused too while `agent.launch.prompt-carry.v1` is absent.
    let error = orca_error(
        &harness,
        &[
            "agent",
            "launch",
            "--agent",
            "claude",
            "--worktree",
            &worktree_arg(&fixture),
            "--prompt",
            "do something",
            "--json",
        ],
    )?;
    assert_eq!(error["code"], "incompatible_runtime", "{error}");

    // An unknown method is still `method_not_found`, not a panic.
    let error = raw_error(&harness, "agent.unknownThing", &json!({}))?;
    assert_eq!(error["code"], "method_not_found", "{error}");

    // Nothing was started by any of those.
    let listed = orca(&harness, &["agent", "list", "--json"])?;
    assert_eq!(agent_rows(&listed).len(), 0, "{listed}");
    Ok(())
}

// ---------------------------------------------------------------------------
// launchReplay: the same operation id starts exactly one agent
// ---------------------------------------------------------------------------

#[test]
fn launch_replay_is_idempotent_per_operation_id() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let fakes = install_fake_agents(harness.data_dir())?;
    spawn_runtime(&mut harness, &fakes)?;
    let fixture = fixture(&harness)?;

    let params = json!({
        "agent": "claude",
        "operationId": "op-test-1",
        "target": { "kind": "existing", "worktree": worktree_arg(&fixture) },
    });
    let first = raw(&harness, "agent.launchReplay", Some(&params))?;
    let second = raw(&harness, "agent.launchReplay", Some(&params))?;
    assert_eq!(
        first["agentSessionId"], second["agentSessionId"],
        "{second}"
    );
    assert_eq!(first["outcome"]["handle"], second["outcome"]["handle"]);

    let listed = orca(&harness, &["agent", "list", "--json"])?;
    assert_eq!(
        agent_rows(&listed).len(),
        1,
        "replay started a second agent: {listed}"
    );

    let missing = raw_error(
        &harness,
        "agent.launchReplay",
        &json!({
            "agent": "claude",
            "target": { "kind": "existing", "worktree": worktree_arg(&fixture) },
        }),
    )?;
    assert_eq!(missing["code"], "invalid_argument", "{missing}");
    Ok(())
}

// ---------------------------------------------------------------------------
// Hook environment is injected for agent terminals, and nowhere else
// ---------------------------------------------------------------------------

fn child_environ(pid: u64) -> Result<Vec<String>> {
    let raw = std::fs::read(format!("/proc/{pid}/environ"))
        .with_context(|| format!("read environ of {pid}"))?;
    Ok(raw
        .split(|byte| *byte == 0)
        .filter_map(|entry| String::from_utf8(entry.to_vec()).ok())
        .filter(|entry| !entry.is_empty())
        .collect())
}

#[test]
fn hook_environment_is_only_in_agent_terminals() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let fakes = install_fake_agents(harness.data_dir())?;
    spawn_runtime(&mut harness, &fakes)?;
    let fixture = fixture(&harness)?;

    let agent = orca(
        &harness,
        &[
            "terminal",
            "create",
            "--worktree",
            &worktree_arg(&fixture),
            "--command",
            "claude",
            "--json",
        ],
    )?;
    let agent_handle = string_at(&agent, "/terminal/handle")?.to_owned();
    let shell = orca(
        &harness,
        &[
            "terminal",
            "create",
            "--worktree",
            &worktree_arg(&fixture),
            "--command",
            "while true; do sleep 1; done",
            "--json",
        ],
    )?;
    let shell_handle = string_at(&shell, "/terminal/handle")?.to_owned();

    let agent_pid = terminal_show(&harness, &agent_handle)?["terminal"]["pid"]
        .as_u64()
        .context("agent terminal has no pid")?;
    let shell_pid = terminal_show(&harness, &shell_handle)?["terminal"]["pid"]
        .as_u64()
        .context("shell terminal has no pid")?;

    let agent_env = child_environ(agent_pid)?;
    let shell_env = child_environ(shell_pid)?;
    assert!(
        agent_env
            .iter()
            .any(|entry| entry.starts_with("ORCA_AGENT_HOOK_PORT=")),
        "an agent terminal must carry the hook environment: {agent_env:?}"
    );
    assert!(
        shell_env
            .iter()
            .all(|entry| !entry.starts_with("ORCA_AGENT_HOOK_")),
        "a plain shell must not carry agent hook variables: {shell_env:?}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// preflight and settings
// ---------------------------------------------------------------------------

#[test]
fn preflight_lists_only_agents_present_on_path() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let fakes = install_fake_agents(harness.data_dir())?;
    spawn_runtime(&mut harness, &fakes)?;

    let detected = orca(&harness, &["agent", "installed", "--json"])?;
    let ids = detected["agents"]
        .as_array()
        .context("agents array")?
        .iter()
        .filter_map(|agent| agent["id"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(ids, vec!["claude", "codex", "opencode"], "{detected}");

    let settings = raw(&harness, "settings.getAgentLaunch", None)?;
    assert!(settings["settings"].is_object(), "{settings}");
    Ok(())
}

// ---------------------------------------------------------------------------
// No launch writes the owner's global agent config
// ---------------------------------------------------------------------------

#[test]
fn launches_write_nothing_under_global_agent_config() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let fakes = install_fake_agents(harness.data_dir())?;
    spawn_runtime(&mut harness, &fakes)?;
    let fixture = fixture(&harness)?;

    for agent in ["claude", "codex", "opencode"] {
        let launched = launch_agent(&harness, &fixture, agent)?;
        let session_id = string_at(&launched, "/agentSessionId")?.to_owned();
        wait_for_state(&harness, &session_id, "working", Duration::from_secs(15))?;
    }

    // HOME and XDG_CONFIG_HOME point inside the isolated harness data dir.
    for forbidden in [
        ".claude",
        ".codex",
        ".config/opencode",
        ".local/share/opencode",
    ] {
        let path = harness.data_dir().join(forbidden);
        assert!(
            !path.exists(),
            "a launch wrote the global agent config at {}",
            path.display()
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// A launch adds hooks without moving any agent config/credential root
// ---------------------------------------------------------------------------

/// Every file (and directory) under `root`, with its bytes, for before/after
/// comparison. Directories are recorded with an empty value.
fn snapshot_tree(root: &Path) -> Result<std::collections::BTreeMap<PathBuf, Vec<u8>>> {
    fn walk(
        root: &Path,
        dir: &Path,
        out: &mut std::collections::BTreeMap<PathBuf, Vec<u8>>,
    ) -> Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let relative = path.strip_prefix(root)?.to_path_buf();
            let metadata = entry.metadata()?;
            if metadata.is_dir() {
                out.insert(relative, Vec::new());
                walk(root, &path, out)?;
            } else {
                out.insert(relative, std::fs::read(&path)?);
            }
        }
        Ok(())
    }
    let mut out = std::collections::BTreeMap::new();
    if root.exists() {
        walk(root, root, &mut out)?;
    }
    Ok(out)
}

#[test]
fn launches_keep_the_populated_agent_config_and_credentials() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    let _guard = PtydGuard::new(harness.data_dir());
    let fakes = install_fake_agents(harness.data_dir())?;

    // A HOME that already looks like a configured machine. Each file must be
    // found by the launched agent, and must come back byte-identical.
    let home = harness.data_dir().join("probe-home");
    let populated = [
        (
            ".claude/.credentials.json",
            "{\"claudeAiOauth\":{\"refreshToken\":\"claude-secret\"}}\n",
        ),
        (
            ".codex/auth.json",
            "{\"OPENAI_API_KEY\":\"codex-secret\"}\n",
        ),
        (
            ".local/share/opencode/state.json",
            "{\"account\":\"opencode-secret\"}\n",
        ),
    ];
    for (relative, contents) in populated {
        let path = home.join(relative);
        std::fs::create_dir_all(path.parent().expect("parent"))?;
        std::fs::write(&path, contents)?;
    }
    let before = snapshot_tree(&home)?;

    spawn_runtime_with_home(&mut harness, &fakes, Some(&home))?;
    let fixture = fixture(&harness)?;

    for agent in ["claude", "codex", "opencode"] {
        let launched = launch_agent(&harness, &fixture, agent)?;
        let session_id = string_at(&launched, "/agentSessionId")?.to_owned();
        let handle = string_at(&launched, "/outcome/handle")?.to_owned();
        wait_for_state(&harness, &session_id, "working", Duration::from_secs(15))?;
        let read = orca(
            &harness,
            &["terminal", "read", "--terminal", &handle, "--json"],
        )?;
        let output = read["output"].as_str().context("terminal output")?;
        let expected = match agent {
            "claude" => home.join(".claude/.credentials.json"),
            "codex" => home.join(".codex/auth.json"),
            _ => home.join(".local/share/opencode/state.json"),
        };
        let marker = format!("FAKE-CONFIG {agent} path={} contents=", expected.display());
        assert!(
            output.contains(&marker),
            "{agent} did not resolve its config under HOME: {output}"
        );
    }

    let after = snapshot_tree(&home)?;
    assert_eq!(
        before, after,
        "a launch changed the agent config/credential tree under HOME"
    );
    Ok(())
}
