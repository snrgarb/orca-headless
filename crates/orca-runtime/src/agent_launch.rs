//! Agent command lines and per-launch hook configuration.
//!
//! Every agent is started in an `orca-ptyd` PTY with a command line built the
//! way stock Orca builds it, and with a per-session configuration directory
//! under the runtime's data folder. Nothing under `~/.claude`, `~/.codex`,
//! `~/.config/opencode` or `~/.config/orca` is written: each launch gets its
//! own directory, passed to the agent by flag (`--settings`) or environment
//! (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `OPENCODE_CONFIG_DIR`).
//!
//! Hooks are a small shell script that reads the endpoint file the runtime
//! writes and POSTs the event to the loopback listener. The script is shared by
//! all three agents; only the configuration that makes each agent call it
//! differs.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

use crate::agent_hooks::HOOK_VERSION;

/// The agents Phase 1 supports in terminal mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentKind {
    Claude,
    Codex,
    Opencode,
}

impl AgentKind {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "opencode" => Some(Self::Opencode),
            _ => None,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Opencode => "opencode",
        }
    }

    pub fn binary(self) -> &'static str {
        self.id()
    }
}

/// Everything one launch needs from the session and the runtime.
pub struct LaunchContext<'a> {
    pub data_dir: &'a Path,
    pub session_id: &'a str,
    pub token: &'a str,
    pub pane_key: &'a str,
    pub terminal_handle: &'a str,
    pub worktree_id: &'a str,
    pub port: u16,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
}

/// The program, arguments and extra environment a launch needs.
#[derive(Debug, Clone)]
pub struct LaunchPlan {
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
}

/// Build the command line for an agent. Pure, so the flags are unit-testable
/// without starting anything.
///
/// The flags mirror the stock descriptors: claude takes `--model`/`--effort`,
/// codex takes `-m`/`-c model_reasoning_effort=…`, and opencode takes
/// `--model`/`--variant`. A `config_path` is the per-launch settings file for
/// claude, or `None` for the agents configured by environment.
pub fn build_argv(
    kind: AgentKind,
    model: Option<&str>,
    effort: Option<&str>,
    config_path: Option<&Path>,
) -> Vec<String> {
    let mut argv = vec![kind.binary().to_owned()];
    match kind {
        AgentKind::Claude => {
            if let Some(model) = model {
                argv.push("--model".to_owned());
                argv.push(model.to_owned());
            }
            if let Some(effort) = effort {
                argv.push("--effort".to_owned());
                argv.push(effort.to_owned());
            }
        }
        AgentKind::Codex => {
            if let Some(model) = model {
                argv.push("-m".to_owned());
                argv.push(model.to_owned());
            }
            if let Some(effort) = effort {
                argv.push("-c".to_owned());
                argv.push(format!("model_reasoning_effort={effort}"));
            }
        }
        AgentKind::Opencode => {
            if let Some(model) = model {
                argv.push("--model".to_owned());
                argv.push(model.to_owned());
            }
            if let Some(effort) = effort {
                argv.push("--variant".to_owned());
                argv.push(effort.to_owned());
            }
        }
    }
    if let Some(path) = config_path {
        argv.push("--settings".to_owned());
        argv.push(path.display().to_string());
    }
    argv
}

/// Prepare the per-session directory, hook script and agent config, then
/// return the command line and environment.
pub fn prepare(kind: AgentKind, context: &LaunchContext<'_>) -> Result<LaunchPlan> {
    let session_dir = context
        .data_dir
        .join("agent-sessions")
        .join(context.session_id);
    create_private_dir(&session_dir)?;
    let script = write_hook_script(context)?;
    let endpoint = write_endpoint_file(&session_dir, kind, context)?;

    let mut env = hook_env(kind, context, &script, &endpoint);
    let settings = match kind {
        AgentKind::Claude => {
            // Keep the agent's own state out of `~/.claude`; `--settings` only
            // carries hooks and does not move the config directory.
            let config_dir = session_dir.join("claude-config");
            create_private_dir(&config_dir)?;
            env.insert(
                "CLAUDE_CONFIG_DIR".to_owned(),
                config_dir.display().to_string(),
            );
            let path = session_dir.join("claude-settings.json");
            write_claude_settings(&path, &script, context)?;
            Some(path)
        }
        AgentKind::Codex => {
            prepare_codex_home(&session_dir.join("codex-home"), &script, context)?;
            env.insert(
                "CODEX_HOME".to_owned(),
                session_dir.join("codex-home").display().to_string(),
            );
            None
        }
        AgentKind::Opencode => {
            let config_dir = session_dir.join("opencode-config");
            prepare_opencode_config(&config_dir, context)?;
            env.insert(
                "OPENCODE_CONFIG_DIR".to_owned(),
                config_dir.display().to_string(),
            );
            // opencode keeps session data under XDG paths; point them at the
            // session directory so `~/.local/share/opencode` is never written.
            for (key, subdir) in [
                ("XDG_DATA_HOME", "opencode-data"),
                ("XDG_STATE_HOME", "opencode-state"),
                ("XDG_CACHE_HOME", "opencode-cache"),
            ] {
                let dir = session_dir.join(subdir);
                create_private_dir(&dir)?;
                env.insert(key.to_owned(), dir.display().to_string());
            }
            None
        }
    };

    Ok(LaunchPlan {
        argv: build_argv(kind, context.model, context.effort, settings.as_deref()),
        env,
    })
}

/// The identity and hook coordinates every agent terminal gets, without the
/// per-launch files. A `terminal create --command claude` pane is not launched
/// through [`prepare`], so it has no settings file to point at, but it still
/// reports hooks with the same variables a launched agent uses.
pub struct PaneEnv<'a> {
    pub kind: AgentKind,
    pub data_dir: &'a Path,
    pub session_id: &'a str,
    pub token: &'a str,
    pub pane_key: &'a str,
    pub terminal_handle: &'a str,
    pub worktree_id: &'a str,
    pub port: u16,
}

/// The `ORCA_AGENT_*` variables for a terminal that runs an agent command.
pub fn pane_hook_env(pane: &PaneEnv<'_>) -> BTreeMap<String, String> {
    let mut env = core_hook_env(
        pane.kind,
        pane.data_dir,
        pane.session_id,
        pane.token,
        pane.terminal_handle,
        pane.worktree_id,
        pane.port,
    );
    env.insert("ORCA_PANE_KEY".to_owned(), pane.pane_key.to_owned());
    env
}

/// The `ORCA_AGENT_*` environment an agent launch gets. These are the stock
/// names, so a reused stock hook script works unchanged.
fn hook_env(
    kind: AgentKind,
    context: &LaunchContext<'_>,
    script: &Path,
    endpoint: &Path,
) -> BTreeMap<String, String> {
    let mut env = core_hook_env(
        kind,
        context.data_dir,
        context.session_id,
        context.token,
        context.terminal_handle,
        context.worktree_id,
        context.port,
    );
    env.insert("ORCA_PANE_KEY".to_owned(), context.pane_key.to_owned());
    env.insert(
        "ORCA_AGENT_HOOK_ENDPOINT".to_owned(),
        endpoint.display().to_string(),
    );
    env.insert(
        "ORCA_AGENT_HOOK_SCRIPT".to_owned(),
        script.display().to_string(),
    );
    env
}

#[allow(clippy::too_many_arguments)]
fn core_hook_env(
    kind: AgentKind,
    data_dir: &Path,
    session_id: &str,
    token: &str,
    terminal_handle: &str,
    worktree_id: &str,
    port: u16,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert("ORCA_AGENT_HOOK_PORT".to_owned(), port.to_string());
    env.insert("ORCA_AGENT_HOOK_TOKEN".to_owned(), token.to_owned());
    env.insert(
        "ORCA_AGENT_HOOK_ENV".to_owned(),
        data_dir.display().to_string(),
    );
    env.insert(
        "ORCA_AGENT_HOOK_VERSION".to_owned(),
        HOOK_VERSION.to_owned(),
    );
    env.insert("ORCA_AGENT_HOOK_TRANSPORT".to_owned(), "tcp".to_owned());
    env.insert("ORCA_AGENT_LAUNCH_TOKEN".to_owned(), token.to_owned());
    env.insert("ORCA_AGENT_HOOK_AGENT".to_owned(), kind.id().to_owned());
    env.insert("ORCA_AGENT_SESSION_ID".to_owned(), session_id.to_owned());
    env.insert("ORCA_TAB_ID".to_owned(), terminal_handle.to_owned());
    env.insert("ORCA_WORKTREE_ID".to_owned(), worktree_id.to_owned());
    if kind == AgentKind::Opencode {
        env.insert("ORCA_AGENT_HOOK_OPENCODE_TUI".to_owned(), "1".to_owned());
    }
    env
}

/// The agent an ad-hoc command line runs, if its first word is one of the
/// Phase-1 agents. `env FOO=bar claude` and `exec claude` are recognised, and a
/// path such as `/usr/local/bin/codex` is matched by its basename.
pub fn agent_from_command(command: &str) -> Option<AgentKind> {
    let mut words = command.split_whitespace().peekable();
    while let Some(word) = words.peek() {
        let word = *word;
        if word == "env" || word == "exec" || word == "command" {
            words.next();
            continue;
        }
        // `NAME=value` before the program is an environment assignment, even
        // when the value is a path (`PATH=/usr/bin claude`).
        if let Some((name, _)) = word.split_once('=') {
            let is_name = !name.is_empty()
                && !name.starts_with('-')
                && name
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '_');
            if is_name {
                words.next();
                continue;
            }
        }
        break;
    }
    let program = words.next()?;
    if program.contains([';', '&', '|']) {
        return None;
    }
    let name = program.rsplit('/').next().unwrap_or(program);
    AgentKind::parse(name)
}

fn write_hook_script(context: &LaunchContext<'_>) -> Result<PathBuf> {
    let dir = context.data_dir.join("agent-hooks");
    create_private_dir(&dir)?;
    let path = dir.join("orca-agent-hook.sh");
    let script = r#"#!/bin/sh
# Managed by orca-rs. Reads the per-session endpoint file and reports one hook
# event to the runtime over loopback. Never edits agent configuration itself.
if [ -n "${ORCA_AGENT_HOOK_ENDPOINT:-}" ] && [ -r "$ORCA_AGENT_HOOK_ENDPOINT" ]; then
  . "$ORCA_AGENT_HOOK_ENDPOINT" 2>/dev/null || :
fi
agent="${1:-${ORCA_AGENT_HOOK_AGENT:-agent}}"
payload=$(cat 2>/dev/null || :)
if [ -z "$payload" ] && [ -n "${3:-}" ]; then payload="$3"; fi
if [ -z "${ORCA_AGENT_HOOK_PORT:-}" ] || [ -z "${ORCA_AGENT_HOOK_TOKEN:-}" ]; then
  exit 0
fi
curl -sS -X POST "http://127.0.0.1:${ORCA_AGENT_HOOK_PORT}/hook/${agent}" \
  --connect-timeout 0.5 --max-time 2 \
  -H "Content-Type: application/x-www-form-urlencoded" \
  -H "X-Orca-Agent-Hook-Token: ${ORCA_AGENT_HOOK_TOKEN}" \
  --data-urlencode "paneKey=${ORCA_PANE_KEY:-}" \
  --data-urlencode "tabId=${ORCA_TAB_ID:-}" \
  --data-urlencode "launchToken=${ORCA_AGENT_LAUNCH_TOKEN:-}" \
  --data-urlencode "worktreeId=${ORCA_WORKTREE_ID:-}" \
  --data-urlencode "env=${ORCA_AGENT_HOOK_ENV:-}" \
  --data-urlencode "version=${ORCA_AGENT_HOOK_VERSION:-}" \
  --data-urlencode "payload=$payload" >/dev/null 2>&1 || :
exit 0
"#;
    write_private_file(&path, script)?;
    Ok(path)
}

/// Point a live session's endpoint file at the listener's current port.
///
/// A restarted runtime binds a new ephemeral port. The running agent sources
/// this file on every hook, so rewriting it reattaches the session without
/// restarting the agent.
pub fn refresh_endpoint(data_dir: &Path, session_id: &str, port: u16) {
    let path = data_dir
        .join("agent-sessions")
        .join(session_id)
        .join("hook-endpoint.env");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let mut updated = String::with_capacity(text.len());
    for line in text.lines() {
        if line.starts_with("ORCA_AGENT_HOOK_PORT=") {
            updated.push_str(&format!("ORCA_AGENT_HOOK_PORT='{port}'"));
        } else {
            updated.push_str(line);
        }
        updated.push('\n');
    }
    let _ = write_private_file(&path, &updated);
}

fn write_endpoint_file(
    session_dir: &Path,
    kind: AgentKind,
    context: &LaunchContext<'_>,
) -> Result<PathBuf> {
    let path = session_dir.join("hook-endpoint.env");
    let body = format!(
        "ORCA_AGENT_HOOK_PORT='{}'\nORCA_AGENT_HOOK_TOKEN='{}'\n\
         ORCA_AGENT_LAUNCH_TOKEN='{}'\nORCA_PANE_KEY='{}'\n\
         ORCA_WORKTREE_ID='{}'\nORCA_TAB_ID='{}'\nORCA_AGENT_HOOK_AGENT='{}'\n\
         ORCA_AGENT_HOOK_ENV='{}'\nORCA_AGENT_HOOK_VERSION='{}'\n",
        context.port,
        shell_quote(context.token),
        shell_quote(context.token),
        shell_quote(context.pane_key),
        shell_quote(context.worktree_id),
        shell_quote(context.terminal_handle),
        kind.id(),
        shell_quote(&context.data_dir.display().to_string()),
        HOOK_VERSION,
    );
    write_private_file(&path, &body)?;
    Ok(path)
}

/// Single-quote a value for `set -a; . file`, escaping embedded quotes.
fn shell_quote(value: &str) -> String {
    value.replace('\'', r#"'\''"#)
}

fn write_claude_settings(path: &Path, script: &Path, context: &LaunchContext<'_>) -> Result<()> {
    let command = |event: &str| format!("sh '{}' claude {}", quote_path(script), event);
    let hook = |event: &str| {
        serde_json::json!([{
            "hooks": [{ "type": "command", "command": command(event) }]
        }])
    };
    let settings = serde_json::json!({
        "hooks": {
            "SessionStart": hook("SessionStart"),
            "UserPromptSubmit": hook("UserPromptSubmit"),
            "PreToolUse": hook("PreToolUse"),
            "PostToolUse": hook("PostToolUse"),
            "PermissionRequest": hook("PermissionRequest"),
            "Stop": hook("Stop"),
            "SessionEnd": hook("SessionEnd"),
            "SubagentStart": hook("SubagentStart"),
            "SubagentStop": hook("SubagentStop"),
        }
    });
    // Keep the file for a restart: the path is baked into the command line.
    let _ = context;
    write_private_file(path, &serde_json::to_string_pretty(&settings)?)?;
    Ok(())
}

/// The codex labels stock Orca manages.
const CODEX_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session_start"),
    ("UserPromptSubmit", "user_prompt_submit"),
    ("PreToolUse", "pre_tool_use"),
    ("PermissionRequest", "permission_request"),
    ("PostToolUse", "post_tool_use"),
    ("SubagentStart", "subagent_start"),
    ("SubagentStop", "subagent_stop"),
    ("Stop", "stop"),
    ("Interrupt", "interrupt"),
    ("SessionEnd", "session_end"),
];

/// Codex reads `hooks.json` and only runs a hook whose `trusted_hash` matches
/// the entry recorded in `config.toml`. Both live in the per-session
/// `CODEX_HOME`, so the owner's `~/.codex` is never modified.
fn prepare_codex_home(home: &Path, script: &Path, context: &LaunchContext<'_>) -> Result<()> {
    create_private_dir(home)?;
    mirror_codex_files(home)?;

    let mut hooks = serde_json::Map::new();
    let mut trust = Vec::new();
    for (label, event) in CODEX_EVENTS {
        let command = format!("sh '{}' codex {}", quote_path(script), label);
        let entry = serde_json::json!({
            "event_name": event,
            "hooks": [{
                "type": "command",
                "command": command,
                "timeout": 10,
                "async": false,
            }]
        });
        let hash = format!("sha256:{}", sha256_hex(&serde_json::to_string(&entry)?));
        hooks.insert(
            (*event).to_owned(),
            serde_json::json!([entry["hooks"].clone()]),
        );
        trust.push((
            format!("{}:{}:0:0", home.join("hooks.json").display(), event),
            hash,
        ));
    }
    let hooks_json = serde_json::json!({ "hooks": hooks });
    write_private_file(
        &home.join("hooks.json"),
        &serde_json::to_string_pretty(&hooks_json)?,
    )?;

    let mut config = std::fs::read_to_string(home.join("config.toml")).unwrap_or_default();
    for (key, hash) in trust {
        config.push_str(&format!(
            "\n[hooks.state.\"{key}\"]\nenabled = true\ntrusted_hash = \"{hash}\"\n"
        ));
    }
    // A `notify` program also reports each finished turn, which keeps the
    // status honest on codex versions that ignore hooks.json.
    if !config.contains("notify =") {
        let notify = format!(
            "notify = [\"sh\", '{}', \"codex\", \"Stop\"]\n",
            quote_path(script)
        );
        config.push_str(&notify);
    }
    write_private_file(&home.join("config.toml"), &config)?;
    let _ = context;
    Ok(())
}

/// Symlink the owner's codex files into the per-session home so credentials and
/// settings still work. Only regular files are linked, and nothing is written
/// back through the link.
fn mirror_codex_files(home: &Path) -> Result<()> {
    let Some(user_home) = std::env::var_os("HOME") else {
        return Ok(());
    };
    let source = PathBuf::from(user_home).join(".codex");
    let Ok(entries) = std::fs::read_dir(&source) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name == "hooks.json" || name == "config.toml" || name == "log" {
            continue;
        }
        let target = home.join(&name);
        if target.exists() {
            continue;
        }
        if entry.path().is_file() {
            let _ = std::os::unix::fs::symlink(entry.path(), &target);
        }
    }
    Ok(())
}

fn prepare_opencode_config(dir: &Path, context: &LaunchContext<'_>) -> Result<()> {
    create_private_dir(&dir.join("plugin"))?;
    copy_opencode_source_config(dir);
    let plugin = r#"// Managed by orca-rs. Reports opencode events to the runtime over loopback.
const endpoint = () => {
  const port = process.env.ORCA_AGENT_HOOK_PORT
  const token = process.env.ORCA_AGENT_HOOK_TOKEN
  if (!port || !token) return null
  return { port, token }
}

async function report(event, extra = {}) {
  const hook = endpoint()
  if (!hook) return
  const body = new URLSearchParams({
    paneKey: process.env.ORCA_PANE_KEY ?? "",
    launchToken: process.env.ORCA_AGENT_LAUNCH_TOKEN ?? "",
    worktreeId: process.env.ORCA_WORKTREE_ID ?? "",
    payload: JSON.stringify({ hook_event_name: event, ...extra }),
  })
  try {
    await fetch(`http://127.0.0.1:${hook.port}/hook/opencode`, {
      method: "POST",
      headers: {
        "Content-Type": "application/x-www-form-urlencoded",
        "X-Orca-Agent-Hook-Token": hook.token,
      },
      body,
    })
  } catch {}
}

export const OrcaStatus = async () => ({
  event: async ({ event }) => {
    const type = event?.type ?? ""
    if (type === "session.idle") return report("idle")
    if (type === "session.error") return report("stop_failure")
    if (type === "permission.updated") return report("permission_request")
    if (type === "message.updated") {
      const info = event?.properties?.info
      if (info?.role === "user") return report("user_prompt_submit", { prompt: info?.text ?? "" })
      if (info?.role === "assistant") return report("agent_turn_complete", { last_assistant_message: info?.text ?? "" })
    }
    return undefined
  },
})
"#;
    write_private_file(&dir.join("plugin").join("orca-status.js"), plugin)?;
    let _ = context;
    Ok(())
}

/// Copy the owner's opencode config files so the agent keeps its settings. This
/// only reads them; it never writes to the source.
fn copy_opencode_source_config(destination: &Path) {
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(home).join(".config"));
    let source = base.join("opencode");
    // Never read the stock Orca data folder.
    if source.to_string_lossy().contains("/.config/orca") {
        return;
    }
    for name in ["opencode.json", "opencode.jsonc", "config.json", "tui.json"] {
        let from = source.join(name);
        if from.is_file() {
            let _ = std::fs::copy(&from, destination.join(name));
        }
    }
    if let Ok(entries) = std::fs::read_dir(source.join("plugin")) {
        for entry in entries.flatten() {
            if entry.path().is_file() {
                let _ = std::fs::copy(
                    entry.path(),
                    destination.join("plugin").join(entry.file_name()),
                );
            }
        }
    }
}

fn quote_path(path: &Path) -> String {
    path.display().to_string().replace('\'', r#"'\''"#)
}

fn sha256_hex(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn create_private_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path).with_context(|| format!("create {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("private {}", path.display()))?;
    Ok(())
}

fn write_private_file(path: &Path, contents: &str) -> Result<()> {
    std::fs::write(path, contents).with_context(|| format!("write {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("private {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_argv_has_model_effort_and_settings() {
        let argv = build_argv(
            AgentKind::Claude,
            Some("sonnet"),
            Some("high"),
            Some(Path::new("/tmp/settings.json")),
        );
        assert_eq!(
            argv,
            vec![
                "claude",
                "--model",
                "sonnet",
                "--effort",
                "high",
                "--settings",
                "/tmp/settings.json"
            ]
        );
    }

    #[test]
    fn codex_argv_uses_config_overrides_for_effort() {
        let argv = build_argv(AgentKind::Codex, Some("gpt-5"), Some("medium"), None);
        assert_eq!(
            argv,
            vec![
                "codex",
                "-m",
                "gpt-5",
                "-c",
                "model_reasoning_effort=medium"
            ]
        );
    }

    #[test]
    fn opencode_argv_uses_model_and_variant() {
        let argv = build_argv(AgentKind::Opencode, Some("x"), Some("fast"), None);
        assert_eq!(argv, vec!["opencode", "--model", "x", "--variant", "fast"]);
        assert_eq!(
            build_argv(AgentKind::Opencode, None, None, None),
            vec!["opencode"]
        );
    }

    #[test]
    fn only_the_three_phase_one_agents_parse() {
        assert_eq!(AgentKind::parse("claude"), Some(AgentKind::Claude));
        assert_eq!(AgentKind::parse("codex"), Some(AgentKind::Codex));
        assert_eq!(AgentKind::parse("opencode"), Some(AgentKind::Opencode));
        assert_eq!(AgentKind::parse("chat"), None);
        assert_eq!(AgentKind::parse("browser"), None);
    }

    #[test]
    fn prepare_writes_only_under_the_data_dir() {
        let dir = tempfile::tempdir().expect("temp dir");
        let context = LaunchContext {
            data_dir: dir.path(),
            session_id: "agent_test",
            token: "tok",
            pane_key: "pk",
            terminal_handle: "term_t",
            worktree_id: "w1",
            port: 1234,
            model: None,
            effort: None,
        };
        let plan = prepare(AgentKind::Claude, &context).expect("prepare");
        assert_eq!(plan.env["ORCA_AGENT_HOOK_PORT"], "1234");
        assert_eq!(plan.env["ORCA_AGENT_HOOK_TOKEN"], "tok");
        assert_eq!(plan.argv[0], "claude");
        assert_eq!(
            plan.env["CLAUDE_CONFIG_DIR"],
            dir.path()
                .join("agent-sessions/agent_test/claude-config")
                .display()
                .to_string(),
            "claude's own state must stay under the runtime data dir"
        );
        assert!(dir
            .path()
            .join("agent-sessions/agent_test/claude-settings.json")
            .is_file());
        assert!(dir.path().join("agent-hooks/orca-agent-hook.sh").is_file());
        let settings = std::fs::read_to_string(
            dir.path()
                .join("agent-sessions/agent_test/claude-settings.json"),
        )
        .expect("settings");
        assert!(settings.contains("SessionStart"));
        assert!(settings.contains("PreToolUse"));
    }

    #[test]
    fn codex_home_has_hooks_and_trust() {
        let dir = tempfile::tempdir().expect("temp dir");
        let context = LaunchContext {
            data_dir: dir.path(),
            session_id: "agent_codex",
            token: "tok",
            pane_key: "pk",
            terminal_handle: "term_t",
            worktree_id: "w1",
            port: 1,
            model: None,
            effort: None,
        };
        let plan = prepare(AgentKind::Codex, &context).expect("prepare");
        let home = PathBuf::from(&plan.env["CODEX_HOME"]);
        assert!(home.join("hooks.json").is_file());
        let config = std::fs::read_to_string(home.join("config.toml")).expect("config");
        assert!(config.contains("[hooks.state."));
        assert!(config.contains("trusted_hash = \"sha256:"));
    }

    #[test]
    fn opencode_state_is_redirected_under_the_data_dir() {
        let dir = tempfile::tempdir().expect("temp dir");
        let context = LaunchContext {
            data_dir: dir.path(),
            session_id: "agent_opencode",
            token: "tok",
            pane_key: "pk",
            terminal_handle: "term_t",
            worktree_id: "w1",
            port: 1,
            model: None,
            effort: None,
        };
        let plan = prepare(AgentKind::Opencode, &context).expect("prepare");
        for key in ["XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME"] {
            let value = &plan.env[key];
            assert!(
                value.starts_with(&dir.path().display().to_string()),
                "{key} must point inside the data dir, got {value}"
            );
        }
        assert_eq!(plan.env["ORCA_AGENT_HOOK_OPENCODE_TUI"], "1");
    }

    #[test]
    fn shell_quoting_survives_embedded_quotes() {
        assert_eq!(shell_quote("a'b"), r#"a'\''b"#);
    }

    #[test]
    fn an_agent_command_is_recognised_by_its_first_word() {
        assert_eq!(agent_from_command("claude"), Some(AgentKind::Claude));
        assert_eq!(
            agent_from_command("claude --model sonnet"),
            Some(AgentKind::Claude)
        );
        assert_eq!(agent_from_command("codex -m gpt-5"), Some(AgentKind::Codex));
        assert_eq!(
            agent_from_command("PATH=/usr/bin opencode run"),
            Some(AgentKind::Opencode)
        );
        assert_eq!(
            agent_from_command("/opt/bin/opencode --version"),
            Some(AgentKind::Opencode)
        );
        assert_eq!(agent_from_command("printf 'claude'"), None);
        assert_eq!(agent_from_command("sh -c claude"), None);
        assert_eq!(agent_from_command("vim"), None);
    }
}
