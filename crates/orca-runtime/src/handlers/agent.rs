//! The `agent.*`, `agentSession.*`, `preflight.*` and `settings.*` families.
//!
//! Phase 1 runs agents in terminal mode only (D4). A launch builds the agent's
//! command line and per-launch hook configuration, starts it through the same
//! PTY layer as `terminal.create`, and stores a session row so `agent.list`,
//! `agent.show` and `agent.read` work across a runtime restart. Hook events
//! arrive at [`crate::agent_hooks`] and drive the session status; nothing here
//! launches a real agent in a test.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;

use orca_proto::{codes, RpcError};
use orca_store::agents::{self, NewAgentSession};
use orca_store::terminals::{self, NewTerminal};
use orca_store::worktrees::WorktreeRow;
use serde_json::{json, Value};

use crate::agent_launch::{self, AgentKind, LaunchContext};
use crate::handlers::{new_id, open_store, params, register_async, selectors, terminal};
use crate::registry::{HandlerContext, Registry};
use crate::{ids, time};

/// Register every Phase-1 agent method.
pub fn register(registry: &mut Registry, context: &HandlerContext) {
    register_async(registry, "agent.launch", context, launch);
    register_async(registry, "agent.launchReplay", context, launch_replay);
    register_async(registry, "agent.list", context, list);
    register_async(registry, "agent.show", context, show);
    register_async(registry, "agent.read", context, read);
    register_async(registry, "agentSession.rename", context, rename);
    register_async(registry, "preflight.detectAgents", context, detect_agents);
    register_async(
        registry,
        "preflight.installedAgents",
        context,
        installed_agents,
    );
    register_async(
        registry,
        "settings.getAgentLaunch",
        context,
        get_agent_launch,
    );
}

// ---------------------------------------------------------------------------
// launch
// ---------------------------------------------------------------------------

struct LaunchRequest {
    agent: AgentKind,
    worktree: String,
    operation_id: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    prompt: Option<String>,
}

impl LaunchRequest {
    fn parse(params: &serde_json::Map<String, Value>) -> Result<Self, RpcError> {
        if params.contains_key("surface") {
            return Err(RpcError::new(
                "incompatible_runtime",
                "This Orca host cannot start an agent as a chat or a terminal on request. \
                 Update Orca on the execution host, or omit --surface.",
            ));
        }
        let agent_name = params::required_str(params, "agent")?;
        let agent = AgentKind::parse(&agent_name).ok_or_else(|| {
            RpcError::new(
                codes::INVALID_ARGUMENT,
                format!("Unknown TUI agent {agent_name:?}"),
            )
        })?;
        let target = params::optional_object(params, "target")?;
        let kind = target
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("existing");
        if kind != "existing" {
            return Err(RpcError::new(
                "incompatible_runtime",
                format!("This Orca host cannot launch an agent for target kind {kind:?}."),
            ));
        }
        let worktree = target
            .get("worktree")
            .and_then(Value::as_str)
            .ok_or_else(|| params::invalid("target.worktree", "is required"))?
            .to_owned();
        let operation_id = if params.contains_key("operationId") {
            params::optional_str(params, "operationId")?
        } else {
            None
        };
        Ok(Self {
            agent,
            worktree,
            operation_id,
            model: params::optional_str(params, "model")?,
            effort: params::optional_str(params, "effort")?,
            prompt: prompt_text(params)?,
        })
    }
}

fn prompt_text(params: &serde_json::Map<String, Value>) -> Result<Option<String>, RpcError> {
    match params.get("prompt") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if !text.is_empty() => Ok(Some(text.clone())),
        Some(Value::String(_)) => Ok(None),
        Some(Value::Object(object)) => Ok(object
            .get("text")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)),
        Some(_) => Err(params::invalid("prompt", "must be a string or an object")),
    }
}

async fn launch(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let request = LaunchRequest::parse(&params::object(params)?)?;
    start_session(&context, request).await
}

async fn launch_replay(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let request = LaunchRequest::parse(&params::object(params)?)?;
    let operation_id = request
        .operation_id
        .clone()
        .ok_or_else(|| params::invalid("operationId", "is required for agent.launchReplay"))?;
    // A retry with the same id must return the same session without starting a
    // second agent.
    if let Ok(store) = open_store(&context) {
        if let Some(existing) = agents::find_by_operation(store.connection(), &operation_id)
            .map_err(selectors::store_error)?
        {
            return Ok(launch_result(&existing, Some(&operation_id)));
        }
    }
    start_session(&context, request).await
}

async fn start_session(
    context: &HandlerContext,
    request: LaunchRequest,
) -> Result<Value, RpcError> {
    let worktree = {
        let store = open_store(context)?;
        terminal::resolve_worktree(store.connection(), &request.worktree)?
    };
    let handle = new_id(ids::terminal_handle())?;
    let pane_key = new_id(ids::pane_key())?;
    let session_id = new_id(ids::agent_session_id())?;
    let token = new_id(ids::hook_token())?;
    let operation_id = request.operation_id.as_deref();

    // The version probe can take up to 2 s, so it is awaited here and not in
    // `prepare`, which the handlers call on a runtime thread.
    let opencode_major = if request.agent == AgentKind::Opencode {
        agent_launch::installed_opencode_major(request.agent.binary()).await
    } else {
        None
    };
    let plan = {
        let launch_context = LaunchContext {
            data_dir: &context.data_dir,
            session_id: &session_id,
            token: &token,
            pane_key: &pane_key,
            terminal_handle: &handle,
            worktree_id: &worktree.id,
            port: context.hooks.port(),
            model: request.model.as_deref(),
            effort: request.effort.as_deref(),
            opencode_major,
        };
        agent_launch::prepare(request.agent, &launch_context).map_err(|error| {
            RpcError::new(
                codes::INTERNAL_ERROR,
                format!(
                    "could not prepare the {} launch: {error}",
                    request.agent.id()
                ),
            )
        })?
    };

    insert_rows(
        context,
        &request,
        &worktree,
        &handle,
        &pane_key,
        &session_id,
        &token,
        operation_id,
    )?;
    // Register before the child can run its first hook.
    context.hooks.register(&token, &session_id, &pane_key);
    let spawned =
        terminal::spawn_agent_pty(context, &worktree, &handle, &pane_key, plan.argv, &plan.env)
            .await;
    let created = match spawned {
        Ok(created) => created,
        Err(error) => {
            context.hooks.unregister(&token);
            if let Ok(store) = open_store(context) {
                let _ = terminals::delete(store.connection(), &handle);
            }
            return Err(error);
        }
    };
    if let Some(prompt) = request.prompt.as_deref() {
        deliver_prompt(context, &created.pty_id, prompt).await;
    }
    let store = open_store(context)?;
    let row = agents::find(store.connection(), &session_id)
        .map_err(selectors::store_error)?
        .ok_or_else(|| RpcError::new(codes::INTERNAL_ERROR, "the agent session row disappeared"))?;
    Ok(launch_result(&row, operation_id))
}

#[allow(clippy::too_many_arguments)]
fn insert_rows(
    context: &HandlerContext,
    request: &LaunchRequest,
    worktree: &WorktreeRow,
    handle: &str,
    pane_key: &str,
    session_id: &str,
    token: &str,
    operation_id: Option<&str>,
) -> Result<(), RpcError> {
    let store = open_store(context)?;
    let connection = store.connection();
    let now = time::now_millis();
    terminals::insert(
        connection,
        &NewTerminal {
            handle,
            worktree_id: Some(&worktree.id),
            pane_key,
            title: Some(request.agent.id()),
            created_at: now,
        },
    )
    .map_err(selectors::store_error)?;
    agents::insert(
        connection,
        &NewAgentSession {
            id: session_id,
            terminal_handle: handle,
            worktree_id: &worktree.id,
            agent: request.agent.id(),
            name: None,
            status: "starting",
            launch_token: token,
            operation_id,
            created_at: now,
        },
    )
    .map_err(selectors::store_error)?;
    Ok(())
}

async fn deliver_prompt(context: &HandlerContext, pty_id: &str, prompt: &str) {
    let Ok(daemon) = orca_ptyd::client::Client::connect(&context.data_dir).await else {
        return;
    };
    let mut line = prompt.to_owned();
    line.push('\n');
    let _ = daemon.write(pty_id, line.as_bytes()).await;
}

fn launch_result(row: &agents::AgentSessionRow, operation_id: Option<&str>) -> Value {
    let mut result = json!({
        "outcome": { "kind": "terminal", "handle": row.terminal_handle },
        "receipt": { "detail": format!("Started {} in terminal {}", row.agent, row.terminal_handle) },
        "worktreeId": row.worktree_id,
        "agentSessionId": row.id,
    });
    if let Some(operation_id) = operation_id {
        result["operationId"] = json!(operation_id);
    }
    result
}

// ---------------------------------------------------------------------------
// list / show / read
// ---------------------------------------------------------------------------

fn worktree_map(
    connection: &orca_store::rusqlite::Connection,
) -> Result<BTreeMap<String, WorktreeRow>, RpcError> {
    let rows = orca_store::worktrees::list(connection, None).map_err(selectors::store_error)?;
    Ok(rows.into_iter().map(|row| (row.id.clone(), row)).collect())
}

fn pane_key(connection: &orca_store::rusqlite::Connection, handle: &str) -> Option<String> {
    orca_store::terminals::find(connection, handle)
        .ok()
        .flatten()
        .map(|terminal| terminal.pane_key)
}

fn session_summary(
    row: &agents::AgentSessionRow,
    worktrees: &BTreeMap<String, WorktreeRow>,
    pane_key: Option<String>,
) -> Value {
    let worktree = worktrees.get(&row.worktree_id);
    json!({
        "orcaSessionId": row.id,
        "kind": "terminal",
        "agent": row.agent,
        "state": row.status,
        "worktreeId": row.worktree_id,
        "workspace": worktree
            .map(|row| row.display_name.clone().unwrap_or_else(|| row.name.clone()))
            .unwrap_or_else(|| row.worktree_id.clone()),
        "paneKey": pane_key,
        "title": row.name.clone().or_else(|| worktree.map(|row| row.name.clone())),
        "lastAssistantMessage": row.last_assistant_message,
        "updatedAt": row.updated_at,
    })
}

async fn list(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let worktree_id = params::optional_str(&params, "worktreeId")?;
    let state = params::optional_str(&params, "state")?;
    let (rows, worktrees, panes) = {
        let store = open_store(&context)?;
        let connection = store.connection();
        let rows = agents::list(connection, worktree_id.as_deref(), state.as_deref())
            .map_err(selectors::store_error)?;
        let panes = rows
            .iter()
            .map(|row| (row.id.clone(), pane_key(connection, &row.terminal_handle)))
            .collect::<BTreeMap<_, _>>();
        (rows, worktree_map(connection)?, panes)
    };
    let agents = rows
        .iter()
        .map(|row| session_summary(row, &worktrees, panes.get(&row.id).cloned().flatten()))
        .collect::<Vec<_>>();
    Ok(json!({
        "agents": agents,
        "truncated": false,
        "hostScope": { "hostIds": ["local"], "omittedHostIds": [] },
    }))
}

async fn show(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let id = params::required_str(&params, "id")?;
    let (row, worktrees, pane) = {
        let store = open_store(&context)?;
        let connection = store.connection();
        let row = agents::find(connection, &id)
            .map_err(selectors::store_error)?
            .ok_or_else(|| unknown_agent(&id))?;
        let pane = pane_key(connection, &row.terminal_handle);
        (row, worktree_map(connection)?, pane)
    };
    let place = session_summary(&row, &worktrees, pane);
    Ok(json!({
        "orcaSessionId": row.id,
        "kind": row.kind,
        "agent": row.agent,
        "places": [place],
    }))
}

async fn read(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let id = params::required_str(&params, "id")?;
    let limit = params::optional_u64(&params, "limit")?
        .map(|limit| limit.clamp(1, 100) as usize)
        .unwrap_or(20);
    let (row, events) = {
        let store = open_store(&context)?;
        let connection = store.connection();
        let row = agents::find(connection, &id)
            .map_err(selectors::store_error)?
            .ok_or_else(|| unknown_agent(&id))?;
        let events =
            agents::recent_messages(connection, &id, limit).map_err(selectors::store_error)?;
        (row, events)
    };
    let mut entries = events
        .iter()
        .map(|event| {
            json!({
                "kind": "message",
                "role": event.role,
                "text": event.text,
            })
        })
        .collect::<Vec<_>>();
    entries.extend(transcript_entries(&row));
    let mut result = json!({
        "orcaSessionId": row.id,
        "kind": "terminal",
        "agent": row.agent,
        "source": "hooks",
        "entries": entries,
        "limited": false,
    });
    result["state"] = json!(row.status);
    Ok(result)
}

/// Turn entries from the agent's own transcript. A hook may report a path, but
/// the runtime accepts only a `.jsonl` file that resolves (after symlinks and
/// `..`) to a file under that agent's own transcripts root:
///
/// * claude: `~/.claude/projects/…`
/// * codex: `~/.codex/sessions/…` and `~/.codex/archived_sessions/…`
/// * opencode: `~/.local/share/opencode/storage/…` (listed for completeness;
///   opencode stores JSON rather than `.jsonl`, so nothing there is read)
///
/// Anything else — `/etc/passwd`, `~/.ssh/id_rsa`, a lexical `..` escape, a
/// symlink out of the root — is never opened.
///
/// The roots come from `$HOME` alone. A user-set `CLAUDE_CONFIG_DIR` or
/// `CODEX_HOME` is honoured by the agent itself but **not** by this lookup, so a
/// transcript moved by one of those variables is not read (a documented
/// departure in `docs/protocol/capability-matrix.md` §7).
fn transcript_entries(row: &agents::AgentSessionRow) -> Vec<Value> {
    let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
        return Vec::new();
    };
    transcript_entries_in(row, &home)
}

fn transcript_entries_in(row: &agents::AgentSessionRow, home: &std::path::Path) -> Vec<Value> {
    let Some(path) = row.transcript_path.as_deref() else {
        return Vec::new();
    };
    let path = std::path::Path::new(path);
    if path.extension().and_then(|extension| extension.to_str()) != Some("jsonl") {
        return Vec::new();
    }
    let Ok(candidate) = path.canonicalize() else {
        return Vec::new();
    };
    let roots = transcript_roots(&row.agent, home);
    if !roots.iter().any(|root| candidate.starts_with(root)) {
        return Vec::new();
    }
    if !candidate.is_file() {
        return Vec::new();
    }
    const MAX_TRANSCRIPT_BYTES: u64 = 8 * 1024 * 1024;
    let Ok(metadata) = candidate.metadata() else {
        return Vec::new();
    };
    if metadata.len() > MAX_TRANSCRIPT_BYTES {
        return Vec::new();
    }
    let Ok(text) = std::fs::read_to_string(&candidate) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|entry| {
            let role = entry
                .get("role")
                .or_else(|| entry.get("type"))
                .or_else(|| entry.get("message").and_then(|message| message.get("role")))
                .and_then(Value::as_str)?;
            let role = match role {
                "user" | "assistant" | "system" => role,
                _ => return None,
            };
            let text = entry
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| content_text(entry.get("content")?))
                .or_else(|| content_text(entry.get("message")?.get("content")?))?;
            Some(json!({ "kind": "message", "role": role, "text": text }))
        })
        .collect()
}

/// The canonical transcript roots an agent may read, when they exist.
fn transcript_roots(agent: &str, home: &std::path::Path) -> Vec<std::path::PathBuf> {
    let candidates: Vec<std::path::PathBuf> = match agent {
        "claude" => vec![home.join(".claude").join("projects")],
        "codex" => vec![
            home.join(".codex").join("sessions"),
            home.join(".codex").join("archived_sessions"),
        ],
        "opencode" => vec![home
            .join(".local")
            .join("share")
            .join("opencode")
            .join("storage")],
        _ => Vec::new(),
    };
    candidates
        .into_iter()
        .filter_map(|root| root.canonicalize().ok())
        .collect()
}

fn content_text(content: &Value) -> Option<String> {
    match content {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Array(blocks) => {
            let text = blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n");
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

fn unknown_agent(id: &str) -> RpcError {
    RpcError::new("agent_unknown", format!("No agent {id} on this Orca."))
}

// ---------------------------------------------------------------------------
// agentSession.rename
// ---------------------------------------------------------------------------

async fn rename(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let session_id = params::required_str(&params, "sessionId")?;
    let name = params::required_str(&params, "name")?;
    let visible = name.trim();
    let applied = !visible.is_empty();
    {
        let store = open_store(&context)?;
        let connection = store.connection();
        let row = agents::find(connection, &session_id)
            .map_err(selectors::store_error)?
            .ok_or_else(|| {
                RpcError::new(
                    "agent_session_identity_required",
                    format!("No chat with session id {session_id} on this host."),
                )
            })?;
        agents::set_name(
            connection,
            &row.id,
            applied.then_some(visible),
            time::now_millis(),
        )
        .map_err(selectors::store_error)?;
    }
    Ok(json!({ "applied": applied, "name": visible }))
}

// ---------------------------------------------------------------------------
// preflight / settings
// ---------------------------------------------------------------------------

/// Agent ids this host can find on `PATH`.
fn detected_agents() -> Vec<&'static str> {
    ["claude", "codex", "opencode"]
        .into_iter()
        .filter(|binary| on_path(binary))
        .collect()
}

fn on_path(binary: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|directory| {
        let candidate = directory.join(binary);
        candidate
            .metadata()
            .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    })
}

fn agent_label(id: &str) -> &'static str {
    match id {
        "claude" => "Claude",
        "codex" => "Codex",
        "opencode" => "OpenCode",
        _ => "Agent",
    }
}

async fn detect_agents(
    _context: HandlerContext,
    _params: Option<Value>,
) -> Result<Value, RpcError> {
    let agents = detected_agents()
        .into_iter()
        .map(|id| {
            json!({
                "id": id,
                "name": agent_label(id),
                "default": false,
            })
        })
        .collect::<Vec<_>>();
    Ok(Value::Array(agents))
}

async fn installed_agents(
    _context: HandlerContext,
    _params: Option<Value>,
) -> Result<Value, RpcError> {
    Ok(json!({
        "agents": detected_agents(),
        "settings": {
            "disabledTuiAgents": [],
            "defaultTuiAgent": Value::Null,
        },
    }))
}

async fn get_agent_launch(
    _context: HandlerContext,
    _params: Option<Value>,
) -> Result<Value, RpcError> {
    Ok(json!({ "settings": {} }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(transcript: Option<&str>) -> agents::AgentSessionRow {
        agents::AgentSessionRow {
            id: "agent_1".into(),
            terminal_handle: "term_1".into(),
            worktree_id: "w1".into(),
            agent: "claude".into(),
            kind: "terminal".into(),
            name: None,
            status: "idle".into(),
            launch_token: "tok".into(),
            provider_session_id: None,
            transcript_path: transcript.map(str::to_owned),
            operation_id: None,
            last_assistant_message: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn a_transcript_under_the_agents_root_becomes_entries() {
        let home = tempfile::tempdir().expect("home");
        let dir = home.path().join(".claude/projects/project");
        std::fs::create_dir_all(&dir).expect("project dir");
        let path = dir.join("transcript.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
                "{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"hello\"}]}\n",
                "not json at all\n",
            ),
        )
        .expect("write transcript");
        let entries: Vec<Value> =
            transcript_entries_in(&session(Some(&path.display().to_string())), home.path());
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["role"], "user");
        assert_eq!(entries[0]["text"], "hi");
        assert_eq!(entries[1]["role"], "assistant");
        assert_eq!(entries[1]["text"], "hello");
    }

    #[test]
    fn transcripts_outside_the_agents_root_are_not_read() {
        let home = tempfile::tempdir().expect("home");
        let outside = tempfile::tempdir().expect("outside");
        let path = outside.path().join("transcript.jsonl");
        std::fs::write(&path, "{\"role\":\"assistant\",\"text\":\"secret\"}\n").expect("write");
        assert!(
            transcript_entries_in(&session(Some(&path.display().to_string())), home.path())
                .is_empty()
        );
    }

    #[test]
    fn sensitive_paths_are_rejected() {
        let home = tempfile::tempdir().expect("home");
        for path in ["/etc/passwd", "/etc/shadow", "/home/x/.ssh/id_rsa"] {
            assert!(
                transcript_entries_in(&session(Some(path)), home.path()).is_empty(),
                "{path} must not be read"
            );
        }
    }

    #[test]
    fn a_dot_dot_escape_is_rejected() {
        let home = tempfile::tempdir().expect("home");
        let root = home.path().join(".claude/projects");
        std::fs::create_dir_all(root.join("project")).expect("root");
        std::fs::write(
            home.path().join("secret.jsonl"),
            "{\"role\":\"user\",\"text\":\"x\"}\n",
        )
        .expect("write");
        // `root/project/../..` resolves to the home dir, outside the root.
        let lexical = root.join("project").join("../../secret.jsonl");
        assert!(
            transcript_entries_in(&session(Some(&lexical.display().to_string())), home.path())
                .is_empty(),
            "a `..` escape must be rejected"
        );
    }

    #[test]
    fn a_symlink_out_of_the_agents_root_is_rejected() {
        let home = tempfile::tempdir().expect("home");
        let root = home.path().join(".claude/projects");
        std::fs::create_dir_all(&root).expect("root");
        let outside = home.path().join("outside.jsonl");
        std::fs::write(&outside, "{\"role\":\"assistant\",\"text\":\"secret\"}\n").expect("write");
        let link = root.join("link.jsonl");
        std::os::unix::fs::symlink(&outside, &link).expect("symlink");
        assert!(
            transcript_entries_in(&session(Some(&link.display().to_string())), home.path())
                .is_empty(),
            "a symlink escape must be rejected"
        );
    }

    #[test]
    fn a_non_jsonl_transcript_is_rejected() {
        let home = tempfile::tempdir().expect("home");
        let root = home.path().join(".claude/projects");
        std::fs::create_dir_all(&root).expect("root");
        let path = root.join("notes.txt");
        std::fs::write(&path, "{\"role\":\"user\",\"text\":\"x\"}\n").expect("write");
        assert!(
            transcript_entries_in(&session(Some(&path.display().to_string())), home.path())
                .is_empty()
        );
    }
}
