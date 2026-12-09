//! Agent command lines and per-launch hook configuration.
//!
//! Hooks are added **on top of** the agent's normal configuration; no agent's
//! config, credential, data, state or cache root is moved. A launched agent
//! must find its login, settings, MCP servers, plugins, project trust and
//! history exactly as if the user had run it in a shell. Nothing under
//! `~/.claude`, `~/.codex`, `~/.config/opencode` or `~/.config/orca` is written.
//!
//! * claude gets `--settings <session settings>`; claude loads "more settings"
//!   (`claude --help`) and merges them over the user's own settings.
//! * opencode gets `OPENCODE_CONFIG_CONTENT` with a single plugin entry; that is
//!   an extra virtual config layer (OpenCode's `Config.load`) and its `plugins`
//!   arrays merge across layers, so the global config still loads.
//! * codex has no per-invocation way to add *trusted* hooks: hooks in
//!   `config.toml`/`hooks.json` are non-managed and must be reviewed with
//!   `/hooks` first, so a hook injected with `-c` would be skipped. It is
//!   launched without hooks and its status comes from `tui-idle` quiescence.
//!
//! The hook itself is a small shell script (and an equivalent opencode plugin)
//! that reads the endpoint file the runtime writes and POSTs the event to the
//! loopback listener. The script is shared by all agents that use it.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};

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

/// The per-session files and the environment/arguments that add hooks.
struct Prepared {
    script: PathBuf,
    endpoint: PathBuf,
    hooks: HookWiring,
}

/// What one agent needs on top of its normal configuration to report hooks.
struct HookWiring {
    env: BTreeMap<String, String>,
    /// claude's `--settings` file. Codex and opencode use no argument.
    settings: Option<PathBuf>,
}

/// Prepare the per-session directory, hook script and agent hook config, then
/// return the command line and environment.
pub fn prepare(kind: AgentKind, context: &LaunchContext<'_>) -> Result<LaunchPlan> {
    let prepared = prepare_session(kind, context)?;
    let mut env = hook_env(kind, context, &prepared.script, &prepared.endpoint);
    env.extend(prepared.hooks.env);
    Ok(LaunchPlan {
        argv: build_argv(
            kind,
            context.model,
            context.effort,
            prepared.hooks.settings.as_deref(),
        ),
        env,
    })
}

/// Hook wiring for a command typed into a terminal (`terminal create
/// --command claude`). The caller rewrites the command with [`inject_flags`]
/// when `argv_extra` is not empty.
pub struct PanePlan {
    pub env: BTreeMap<String, String>,
    pub argv_extra: Vec<String>,
}

/// Prepare the per-session hook files for a terminal that runs an agent command
/// but is not launched through [`prepare`]. It gets the same hook environment,
/// endpoint file and per-agent wiring, so a real claude typed into a terminal
/// gets its `--settings` too.
pub fn prepare_pane(kind: AgentKind, context: &LaunchContext<'_>) -> Result<PanePlan> {
    let prepared = prepare_session(kind, context)?;
    let mut env = hook_env(kind, context, &prepared.script, &prepared.endpoint);
    env.extend(prepared.hooks.env);
    let argv_extra = match prepared.hooks.settings {
        Some(path) => vec!["--settings".to_owned(), path.display().to_string()],
        None => Vec::new(),
    };
    Ok(PanePlan { env, argv_extra })
}

/// Insert extra arguments right after the program word of a shell command,
/// leaving any `env`/`exec` prefix and the user's own flags intact.
pub fn inject_flags(command: &str, flags: &[String]) -> String {
    if flags.is_empty() {
        return command.to_owned();
    }
    let Some((_, end)) = program_span(command) else {
        return command.to_owned();
    };
    let mut injected = String::new();
    for flag in flags {
        injected.push(' ');
        injected.push_str(&shell_single_quote(flag));
    }
    format!("{}{}{}", &command[..end], injected, &command[end..])
}

fn prepare_session(kind: AgentKind, context: &LaunchContext<'_>) -> Result<Prepared> {
    let session_dir = session_dir(context.data_dir, context.session_id);
    create_private_dir(&session_dir)?;
    let script = write_hook_script(context)?;
    let endpoint = write_endpoint_file(&session_dir, kind, context)?;
    let hooks = prepare_hook_config(kind, &session_dir, &script)?;
    Ok(Prepared {
        script,
        endpoint,
        hooks,
    })
}

/// The directory a session keeps its hook files in.
pub fn session_dir(data_dir: &Path, session_id: &str) -> PathBuf {
    data_dir.join("agent-sessions").join(session_id)
}

/// Add hooks without moving any agent config root. See the module docs for the
/// mechanism and its evidence.
fn prepare_hook_config(kind: AgentKind, session_dir: &Path, script: &Path) -> Result<HookWiring> {
    match kind {
        AgentKind::Claude => {
            let path = session_dir.join("claude-settings.json");
            write_claude_settings(&path, script)?;
            Ok(HookWiring {
                env: BTreeMap::new(),
                settings: Some(path),
            })
        }
        AgentKind::Codex => {
            // Hooks in config.toml or hooks.json are non-managed and skipped
            // until the owner trusts them with `/hooks`; `-c` cannot add a
            // trusted hook. Launching without hooks keeps `~/.codex` intact,
            // and `tui-idle` uses output quiescence for this agent.
            Ok(HookWiring {
                env: BTreeMap::new(),
                settings: None,
            })
        }
        AgentKind::Opencode => {
            let dir = session_dir.join("opencode-plugins").join("orca-status");
            let plugin = dir.join("index.js");
            write_private_dir_file(&dir, &plugin, opencode_plugin())?;
            let content = serde_json::json!({
                "plugins": [dir.display().to_string()],
            });
            let text =
                serde_json::to_string(&content).context("serialise the opencode config content")?;
            let mut env = BTreeMap::new();
            env.insert("OPENCODE_CONFIG_CONTENT".to_owned(), text);
            Ok(HookWiring {
                env,
                settings: None,
            })
        }
    }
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
    let (start, end) = program_span(command)?;
    let program = &command[start..end];
    if program.contains([';', '&', '|']) {
        return None;
    }
    let name = program.rsplit('/').next().unwrap_or(program);
    AgentKind::parse(name)
}

/// The byte range of the program word of a shell command, skipping `env`/`exec`
/// prefixes and `NAME=value` assignments. Shared by the recogniser and the
/// hook-flag injection so both agree on where the program is.
fn program_span(command: &str) -> Option<(usize, usize)> {
    let mut offset = 0;
    for word in command.split_whitespace() {
        let start = offset + command[offset..].find(word)?;
        let end = start + word.len();
        offset = end;
        if word == "env" || word == "exec" || word == "command" || is_assignment(word) {
            continue;
        }
        return Some((start, end));
    }
    None
}

/// `NAME=value`, the form a shell accepts before the program on a command line.
fn is_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r#"'\''"#))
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
    write_private_file_if_changed(&path, script)?;
    // Agents execute the script, they do not source it: a 0600 file fails with
    // "Permission denied" and no hook ever reaches the runtime.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("executable {}", path.display()))?;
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

fn write_claude_settings(path: &Path, script: &Path) -> Result<()> {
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
    // The file must survive a restart: the path is on claude's command line.
    // `--settings` merges these hooks over the user's own settings, it does not
    // replace the user's config directory.
    write_private_file_if_changed(path, &serde_json::to_string_pretty(&settings)?)?;
    Ok(())
}

/// The managed opencode status plugin. It resolves the hook endpoint from the
/// per-session endpoint file on every report, so a restarted runtime with a new
/// ephemeral port keeps working without restarting opencode.
fn opencode_plugin() -> &'static str {
    r#"// Managed by orca-rs. Reports opencode events to the runtime over loopback.
import { readFileSync } from "node:fs"

const endpoint = () => {
  let port = process.env.ORCA_AGENT_HOOK_PORT
  let token = process.env.ORCA_AGENT_HOOK_TOKEN
  const file = process.env.ORCA_AGENT_HOOK_ENDPOINT
  if (file) {
    try {
      for (const line of readFileSync(file, "utf8").split("\n")) {
        const match = line.match(/^ORCA_AGENT_HOOK_(PORT|TOKEN)='(.*)'$/)
        if (!match) continue
        if (match[1] === "PORT") port = match[2]
        else token = match[2]
      }
    } catch {}
  }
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
"#
}

fn quote_path(path: &Path) -> String {
    path.display().to_string().replace('\'', r#"'\''"#)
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

/// Write a file only when its contents changed, through a unique temporary file
/// and an atomic rename. Concurrent launches of the same agent share the hook
/// script, and must never see a half-written one.
fn write_private_file_if_changed(path: &Path, contents: &str) -> Result<()> {
    if std::fs::read_to_string(path).is_ok_and(|current| current == contents) {
        return Ok(());
    }
    let temp = temp_path(path);
    std::fs::write(&temp, contents).with_context(|| format!("write {}", temp.display()))?;
    std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("private {}", temp.display()))?;
    std::fs::rename(&temp, path).with_context(|| format!("rename {}", path.display()))?;
    Ok(())
}

/// Write a file inside a directory of its own, creating the directory first.
fn write_private_dir_file(dir: &Path, path: &Path, contents: &str) -> Result<()> {
    create_private_dir(dir)?;
    write_private_file_if_changed(path, contents)
}

fn temp_path(path: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let suffix = COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_owned());
    path.with_file_name(format!(".{name}.{}.{suffix}.tmp", std::process::id()))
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

    fn context<'a>(data_dir: &'a Path, session_id: &'a str) -> LaunchContext<'a> {
        LaunchContext {
            data_dir,
            session_id,
            token: "tok",
            pane_key: "pk",
            terminal_handle: "term_t",
            worktree_id: "w1",
            port: 1234,
            model: None,
            effort: None,
        }
    }

    #[test]
    fn prepare_writes_only_under_the_data_dir() {
        let dir = tempfile::tempdir().expect("temp dir");
        let plan = prepare(AgentKind::Claude, &context(dir.path(), "agent_test")).expect("prepare");
        assert_eq!(plan.env["ORCA_AGENT_HOOK_PORT"], "1234");
        assert_eq!(plan.env["ORCA_AGENT_HOOK_TOKEN"], "tok");
        assert_eq!(plan.argv[0], "claude");
        assert!(
            !plan.env.contains_key("CLAUDE_CONFIG_DIR"),
            "claude's config directory must not be moved: {:?}",
            plan.env
        );
        let settings = dir
            .path()
            .join("agent-sessions/agent_test/claude-settings.json");
        assert_eq!(
            plan.argv,
            vec![
                "claude".to_owned(),
                "--settings".to_owned(),
                settings.display().to_string()
            ]
        );
        assert!(settings.is_file());
        assert!(dir.path().join("agent-hooks/orca-agent-hook.sh").is_file());
        let text = std::fs::read_to_string(&settings).expect("settings");
        assert!(text.contains("SessionStart"));
        assert!(text.contains("PreToolUse"));
    }

    #[test]
    fn prepare_never_sets_config_or_credential_roots() {
        let dir = tempfile::tempdir().expect("temp dir");
        for kind in [AgentKind::Claude, AgentKind::Codex, AgentKind::Opencode] {
            let session = format!("agent_{}", kind.id());
            let plan = prepare(kind, &context(dir.path(), &session)).expect("prepare");
            for key in [
                "CLAUDE_CONFIG_DIR",
                "CODEX_HOME",
                "XDG_DATA_HOME",
                "XDG_STATE_HOME",
                "XDG_CACHE_HOME",
                "XDG_CONFIG_HOME",
            ] {
                assert!(
                    !plan.env.contains_key(key),
                    "{} must not redirect {key}: {:?}",
                    kind.id(),
                    plan.env
                );
            }
        }
    }

    #[test]
    fn codex_launch_keeps_its_home_and_adds_no_hooks() {
        let dir = tempfile::tempdir().expect("temp dir");
        let plan = prepare(AgentKind::Codex, &context(dir.path(), "agent_codex")).expect("prepare");
        assert!(!plan.env.contains_key("CODEX_HOME"));
        assert_eq!(plan.argv, vec!["codex".to_owned()]);
        let session = dir.path().join("agent-sessions/agent_codex");
        assert!(!session.join("codex-home").exists());
        assert!(!session.join("hooks.json").exists());
        assert!(!session.join("config.toml").exists());
    }

    #[test]
    fn opencode_adds_a_plugin_without_moving_state() {
        let dir = tempfile::tempdir().expect("temp dir");
        let plan =
            prepare(AgentKind::Opencode, &context(dir.path(), "agent_opencode")).expect("prepare");
        assert!(!plan.env.contains_key("OPENCODE_CONFIG_DIR"));
        assert_eq!(plan.env["ORCA_AGENT_HOOK_OPENCODE_TUI"], "1");
        let content: serde_json::Value =
            serde_json::from_str(&plan.env["OPENCODE_CONFIG_CONTENT"]).expect("content json");
        let plugin = content["plugins"][0].as_str().expect("plugin path");
        assert!(
            Path::new(plugin).starts_with(dir.path().join("agent-sessions/agent_opencode")),
            "the plugin must live under the session dir, got {plugin}"
        );
        assert!(Path::new(plugin).join("index.js").is_file());
        assert!(!dir
            .path()
            .join("agent-sessions/agent_opencode/opencode.json")
            .exists());
    }

    #[test]
    fn pane_plan_matches_the_launch_wiring() {
        let dir = tempfile::tempdir().expect("temp dir");
        let claude = prepare_pane(AgentKind::Claude, &context(dir.path(), "pane_claude"))
            .expect("claude pane");
        assert_eq!(claude.argv_extra[0], "--settings");
        assert!(claude.argv_extra[1].ends_with("claude-settings.json"));
        assert!(claude.env.contains_key("ORCA_AGENT_HOOK_ENDPOINT"));

        let opencode = prepare_pane(AgentKind::Opencode, &context(dir.path(), "pane_opencode"))
            .expect("opencode pane");
        assert!(opencode.argv_extra.is_empty());
        assert!(opencode.env.contains_key("OPENCODE_CONFIG_CONTENT"));

        let codex =
            prepare_pane(AgentKind::Codex, &context(dir.path(), "pane_codex")).expect("codex pane");
        assert!(codex.argv_extra.is_empty());
        assert!(!codex.env.contains_key("CODEX_HOME"));
    }

    #[test]
    fn injected_flags_follow_the_program_word() {
        let flags = vec!["--settings".to_owned(), "/tmp/a b.json".to_owned()];
        assert_eq!(
            inject_flags("claude --model sonnet", &flags),
            "claude '--settings' '/tmp/a b.json' --model sonnet"
        );
        assert_eq!(
            inject_flags("env FOO=bar claude", &flags),
            "env FOO=bar claude '--settings' '/tmp/a b.json'"
        );
        assert_eq!(inject_flags("vim", &[]), "vim");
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
