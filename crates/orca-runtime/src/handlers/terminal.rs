//! The `terminal.*` method family.
//!
//! A terminal is a durable row — the stable `term_<uuid>` handle the CLI uses,
//! its worktree and its titles — plus a PTY owned by `orca-ptyd`. The daemon
//! outlives the runtime, so the row is what lets a restarted runtime reattach to
//! the same child instead of spawning a new one.
//!
//! Output is read from the daemon's scrollback ring by byte offset. The CLI's
//! cursor is opaque, so it is simply the PTY's byte offset: a read from a cursor
//! returns only the bytes produced after it, and a cursor older than the
//! retained ring is reported as truncated instead of silently restarting.

use std::collections::BTreeMap;
use std::time::Duration;

use orca_proto::{codes, RpcError};
use orca_ptyd::client::{Client, ConnectOptions, RpcError as PtyRpcError};
use orca_ptyd::protocol::{EventFrame, ExitStatus};
use orca_ptyd::{codec, CreateParams};
use orca_store::agents::{self, AgentSessionRow, NewAgentSession};
use orca_store::rusqlite::Connection;
use orca_store::terminals::{self, NewTerminal, TerminalRow};
use orca_store::worktrees::{self, WorktreeRow};
use serde_json::{json, Value};

use crate::handlers::{new_id, open_store, params, register_async, selectors};
use crate::registry::{HandlerContext, Registry};
use crate::{ids, time};

/// Lines a read returns when the caller does not ask for a count.
const DEFAULT_READ_LINES: usize = 120;
/// Most lines one read will return, however large `limit` is.
const MAX_READ_LINES: usize = 5_000;
/// Bytes of raw output one read will return before it stops at a line boundary.
const MAX_READ_BYTES: usize = 1024 * 1024;
/// `terminal.wait` never blocks longer than this, even when asked to: the CLI
/// gives up after 300 s, so replying just inside that is better than a dropped
/// request.
const MAX_WAIT: Duration = Duration::from_millis(295_000);
/// Characters of the most recent output line shown as a list preview.
const PREVIEW_CHARS: usize = 200;

/// Register every `terminal.*` method.
pub fn register(registry: &mut Registry, context: &HandlerContext) {
    register_async(registry, "terminal.create", context, create);
    register_async(registry, "terminal.list", context, list);
    register_async(registry, "terminal.show", context, show);
    register_async(registry, "terminal.read", context, read);
    register_async(registry, "terminal.send", context, send);
    register_async(registry, "terminal.wait", context, wait);
    register_async(registry, "terminal.close", context, close);
    register_async(registry, "terminal.stop", context, stop);
    register_async(registry, "terminal.closeAll", context, close_all);
    register_async(registry, "terminal.rename", context, rename);
    register_async(registry, "terminal.setPaneTitle", context, set_pane_title);
    register_async(registry, "terminal.resolveActive", context, resolve_active);
    register_async(
        registry,
        "terminal.resolveIdentity",
        context,
        resolve_identity,
    );
    register_async(registry, "terminal.resolvePane", context, resolve_pane);
    super::terminal_daemon::register(registry, context);
}

// ---------------------------------------------------------------------------
// Daemon and store plumbing
// ---------------------------------------------------------------------------

/// Attach to the data folder's daemon without starting one.
///
/// Read paths (`list`, `show`, `resolve*`, `severedStatus`) must never spawn a
/// daemon: doing so would turn a status command into a lifecycle event and
/// hide that the old daemon is gone.
pub(crate) async fn connect(context: &HandlerContext) -> Result<Client, RpcError> {
    Client::connect(&context.data_dir)
        .await
        .map_err(|error| pty_unavailable(&error))
}

/// Attach to the daemon, starting it when this is the first terminal.
///
/// Only `terminal.create` may do this: a daemon's environment is fixed at its
/// first spawn, so a read-only request must never decide what it inherits.
///
/// The packaged unit sets `server.ptyd_systemd_scope`, which launches the daemon
/// in its own transient systemd scope; the default is a plain detached child.
async fn connect_or_spawn(context: &HandlerContext) -> Result<Client, RpcError> {
    let options = ConnectOptions {
        systemd_scope: context.ptyd_systemd_scope,
        ..ConnectOptions::default()
    };
    Client::connect_or_spawn_with(&context.data_dir, options)
        .await
        .map_err(|error| pty_unavailable(&error))
}

/// A failure to reach the daemon at all. Shared with `terminal_daemon`.
pub(super) fn pty_unavailable(error: &anyhow::Error) -> RpcError {
    RpcError::new(
        codes::INTERNAL_ERROR,
        format!("could not reach the terminal daemon: {error}"),
    )
}

/// Map a daemon error onto the runtime's error vocabulary. A PTY the daemon
/// does not know is `terminal_gone`, which the CLI already understands.
fn pty_error(error: anyhow::Error) -> RpcError {
    match error.downcast_ref::<PtyRpcError>() {
        Some(rpc) => RpcError::new(pty_code(&rpc.code), rpc.message.clone()),
        None => pty_unavailable(&error),
    }
}

fn pty_code(code: &str) -> &'static str {
    match code {
        "not_found" => "terminal_gone",
        "pty_exited" => "terminal_exited",
        "unauthorized" => codes::UNAUTHORIZED,
        _ => codes::INTERNAL_ERROR,
    }
}

fn pty_is_missing(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<PtyRpcError>()
        .is_some_and(|rpc| rpc.code == "not_found")
}

fn not_found(handle: &str) -> RpcError {
    RpcError::new(
        "terminal_not_found",
        format!("No terminal matched {handle:?}"),
    )
}

/// Resolve a terminal selector. The CLI passes the raw handle; `handle:`/`id:`
/// prefixes are accepted too so a selector never has to be special-cased.
fn find_terminal(connection: &Connection, selector: &str) -> Result<TerminalRow, RpcError> {
    let handle = selector
        .strip_prefix("handle:")
        .or_else(|| selector.strip_prefix("id:"))
        .unwrap_or(selector);
    terminals::find(connection, handle)
        .map_err(selectors::store_error)?
        .ok_or_else(|| not_found(selector))
}

/// Resolve the worktree a terminal belongs to. `current`/`active` are only
/// meaningful with a directory, which these wire params do not carry; the CLI
/// resolves them before calling, and the stored active flag is the fallback.
pub(crate) fn resolve_worktree(
    connection: &Connection,
    selector: &str,
) -> Result<WorktreeRow, RpcError> {
    if selector != "active" && selector != "current" {
        return selectors::worktree(connection, selector, None);
    }
    let rows = worktrees::list(connection, None).map_err(selectors::store_error)?;
    let mut active = rows.into_iter().filter(|row| row.active);
    match (active.next(), active.next()) {
        (Some(row), None) => Ok(row),
        _ => Err(RpcError::new(
            codes::SELECTOR_NOT_FOUND,
            format!(
                "No single worktree is marked active; pass {selector:?} with a concrete selector"
            ),
        )),
    }
}

fn now() -> i64 {
    time::now_millis()
}

// ---------------------------------------------------------------------------
// Observation
// ---------------------------------------------------------------------------

/// What the daemon says about a terminal's PTY.
enum Observation {
    /// The PTY exists; `bytes` is the retained scrollback, `cursor` the offset
    /// just past the last byte produced.
    Pty {
        cursor: u64,
        bytes: Vec<u8>,
        exited: bool,
        exit: Option<ExitStatus>,
    },
    /// The row names a PTY the daemon does not have (a daemon restart).
    Missing,
}

impl Observation {
    fn exited(&self) -> bool {
        match self {
            Self::Pty { exited, .. } => *exited,
            Self::Missing => true,
        }
    }

    fn bytes(&self) -> &[u8] {
        match self {
            Self::Pty { bytes, .. } => bytes,
            Self::Missing => &[],
        }
    }

    fn cursor(&self) -> u64 {
        match self {
            Self::Pty { cursor, .. } => *cursor,
            Self::Missing => 0,
        }
    }

    fn status(&self) -> &'static str {
        if self.exited() {
            "exited"
        } else {
            "running"
        }
    }
}

async fn observe(client: &Client, row: &TerminalRow) -> Result<Observation, RpcError> {
    let Some(pty_id) = row.pty_id.as_deref() else {
        return Ok(Observation::Missing);
    };
    match client.snapshot(pty_id).await {
        Ok(snapshot) => {
            let bytes = codec::decode(&snapshot.data).map_err(|error| {
                RpcError::new(
                    codes::INTERNAL_ERROR,
                    format!("terminal daemon returned undecodable scrollback: {error}"),
                )
            })?;
            Ok(Observation::Pty {
                cursor: snapshot.cursor,
                bytes,
                exited: snapshot.exited,
                exit: snapshot.exit_status,
            })
        }
        Err(error) if pty_is_missing(&error) => Ok(Observation::Missing),
        Err(error) => Err(pty_error(error)),
    }
}

/// Bring the stored row in line with what the daemon just said, then return it.
fn record_observation(
    connection: &Connection,
    row: &TerminalRow,
    observation: &Observation,
) -> Result<TerminalRow, RpcError> {
    match observation {
        Observation::Missing => {
            if row.pty_id.is_some() {
                terminals::forget_pty(connection, &row.handle, now())
                    .map_err(selectors::store_error)?;
            }
        }
        Observation::Pty { exit, exited, .. } => {
            let status = if *exited { "exited" } else { "running" };
            if row.status != status {
                let (code, signal) = exit
                    .map(|status| (status.code, status.signal))
                    .unwrap_or((None, None));
                terminals::set_exit(connection, &row.handle, status, code, signal, now())
                    .map_err(selectors::store_error)?;
            }
        }
    }
    terminals::find(connection, &row.handle)
        .map_err(selectors::store_error)?
        .ok_or_else(|| not_found(&row.handle))
}

fn exit_code(status: ExitStatus) -> Option<i32> {
    status
        .code
        .or_else(|| status.signal.map(|signal| 128 + signal))
}

// ---------------------------------------------------------------------------
// create
// ---------------------------------------------------------------------------

/// The parts of a `terminal.create` request the handler needs.
struct CreateRequest {
    worktree: String,
    command: Option<String>,
    title: Option<String>,
    env: BTreeMap<String, String>,
}

impl CreateRequest {
    fn parse(params: &serde_json::Map<String, Value>) -> Result<Self, RpcError> {
        if let Some(shell) = params::optional_str(params, "shell")? {
            return Err(RpcError::new(
                codes::INVALID_ARGUMENT,
                format!(
                    "This host does not support terminal shell selection (requested {shell:?}); \
                     it runs the login shell. Omit --shell."
                ),
            ));
        }
        let mut env = BTreeMap::new();
        for (key, value) in params::optional_object(params, "env")? {
            let Some(value) = value.as_str() else {
                return Err(params::invalid("env", &format!("{key:?} must be a string")));
            };
            env.insert(key, value.to_owned());
        }
        Ok(Self {
            worktree: params::required_str(params, "worktree")?,
            command: params::optional_str(params, "command")?,
            title: params::optional_str(params, "title")?,
            env,
        })
    }
}

/// The terminal row and, when the command runs an agent, the session that
/// makes its hooks and `tui-idle` status work.
struct NewTerminalRows {
    worktree: WorktreeRow,
    handle: String,
    pane_key: String,
    agent_session: Option<AgentSessionRow>,
    injected_env: BTreeMap<String, String>,
    /// The command to type into the new shell, with per-launch hook flags added.
    command: Option<String>,
}

async fn create(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let request = CreateRequest::parse(&params::object(params)?)?;
    let rows = insert_terminal_row(&context, &request).await?;
    let daemon = connect_or_spawn(&context).await?;
    let spawned = spawn_pty(&context, &daemon, &rows, &request).await;
    let created = match spawned {
        Ok(created) => created,
        Err(error) => {
            // A failed spawn must not leave a handle behind that can never run.
            if let Ok(store) = open_store(&context) {
                let _ = terminals::delete(store.connection(), &rows.handle);
            }
            if let Some(session) = &rows.agent_session {
                context.hooks.unregister(&session.launch_token);
            }
            return Err(error);
        }
    };
    let warning = match rows.command.as_deref() {
        Some(command) => write_initial_command(&daemon, &created.pty_id, command).await,
        None => None,
    };
    Ok(created_response(
        &rows.handle,
        &created,
        request.title,
        warning,
    ))
}

/// Insert the durable rows before anything is spawned, so a handle exists even
/// while the PTY is starting.
///
/// A command whose first word is `claude`, `codex` or `opencode` is an agent
/// terminal even without `agent.launch`: it gets a session row and the per-pane
/// hook environment, so `agent.list`, `agent.read` and `terminal wait --for
/// tui-idle` work for it too.
async fn insert_terminal_row(
    context: &HandlerContext,
    request: &CreateRequest,
) -> Result<NewTerminalRows, RpcError> {
    let agent = request
        .command
        .as_deref()
        .and_then(crate::agent_launch::agent_from_command);
    // Probe before the store is opened: a rusqlite connection is not `Send`, so
    // it must not be held across this await.
    let opencode_major = match agent {
        Some(crate::agent_launch::AgentKind::Opencode) => {
            crate::agent_launch::installed_opencode_major("opencode").await
        }
        _ => None,
    };
    let store = open_store(context)?;
    let connection = store.connection();
    let worktree = resolve_worktree(connection, &request.worktree)?;
    let handle = new_id(ids::terminal_handle())?;
    let pane_key = new_id(ids::pane_key())?;
    terminals::insert(
        connection,
        &NewTerminal {
            handle: &handle,
            worktree_id: Some(&worktree.id),
            pane_key: &pane_key,
            title: request.title.as_deref(),
            created_at: now(),
        },
    )
    .map_err(selectors::store_error)?;

    let Some(kind) = agent else {
        return Ok(NewTerminalRows {
            worktree,
            handle,
            pane_key,
            agent_session: None,
            injected_env: BTreeMap::new(),
            command: request.command.clone(),
        });
    };
    let session_id = new_id(ids::agent_session_id())?;
    let token = new_id(ids::hook_token())?;
    let launch_context = crate::agent_launch::LaunchContext {
        data_dir: &context.data_dir,
        session_id: &session_id,
        token: &token,
        pane_key: &pane_key,
        terminal_handle: &handle,
        worktree_id: &worktree.id,
        port: context.hooks.port(),
        model: None,
        effort: None,
        opencode_major,
    };
    // The same per-launch hook wiring an `agent.launch` gets: claude a
    // `--settings` file, opencode the plugin content config. A real claude
    // typed into a terminal otherwise never reports, and `wait --for tui-idle`
    // would run to its timeout.
    let pane = crate::agent_launch::prepare_pane(kind, &launch_context).map_err(|error| {
        RpcError::new(
            codes::INTERNAL_ERROR,
            format!("could not prepare the {} hooks: {error}", kind.id()),
        )
    })?;
    let command = request
        .command
        .as_deref()
        .map(|command| crate::agent_launch::inject_flags(command, &pane.argv_extra));
    let session = agents::insert(
        connection,
        &NewAgentSession {
            id: &session_id,
            terminal_handle: &handle,
            worktree_id: &worktree.id,
            agent: kind.id(),
            name: None,
            status: "starting",
            launch_token: &token,
            operation_id: None,
            created_at: now(),
        },
    )
    .map_err(selectors::store_error)?;
    context.hooks.register(&token, &session.id, &pane_key);
    Ok(NewTerminalRows {
        worktree,
        handle,
        pane_key,
        agent_session: Some(session),
        injected_env: pane.env,
        command,
    })
}

/// Ask the daemon for the PTY, then record its id and pid on the row.
async fn spawn_pty(
    context: &HandlerContext,
    daemon: &Client,
    rows: &NewTerminalRows,
    request: &CreateRequest,
) -> Result<orca_ptyd::CreateResult, RpcError> {
    let created = daemon
        .create(create_params(
            context,
            &rows.worktree,
            &rows.handle,
            &rows.pane_key,
            &request.env,
            &rows.injected_env,
        ))
        .await
        .map_err(pty_error)?;
    let store = open_store(context)?;
    terminals::set_pty(
        store.connection(),
        &rows.handle,
        &created.pty_id,
        created.pid,
        now(),
    )
    .map_err(selectors::store_error)?;
    Ok(created)
}

/// Type the requested command into the new shell; a failure becomes a warning
/// rather than losing the terminal that did start.
async fn write_initial_command(daemon: &Client, pty_id: &str, command: &str) -> Option<String> {
    let mut line = command.to_owned();
    line.push('\n');
    match daemon.write(pty_id, line.as_bytes()).await {
        Ok(()) => None,
        Err(error) => Some(format!("the command could not be written: {error}")),
    }
}

fn created_response(
    handle: &str,
    created: &orca_ptyd::CreateResult,
    title: Option<String>,
    warning: Option<String>,
) -> Value {
    let mut terminal = json!({
        "handle": handle,
        "pid": created.pid,
        "ptyId": created.pty_id,
    });
    if let Some(title) = title {
        terminal["title"] = json!(title);
    }
    if let Some(warning) = warning {
        terminal["warning"] = json!(warning);
    }
    json!({ "terminal": terminal })
}

/// The PTY a new terminal runs: the login shell, in the worktree, with the
/// environment a CLI run inside it needs to resolve `current`/`active`.
fn create_params(
    context: &HandlerContext,
    worktree: &WorktreeRow,
    handle: &str,
    pane_key: &str,
    caller_env: &BTreeMap<String, String>,
    injected: &BTreeMap<String, String>,
) -> CreateParams {
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|shell| !shell.is_empty())
        .unwrap_or_else(|| "/bin/sh".to_owned());
    shell_params(
        context,
        worktree,
        handle,
        pane_key,
        caller_env,
        injected,
        vec![shell],
    )
}

/// A PTY in a worktree with the identity environment every terminal gets.
fn shell_params(
    context: &HandlerContext,
    worktree: &WorktreeRow,
    handle: &str,
    pane_key: &str,
    caller_env: &BTreeMap<String, String>,
    injected: &BTreeMap<String, String>,
    argv: Vec<String>,
) -> CreateParams {
    let mut params = CreateParams::new(argv);
    params.cwd = Some(worktree.path.clone());
    params.env_clear = true;
    params.env = terminal_env(context, worktree, handle, pane_key, caller_env, injected);
    params
}

/// Spawn a PTY whose foreground process is an agent, not a login shell.
///
/// The caller has already inserted the terminal and agent-session rows, so a
/// hook that arrives during startup finds its session. The identity variables
/// and the inherited allowlist are the same as for any terminal, plus the
/// caller's hook environment; no inherited `ORCA_*` leaks in.
pub(crate) async fn spawn_agent_pty(
    context: &HandlerContext,
    worktree: &WorktreeRow,
    handle: &str,
    pane_key: &str,
    argv: Vec<String>,
    injected: &BTreeMap<String, String>,
) -> Result<orca_ptyd::CreateResult, RpcError> {
    let daemon = connect_or_spawn(context).await?;
    let params = shell_params(
        context,
        worktree,
        handle,
        pane_key,
        &BTreeMap::new(),
        injected,
        argv,
    );
    let created = daemon.create(params).await.map_err(pty_error)?;
    let store = open_store(context)?;
    terminals::set_pty(
        store.connection(),
        handle,
        &created.pty_id,
        created.pid,
        now(),
    )
    .map_err(selectors::store_error)?;
    Ok(created)
}

/// The explicit environment of a new terminal.
///
/// The PTY starts from an empty environment: inheriting the daemon's would also
/// inherit whatever the runtime was launched with, including the stock Orca
/// `ORCA_*` coordination variables when it runs inside an Orca terminal. Only
/// the allowlist below, the caller's own variables and the injected identity
/// are passed on.
fn terminal_env(
    context: &HandlerContext,
    worktree: &WorktreeRow,
    handle: &str,
    pane_key: &str,
    caller_env: &BTreeMap<String, String>,
    injected: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut env = inherited_env(&context.data_dir);
    env.extend(
        caller_env
            .iter()
            .filter(|(key, _)| !key.starts_with("ORCA_"))
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    // The injected identity always wins and is the only ORCA_* a terminal may
    // see; a caller cannot smuggle another one in.
    env.insert("ORCA_TERMINAL_HANDLE".to_owned(), handle.to_owned());
    env.insert("ORCA_PANE_KEY".to_owned(), pane_key.to_owned());
    env.insert("ORCA_WORKTREE_ID".to_owned(), worktree.id.clone());
    env.insert("ORCA_WORKSPACE_ID".to_owned(), worktree.id.clone());
    env.insert("ORCA_WORKTREE_PATH".to_owned(), worktree.path.clone());
    env.insert(
        "ORCA_USER_DATA_PATH".to_owned(),
        context.data_dir.display().to_string(),
    );
    // Hook wiring for an agent terminal is injected last, so it cannot be
    // overwritten by the allowlist or a caller variable.
    env.extend(
        injected
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    env
}

/// The variables a terminal may inherit from the runtime, by exact name.
const TERMINAL_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "TERM",
    "TMPDIR",
    "TZ",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "SSH_AUTH_SOCK",
    "COLORTERM",
];

/// Additional families a terminal may inherit (`LC_*`, `XDG_*`), except any
/// value that points at an Orca data directory.
const TERMINAL_ENV_PREFIXES: &[&str] = &["LC_", "XDG_"];

fn inherited_env(data_dir: &std::path::Path) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for (key, value) in std::env::vars_os() {
        let Some(key) = key.to_str() else { continue };
        let allowed = TERMINAL_ENV_ALLOWLIST.contains(&key)
            || TERMINAL_ENV_PREFIXES
                .iter()
                .any(|prefix| key.starts_with(prefix));
        if !allowed {
            continue;
        }
        if key.starts_with("XDG_") && points_at_orca_data(value.as_os_str(), data_dir) {
            continue;
        }
        if let Some(value) = value.to_str() {
            env.insert(key.to_owned(), value.to_owned());
        }
    }
    env.entry("TERM".to_owned())
        .or_insert_with(|| "xterm-256color".to_owned());
    env
}

/// Whether an inherited path points at the runtime's own data folder or at the
/// stock Orca config: a terminal must never be handed those.
///
/// The stock check matches the `.config`/`orca` *components*, so `orca-rs` and
/// any other sibling is not caught by a substring test.
fn points_at_orca_data(value: &std::ffi::OsStr, data_dir: &std::path::Path) -> bool {
    let path = std::path::Path::new(value);
    if path.starts_with(data_dir) {
        return true;
    }
    let components: Vec<_> = path.components().collect();
    components
        .windows(2)
        .any(|pair| pair[0].as_os_str() == ".config" && pair[1].as_os_str() == "orca")
}

// ---------------------------------------------------------------------------
// list / show
// ---------------------------------------------------------------------------

async fn list(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let limit = params::optional_u64(&params, "limit")?;
    let include_layouts = params::bool_or(&params, "includeVisualLayouts", false)?;
    let worktree_selector = params::optional_str(&params, "worktree")?;

    let (rows, paths) = {
        let store = open_store(&context)?;
        let connection = store.connection();
        let worktree = match &worktree_selector {
            Some(selector) => Some(resolve_worktree(connection, selector)?),
            None => None,
        };
        let rows = terminals::list(connection, worktree.as_ref().map(|row| row.id.as_str()))
            .map_err(selectors::store_error)?;
        let paths = paths_by_worktree(connection)?;
        (rows, paths)
    };
    let total = rows.len();

    // A missing daemon is not a reason to start one: every stored row is then
    // reported as disconnected/orphaned, and `terminalDaemon.severedStatus`
    // says what happened to the daemon itself.
    let daemon = connect(&context).await.ok();
    let known = match &daemon {
        Some(daemon) => daemon
            .list()
            .await
            .map_err(pty_error)?
            .into_iter()
            .map(|info| (info.pty_id.clone(), info))
            .collect::<std::collections::HashMap<_, _>>(),
        None => std::collections::HashMap::new(),
    };

    let mut terminals = Vec::with_capacity(rows.len());
    for row in rows.iter().take(limit.unwrap_or(u64::MAX) as usize) {
        let pty = row.pty_id.as_deref().and_then(|pty_id| known.get(pty_id));
        let preview = match (pty.is_some(), row.pty_id.as_deref(), &daemon) {
            (true, Some(pty_id), Some(daemon)) => match daemon.snapshot(pty_id).await {
                Ok(snapshot) => codec::decode(&snapshot.data)
                    .ok()
                    .and_then(|bytes| preview(&bytes)),
                Err(_) => None,
            },
            _ => None,
        };
        terminals.push(terminal_summary(
            row,
            &paths,
            pty.map(|info| !info.exited),
            preview,
        ));
    }

    let mut result = json!({
        "terminals": terminals,
        "totalCount": total,
        "truncated": total > terminals.len(),
        "hostScope": { "hostIds": ["local"], "omittedHostIds": [] },
    });
    if include_layouts {
        // Headless hosts have no visual layout; an empty list is the honest
        // answer the CLI already renders as no layout.
        result["visualLayouts"] = json!([]);
    }
    Ok(result)
}

/// One terminal as `terminal.list` reports it.
fn terminal_summary(
    row: &TerminalRow,
    paths: &std::collections::HashMap<String, String>,
    live: Option<bool>,
    preview: Option<String>,
) -> Value {
    let connected = live.unwrap_or(false);
    json!({
        "handle": row.handle,
        "title": row.title,
        "paneTitle": row.pane_title,
        "connected": connected,
        "orphaned": row.pty_id.is_some() && live.is_none(),
        "executionHostId": "local",
        "worktreeId": row.worktree_id,
        "worktreePath": row.worktree_id.as_deref().and_then(|id| paths.get(id)),
        "status": if connected { "running" } else { "exited" },
        "preview": preview,
    })
}

fn paths_by_worktree(
    connection: &Connection,
) -> Result<std::collections::HashMap<String, String>, RpcError> {
    let rows = worktrees::list(connection, None).map_err(selectors::store_error)?;
    Ok(rows.into_iter().map(|row| (row.id, row.path)).collect())
}

async fn show(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let selector = params::required_str(&params, "terminal")?;

    let row = {
        let store = open_store(&context)?;
        find_terminal(store.connection(), &selector)?
    };
    // `record_observation` forgets a PTY the daemon no longer knows, so the
    // orphaned answer has to be taken from the row as it was observed. This is
    // also what `terminal list` reports for the same row.
    let had_pty = row.pty_id.is_some();
    let observation = match connect(&context).await {
        Ok(daemon) => observe(&daemon, &row).await?,
        // No daemon: the PTY is gone, so the row is orphaned rather than a
        // reason to start a fresh daemon behind the caller's back.
        Err(_) => Observation::Missing,
    };
    let row = {
        let store = open_store(&context)?;
        record_observation(store.connection(), &row, &observation)?
    };
    let (worktree_path, branch) = {
        let store = open_store(&context)?;
        match row.worktree_id.as_deref() {
            Some(id) => match worktrees::find_by_id(store.connection(), id)
                .map_err(selectors::store_error)?
            {
                Some(worktree) => (Some(worktree.path), Some(worktree.branch)),
                None => (None, None),
            },
            None => (None, None),
        }
    };
    let connected = !observation.exited();
    Ok(json!({
        "terminal": {
            "handle": row.handle,
            "title": row.title,
            "paneTitle": row.pane_title,
            "worktreeId": row.worktree_id,
            "worktreePath": worktree_path,
            "branch": branch,
            "leafId": row.handle,
            "tabId": row.handle,
            "ptyId": row.pty_id,
            "pid": row.child_pid,
            "orphaned": had_pty && matches!(observation, Observation::Missing),
            "connected": connected,
            "writable": connected,
            "status": observation.status(),
            "agentWait": Value::Null,
            "preview": preview(observation.bytes()),
        }
    }))
}

// ---------------------------------------------------------------------------
// read
// ---------------------------------------------------------------------------

async fn read(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let selector = params::required_str(&params, "terminal")?;
    let cursor = params::optional_u64(&params, "cursor")?;
    let screen = params::bool_or(&params, "screen", false)?;
    let limit = params::optional_u64(&params, "limit")?
        .map(|limit| limit.clamp(1, MAX_READ_LINES as u64) as usize)
        .unwrap_or(DEFAULT_READ_LINES);

    let row = {
        let store = open_store(&context)?;
        find_terminal(store.connection(), &selector)?
    };
    let daemon = connect(&context).await?;
    let observation = observe(&daemon, &row).await?;
    let row = {
        let store = open_store(&context)?;
        record_observation(store.connection(), &row, &observation)?
    };

    let page = read_page(
        observation.bytes(),
        observation.cursor(),
        cursor,
        limit,
        screen,
    );
    let mut text = page.lines.join("\n");
    if page.trailing_newline && !page.lines.is_empty() {
        text.push('\n');
    }
    Ok(json!({
        // The `terminal` object is what the CLI's human-readable renderer
        // reads; `cursor`/`output` are the documented top-level shape.
        "cursor": page.next,
        "output": text,
        "terminal": {
            "handle": row.handle,
            "status": observation.status(),
            "source": if screen { "screen-unavailable" } else { "stream" },
            "tail": page.lines,
            "truncated": page.truncated,
            "limited": page.limited,
            "oldestCursor": page.oldest.to_string(),
            "nextCursor": page.next.to_string(),
            "latestCursor": page.latest.to_string(),
            "returnedLineCount": page.lines.len(),
        }
    }))
}

struct ReadPage {
    lines: Vec<String>,
    next: u64,
    oldest: u64,
    latest: u64,
    truncated: bool,
    limited: bool,
    trailing_newline: bool,
}

/// One line selected for a page, and how many bytes of it the cursor already
/// covered.
#[derive(Debug, Clone, Copy)]
struct SelectedLine {
    span: LineSpan,
    skip: usize,
}

/// The selected lines plus the cursor and flags a read reports.
struct Page {
    lines: Vec<SelectedLine>,
    next: u64,
    truncated: bool,
    limited: bool,
    trailing_newline: bool,
}

/// Turn a snapshot into the lines a cursor read returns.
///
/// A cursor read pages *forward* from the cursor, which is what makes two reads
/// with the cursor from the first return only new output. A read without a
/// cursor returns the last `limit` lines, so a caller sees recent output first.
fn read_page(
    bytes: &[u8],
    latest: u64,
    cursor: Option<u64>,
    limit: usize,
    screen: bool,
) -> ReadPage {
    let oldest = latest.saturating_sub(bytes.len() as u64);
    let spans = line_spans(bytes);
    let page = match cursor {
        Some(cursor) if !screen => cursor_page(&spans, oldest, latest, cursor, limit),
        _ => tail_page(bytes, &spans, latest, limit),
    };
    // A stream read never decodes a half-written codepoint: the cursor already
    // holds before it, so cutting the bytes here keeps the replacement
    // character out of the page and lets the next read deliver it whole.
    let decodable = if screen {
        bytes.len()
    } else {
        complete_utf8_len(bytes)
    };
    let lines = page
        .lines
        .iter()
        .map(|line| {
            let length = line.span.end - line.span.start;
            let start = line.span.start + line.skip.min(length);
            let end = line.span.end.min(decodable);
            let slice = if start <= end {
                &bytes[start..end]
            } else {
                &[]
            };
            sanitize(&String::from_utf8_lossy(slice))
        })
        .collect::<Vec<_>>();
    ReadPage {
        lines,
        next: complete_cursor(bytes, oldest, page.next),
        oldest,
        latest,
        truncated: page.truncated,
        limited: page.limited,
        trailing_newline: page.trailing_newline,
    }
}

/// A read from a cursor, which continues inside the line that spans it.
fn cursor_page(spans: &[LineSpan], oldest: u64, latest: u64, cursor: u64, limit: usize) -> Page {
    let truncated = cursor < oldest;
    let cursor = cursor.clamp(oldest, latest);
    // Resume *inside* the line that spans the cursor: the bytes before it were
    // already returned, so a byte-accurate cursor never repeats them. When the
    // cursor sits on a line boundary, this is a no-op.
    let begin = spans
        .iter()
        .position(|span| oldest + span.end as u64 >= cursor && span.end > 0)
        .unwrap_or(spans.len());
    let mut selected = Vec::new();
    let mut limited = false;
    let mut used = 0usize;
    for (index, span) in spans.iter().enumerate().skip(begin) {
        if selected.len() >= limit || used + span.byte_len() > MAX_READ_BYTES {
            limited = true;
            break;
        }
        let skip = if index == begin {
            cursor.saturating_sub(oldest + span.start as u64) as usize
        } else {
            0
        };
        if skip >= span.end - span.start && !span.has_newline {
            continue;
        }
        used += span.byte_len();
        selected.push(SelectedLine {
            span: *span,
            skip: skip.min(span.end - span.start),
        });
    }
    let next = selected
        .last()
        .map(|line| span_end(oldest, line.span))
        .unwrap_or(cursor);
    let trailing_newline = selected.last().is_some_and(|line| line.span.has_newline);
    Page {
        lines: selected,
        next,
        truncated,
        limited,
        trailing_newline,
    }
}

/// A read without a cursor: the last `limit` lines of the snapshot.
fn tail_page(bytes: &[u8], spans: &[LineSpan], latest: u64, limit: usize) -> Page {
    let begin = spans.len().saturating_sub(limit);
    let mut limited = spans.len() > limit;
    let mut selected = Vec::new();
    let mut used = 0usize;
    for span in spans.iter().skip(begin) {
        if used + span.byte_len() > MAX_READ_BYTES {
            limited = true;
            break;
        }
        used += span.byte_len();
        selected.push(SelectedLine {
            span: *span,
            skip: 0,
        });
    }
    Page {
        lines: selected,
        next: latest,
        truncated: false,
        limited,
        trailing_newline: bytes.last() == Some(&b'\n'),
    }
}

/// Hold a cursor at the last complete UTF-8 boundary when the snapshot ends in
/// the middle of a codepoint, so the next read can deliver that codepoint whole
/// instead of a replacement character.
fn complete_cursor(bytes: &[u8], oldest: u64, cursor: u64) -> u64 {
    let offset = cursor.saturating_sub(oldest) as usize;
    if offset < bytes.len() {
        // The read stopped at a line boundary, not at the end of the snapshot.
        return cursor;
    }
    oldest + complete_utf8_len(bytes) as u64
}

/// The length of the longest prefix of `bytes` that ends on a codepoint
/// boundary.
fn complete_utf8_len(bytes: &[u8]) -> usize {
    let mut start = bytes.len();
    while start > 0 && (bytes[start - 1] & 0xC0) == 0x80 {
        start -= 1;
    }
    if start == 0 {
        // Nothing but continuation bytes: no boundary can be salvaged.
        return bytes.len();
    }
    let width = match bytes[start - 1] {
        0xF0..=0xF7 => 4,
        0xE0..=0xEF => 3,
        0xC0..=0xDF => 2,
        _ => 1,
    };
    let covered = bytes.len() - (start - 1);
    if covered == width {
        bytes.len()
    } else if covered < width {
        // An incomplete codepoint: hold it back from its lead byte.
        start - 1
    } else {
        // A continuation run with no lead that explains it.
        start
    }
}

#[derive(Debug, Clone, Copy)]
struct LineSpan {
    start: usize,
    end: usize,
    has_newline: bool,
}

impl LineSpan {
    /// Bytes this line contributes, newline included, when reporting a cursor.
    fn byte_len(&self) -> usize {
        self.end - self.start + usize::from(self.has_newline)
    }
}

fn line_spans(bytes: &[u8]) -> Vec<LineSpan> {
    let mut spans = Vec::new();
    let mut start = 0usize;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' {
            spans.push(LineSpan {
                start,
                end: index,
                has_newline: true,
            });
            start = index + 1;
        }
    }
    if start < bytes.len() {
        spans.push(LineSpan {
            start,
            end: bytes.len(),
            has_newline: false,
        });
    }
    spans
}

fn span_end(oldest: u64, span: LineSpan) -> u64 {
    oldest + span.end as u64 + u64::from(span.has_newline)
}

/// Strip terminal control sequences so accumulated output reads as text, the
/// way the CLI documents `source: stream` reads. Carriage returns are kept:
/// repainted progress lines then show as the stacked fragments they were.
fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\u{1b}' => match chars.next() {
                Some('[') => {
                    // CSI: parameter/intermediate bytes, then a final byte.
                    for candidate in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&candidate) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    // OSC: terminated by BEL or ST.
                    while let Some(candidate) = chars.next() {
                        if candidate == '\u{7}' {
                            break;
                        }
                        if candidate == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // DCS/SOS/PM/APC are ST-terminated too.
                Some('P') | Some('^') | Some('_') => {
                    while let Some(candidate) = chars.next() {
                        if candidate == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) | None => {}
            },
            '\u{8}' => {
                out.pop();
            }
            '\r' => out.push('\r'),
            control if (control as u32) < 0x20 && control != '\n' && control != '\t' => {}
            printable => out.push(printable),
        }
    }
    out.trim_end_matches('\r').to_owned()
}

fn preview(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(&bytes[..complete_utf8_len(bytes)]);
    let line = text
        .lines()
        .rev()
        .map(sanitize)
        .find(|line| !line.trim().is_empty())?;
    let trimmed = line.trim();
    Some(trimmed.chars().take(PREVIEW_CHARS).collect())
}

// ---------------------------------------------------------------------------
// send
// ---------------------------------------------------------------------------

async fn send(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let selector = params::required_str(&params, "terminal")?;
    let text = params::optional_str(&params, "text")?.unwrap_or_default();
    let enter = params::bool_or(&params, "enter", false)?;
    let interrupt = params::bool_or(&params, "interrupt", false)?;
    if text.is_empty() && !enter && !interrupt {
        return Err(params::invalid(
            "text",
            "is required unless enter or interrupt is set",
        ));
    }

    let row = {
        let store = open_store(&context)?;
        find_terminal(store.connection(), &selector)?
    };

    let mut payload = Vec::new();
    if interrupt {
        payload.push(0x03); // Ctrl-C reaches the foreground process.
    }
    payload.extend_from_slice(text.as_bytes());
    if enter {
        payload.push(b'\n');
    }
    let bytes_written = payload.len();

    let daemon = connect(&context).await?;
    let Some(pty_id) = row.pty_id.as_deref() else {
        return Ok(refused(&row.handle, "the terminal has exited"));
    };
    let mut status = StoreSendStatus {
        context: &context,
        handle: &row.handle,
    };
    // Mark working *before* the write. An agent can report idle the instant it
    // reads the input; marking afterwards would overwrite that idle with
    // `working` and make the next `tui-idle` wait run to its timeout.
    match send_with_working_status(&mut status, || daemon.write(pty_id, &payload)).await {
        Ok(()) => Ok(json!({
            "send": {
                "accepted": true,
                "handle": row.handle,
                "bytesWritten": bytes_written,
            }
        })),
        Err(error) if pty_is_missing(&error) || is_pty_exited(&error) => {
            Ok(refused(&row.handle, "the terminal has exited"))
        }
        Err(error) => Ok(refused(&row.handle, &pty_error(error).message)),
    }
}

/// The status half of `send`, split out so a unit test can prove the ordering:
/// working is recorded **before** the write, and a failed write restores only a
/// status this call still owns.
async fn send_with_working_status<S, Write, Fut>(status: &mut S, write: Write) -> anyhow::Result<()>
where
    S: SendStatus,
    Write: FnOnce() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
{
    let previous = status.mark_working();
    match write().await {
        Ok(()) => Ok(()),
        Err(error) => {
            status.restore(previous.as_deref());
            Err(error)
        }
    }
}

/// The two status operations `send` orders around the PTY write.
trait SendStatus {
    /// Record `working` and return the status it replaced, or `None` when the
    /// session is finished (a done agent is never reopened by typing).
    fn mark_working(&mut self) -> Option<String>;
    /// Put `previous` back after a failed write, unless a hook moved the status
    /// in the meantime.
    fn restore(&mut self, previous: Option<&str>);
}

/// The production [`SendStatus`]: the session hosted by the terminal, in the
/// store.
struct StoreSendStatus<'a> {
    context: &'a HandlerContext,
    handle: &'a str,
}

impl SendStatus for StoreSendStatus<'_> {
    fn mark_working(&mut self) -> Option<String> {
        mark_agent_working(self.context, self.handle)
    }

    fn restore(&mut self, previous: Option<&str>) {
        restore_agent_status(self.context, self.handle, previous);
    }
}

fn is_pty_exited(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<PtyRpcError>()
        .is_some_and(|rpc| rpc.code == "pty_exited")
}

fn refused(handle: &str, reason: &str) -> Value {
    json!({
        "send": {
            "accepted": false,
            "handle": handle,
            "refusedReason": reason,
        }
    })
}

/// Mark the agent hosted by a terminal as working before new input, so a stale
/// `idle` observed before the input cannot satisfy the next `tui-idle` wait.
/// Returns the status it replaced so a failed write can put it back.
///
/// A `done` or `exited` session is left alone: typing into a finished agent's
/// still-open terminal must not make `agent list` claim it is working again.
fn mark_agent_working(context: &HandlerContext, handle: &str) -> Option<String> {
    let store = open_store(context).ok()?;
    let connection = store.connection();
    let session = agents::find_by_terminal(connection, handle)
        .ok()
        .flatten()?;
    if matches!(session.status.as_str(), "done" | "exited") {
        return None;
    }
    let previous = session.status;
    let _ = agents::set_status(connection, &session.id, "working", now());
    Some(previous)
}

/// Undo [`mark_agent_working`] when the PTY write never reached the agent.
///
/// Only a status that is still the `working` we set is restored: a hook that
/// arrived while the write failed has newer information and wins.
fn restore_agent_status(context: &HandlerContext, handle: &str, status: Option<&str>) {
    let Some(status) = status else {
        return;
    };
    let Ok(store) = open_store(context) else {
        return;
    };
    let connection = store.connection();
    let Ok(Some(session)) = agents::find_by_terminal(connection, handle) else {
        return;
    };
    if session.status != "working" {
        return;
    }
    let _ = agents::set_status(connection, &session.id, status, now());
}

/// Drop a closed terminal's hook token. The listener is shared, so this is the
/// part of "close the listener for a session" that applies to this runtime.
fn release_agent_token(context: &HandlerContext, handle: &str) {
    let Ok(store) = open_store(context) else {
        return;
    };
    let connection = store.connection();
    if let Ok(Some(session)) = agents::find_by_terminal(connection, handle) {
        context.hooks.unregister(&session.launch_token);
    }
}

// ---------------------------------------------------------------------------
// wait
// ---------------------------------------------------------------------------

enum WaitOutcome {
    Exited(Option<i32>),
    Idle,
    TimedOut,
}

/// Output quiescence used by `tui-idle` when the caller does not choose one.
const DEFAULT_QUIESCENCE: Duration = Duration::from_millis(1500);
/// How often `tui-idle` re-checks status or output.
const IDLE_POLL: Duration = Duration::from_millis(50);

async fn wait(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let selector = params::required_str(&params, "terminal")?;
    let condition = params::required_str(&params, "for")?;
    let timeout_ms = params::optional_u64(&params, "timeoutMs")?.unwrap_or(295_000);
    if condition != "exit" && condition != "tui-idle" {
        return Err(params::invalid("for", "must be \"exit\" or \"tui-idle\""));
    }

    let row = {
        let store = open_store(&context)?;
        find_terminal(store.connection(), &selector)?
    };
    let timeout = Duration::from_millis(timeout_ms).min(MAX_WAIT);
    if condition == "tui-idle" {
        let quiescence = params::optional_u64(&params, "quiescenceMs")?
            .map(|millis| Duration::from_millis(millis.max(50)))
            .unwrap_or(DEFAULT_QUIESCENCE);
        let outcome = wait_for_idle(&context, &row, timeout, quiescence).await?;
        let satisfied = !matches!(outcome, WaitOutcome::TimedOut);
        return Ok(json!({
            "wait": {
                "condition": condition,
                "handle": row.handle,
                "satisfied": satisfied,
                "status": if satisfied { "idle" } else { "running" },
                "exitCode": Value::Null,
            }
        }));
    }
    let outcome = wait_for_exit(&context, &row, timeout).await?;

    let (satisfied, status, code) = match outcome {
        WaitOutcome::Exited(code) => (true, "exited", code),
        WaitOutcome::Idle => (true, "idle", None),
        WaitOutcome::TimedOut => (false, "running", None),
    };
    if satisfied {
        let store = open_store(&context)?;
        terminals::set_exit(store.connection(), &row.handle, "exited", code, None, now())
            .map_err(selectors::store_error)?;
    }
    Ok(json!({
        "wait": {
            "condition": condition,
            "handle": row.handle,
            "satisfied": satisfied,
            "status": status,
            "exitCode": code,
        }
    }))
}

/// Wait for the child to exit, following the daemon's event stream and taking a
/// fresh snapshot whenever continuity breaks. The runtime's server writes
/// keepalive frames on its own while this future is pending.
async fn wait_for_exit(
    context: &HandlerContext,
    row: &TerminalRow,
    timeout: Duration,
) -> Result<WaitOutcome, RpcError> {
    if row.pty_id.is_none() {
        return Ok(WaitOutcome::Exited(row.exit_code));
    }
    let deadline = tokio::time::Instant::now() + timeout;
    let daemon = connect(context).await?;
    let Some(pty_id) = row.pty_id.as_deref() else {
        return Ok(WaitOutcome::Exited(row.exit_code));
    };
    loop {
        match daemon.snapshot(pty_id).await {
            Ok(snapshot) if snapshot.exited => {
                return Ok(WaitOutcome::Exited(
                    snapshot.exit_status.and_then(exit_code),
                ))
            }
            Ok(_) => {}
            Err(error) if pty_is_missing(&error) => return Ok(WaitOutcome::Exited(None)),
            Err(error) => return Err(pty_error(error)),
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Ok(WaitOutcome::TimedOut);
        }
        let mut stream = match daemon.attach(pty_id).await {
            Ok(stream) => stream,
            Err(error) if pty_is_missing(&error) => return Ok(WaitOutcome::Exited(None)),
            Err(error) => return Err(pty_error(error)),
        };
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Ok(WaitOutcome::TimedOut);
            }
            match tokio::time::timeout(remaining, stream.next()).await {
                Err(_) => return Ok(WaitOutcome::TimedOut),
                Ok(Some(EventFrame::Exit { status, .. })) => {
                    return Ok(WaitOutcome::Exited(exit_code(status)))
                }
                // A gap or a closed stream only means this subscription cannot
                // be trusted any further; the snapshot above is authoritative.
                Ok(Some(EventFrame::Gap { .. })) | Ok(None) => break,
                Ok(Some(EventFrame::Output { .. })) => {}
            }
        }
    }
}

/// How long an agent session gets to report its first hook before `tui-idle`
/// stops waiting for hooks and uses output quiescence instead.
const AGENT_HOOK_GRACE: Duration = Duration::from_secs(5);

/// Wait until a terminal is idle.
///
/// An agent terminal is idle when its hook-driven session status says so: a
/// session that has started and is `idle`, `waiting` for a person, `done` or
/// `exited` is not working. An agent that has reported no hook at all (codex
/// has no per-launch hooks; a real claude only reports once its settings load)
/// falls back to output quiescence after [`AGENT_HOOK_GRACE`], so `tui-idle`
/// never hangs to its full timeout because wiring is missing. A non-agent
/// terminal always uses quiescence: after at least some output, no new bytes
/// for the configured window.
async fn wait_for_idle(
    context: &HandlerContext,
    row: &TerminalRow,
    timeout: Duration,
    quiescence: Duration,
) -> Result<WaitOutcome, RpcError> {
    let started = tokio::time::Instant::now();
    let deadline = started + timeout;
    let session = {
        let store = open_store(context)?;
        orca_store::agents::find_by_terminal(store.connection(), &row.handle)
            .map_err(selectors::store_error)?
    };
    let mut daemon = None;
    let mut last_cursor = 0u64;
    let mut last_change = tokio::time::Instant::now();
    let mut saw_output = false;
    loop {
        if let Some(session) = &session {
            let (status, has_events) = {
                let store = open_store(context)?;
                let connection = store.connection();
                let status = orca_store::agents::find(connection, &session.id)
                    .map_err(selectors::store_error)?
                    .map(|row| row.status);
                let has_events = orca_store::agents::has_events(connection, &session.id)
                    .map_err(selectors::store_error)?;
                (status, has_events)
            };
            if let Some("idle" | "waiting" | "done" | "exited") = status.as_deref() {
                return Ok(WaitOutcome::Idle);
            }
            // Hooks that have arrived drive the status; do not guess from
            // output once the agent is really reporting.
            if has_events || started.elapsed() < AGENT_HOOK_GRACE {
                if deadline <= tokio::time::Instant::now() {
                    return Ok(WaitOutcome::TimedOut);
                }
                tokio::time::sleep(IDLE_POLL).await;
                continue;
            }
        }

        // Quiescence fallback. A missing PTY row means nothing can still print.
        let Some(pty_id) = row.pty_id.as_deref() else {
            return Ok(WaitOutcome::Idle);
        };
        if daemon.is_none() {
            daemon = Some(match connect(context).await {
                Ok(daemon) => daemon,
                Err(_) => return Ok(WaitOutcome::TimedOut),
            });
        }
        let Some(client) = daemon.as_ref() else {
            return Ok(WaitOutcome::TimedOut);
        };
        match client.snapshot(pty_id).await {
            Ok(snapshot) if snapshot.exited => return Ok(WaitOutcome::Idle),
            Ok(snapshot) => {
                if snapshot.cursor > last_cursor {
                    last_cursor = snapshot.cursor;
                    last_change = tokio::time::Instant::now();
                    saw_output |= last_cursor > 0;
                }
            }
            Err(error) if pty_is_missing(&error) => return Ok(WaitOutcome::Idle),
            Err(error) => return Err(pty_error(error)),
        }
        if saw_output && last_change.elapsed() >= quiescence {
            return Ok(WaitOutcome::Idle);
        }
        if deadline <= tokio::time::Instant::now() {
            return Ok(WaitOutcome::TimedOut);
        }
        tokio::time::sleep(IDLE_POLL).await;
    }
}

// ---------------------------------------------------------------------------
// close / stop / closeAll
// ---------------------------------------------------------------------------

/// Kill a terminal's child if it is live and drop its PTY record, so the
/// daemon frees the scrollback too. Returns whether a live child was killed.
async fn close_pty(daemon: &Client, row: &TerminalRow) -> Result<bool, RpcError> {
    let Some(pty_id) = row.pty_id.as_deref() else {
        return Ok(false);
    };
    let live = match daemon.snapshot(pty_id).await {
        Ok(snapshot) => !snapshot.exited,
        Err(error) if pty_is_missing(&error) => return Ok(false),
        Err(error) => return Err(pty_error(error)),
    };
    if live {
        match daemon.kill(pty_id).await {
            Ok(()) => {}
            Err(error) if pty_is_missing(&error) => return Ok(false),
            Err(error) => return Err(pty_error(error)),
        }
    }
    match daemon.reap(pty_id).await {
        Ok(()) => {}
        Err(error) if pty_is_missing(&error) => {}
        Err(error) => return Err(pty_error(error)),
    }
    Ok(live)
}

async fn close(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let selector = params::required_str(&params, "terminal")?;
    let row = {
        let store = open_store(&context)?;
        find_terminal(store.connection(), &selector)?
    };
    let daemon = connect(&context).await?;
    let killed = close_pty(&daemon, &row).await?;
    {
        let store = open_store(&context)?;
        release_agent_token(&context, &row.handle);
        terminals::delete(store.connection(), &row.handle).map_err(selectors::store_error)?;
    }
    Ok(json!({
        "close": {
            "closeMode": "terminal",
            "handle": row.handle,
            "ptyKilled": killed,
        }
    }))
}

async fn stop(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let selector = params::required_str(&params, "worktree")?;
    let rows = {
        let store = open_store(&context)?;
        let connection = store.connection();
        let worktree = resolve_worktree(connection, &selector)?;
        terminals::list(connection, Some(&worktree.id)).map_err(selectors::store_error)?
    };
    let daemon = connect(&context).await?;
    let mut stopped = 0u64;
    for row in rows {
        let Some(pty_id) = row.pty_id.as_deref() else {
            continue;
        };
        match daemon.snapshot(pty_id).await {
            Ok(snapshot) if snapshot.exited => {
                release_agent_token(&context, &row.handle);
                continue;
            }
            Ok(_) => {}
            Err(error) if pty_is_missing(&error) => {
                release_agent_token(&context, &row.handle);
                forget_row(&context, &row.handle)?;
                continue;
            }
            Err(error) => return Err(pty_error(error)),
        }
        match daemon.kill(pty_id).await {
            Ok(()) => {}
            Err(error) if pty_is_missing(&error) => {}
            Err(error) => return Err(pty_error(error)),
        }
        stopped += 1;
        let store = open_store(&context)?;
        terminals::set_exit(store.connection(), &row.handle, "exited", None, None, now())
            .map_err(selectors::store_error)?;
        release_agent_token(&context, &row.handle);
    }
    Ok(json!({ "stopped": stopped }))
}

async fn close_all(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let selector = params::required_str(&params, "worktree")?;
    let rows = {
        let store = open_store(&context)?;
        let connection = store.connection();
        let worktree = resolve_worktree(connection, &selector)?;
        terminals::list(connection, Some(&worktree.id)).map_err(selectors::store_error)?
    };
    let daemon = connect(&context).await?;
    let mut closed = 0u64;
    let mut stopped = 0u64;
    for row in rows {
        if close_pty(&daemon, &row).await? {
            stopped += 1;
        }
        let store = open_store(&context)?;
        release_agent_token(&context, &row.handle);
        terminals::delete(store.connection(), &row.handle).map_err(selectors::store_error)?;
        closed += 1;
    }
    Ok(json!({ "closed": closed, "stopped": stopped }))
}

/// Stop and forget every terminal of a worktree, for `worktree.rm`: a checkout
/// that is going away must not leave children running under a deleted row.
pub(crate) async fn forget_worktree(context: &HandlerContext, worktree_id: &str) {
    let rows = match open_store(context) {
        Ok(store) => match terminals::list(store.connection(), Some(worktree_id)) {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(?error, "could not list terminals for a removed worktree");
                return;
            }
        },
        Err(error) => {
            tracing::warn!(?error, "could not open the store for a removed worktree");
            return;
        }
    };
    if rows.is_empty() {
        return;
    }
    // A missing daemon is fine: with it gone its children are gone too, and a
    // worktree removal must not start a new one.
    if let Ok(daemon) = Client::connect(&context.data_dir).await {
        for row in &rows {
            if let Err(error) = close_pty(&daemon, row).await {
                tracing::warn!(handle = %row.handle, ?error, "could not stop a terminal");
            }
        }
    }
    if let Ok(store) = open_store(context) {
        for row in &rows {
            release_agent_token(context, &row.handle);
            if let Err(error) = terminals::delete(store.connection(), &row.handle) {
                tracing::warn!(handle = %row.handle, ?error, "could not forget a terminal");
            }
        }
    }
}

fn forget_row(context: &HandlerContext, handle: &str) -> Result<(), RpcError> {
    let store = open_store(context)?;
    terminals::forget_pty(store.connection(), handle, now()).map_err(selectors::store_error)
}

// ---------------------------------------------------------------------------
// rename / setPaneTitle
// ---------------------------------------------------------------------------

async fn rename(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let selector = params::required_str(&params, "terminal")?;
    let title = params::nullable_str(&params, "title")?;
    let row = {
        let store = open_store(&context)?;
        let connection = store.connection();
        let row = find_terminal(connection, &selector)?;
        terminals::set_title(
            connection,
            &row.handle,
            title.as_ref().and_then(Option::as_deref),
            now(),
        )
        .map_err(selectors::store_error)?;
        terminals::find(connection, &row.handle)
            .map_err(selectors::store_error)?
            .ok_or_else(|| not_found(&selector))?
    };
    Ok(json!({
        "terminal": { "handle": row.handle, "title": row.title },
        "rename": { "handle": row.handle, "title": row.title },
    }))
}

async fn set_pane_title(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let selector = params::required_str(&params, "terminal")?;
    let title = params::nullable_str(&params, "title")?;
    let row = {
        let store = open_store(&context)?;
        let connection = store.connection();
        let row = find_terminal(connection, &selector)?;
        terminals::set_pane_title(
            connection,
            &row.handle,
            title.as_ref().and_then(Option::as_deref),
            now(),
        )
        .map_err(selectors::store_error)?;
        terminals::find(connection, &row.handle)
            .map_err(selectors::store_error)?
            .ok_or_else(|| not_found(&selector))?
    };
    Ok(json!({
        "terminal": { "handle": row.handle, "paneTitle": row.pane_title },
        "paneTitle": {
            "handle": row.handle,
            "leafId": row.handle,
            "title": row.pane_title,
        },
    }))
}

// ---------------------------------------------------------------------------
// resolution
// ---------------------------------------------------------------------------

async fn resolve_active(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let selector = params::required_str(&params, "worktree")?;
    // `requireUnambiguous` exists because a desktop can have several panes
    // focused in turn. Headless has no focus, so "active" is defined as the
    // most recently created live terminal in the worktree, which is always
    // unambiguous.
    let _ = params::bool_or(&params, "requireUnambiguous", false)?;

    let (worktree, rows) = {
        let store = open_store(&context)?;
        let connection = store.connection();
        let worktree = resolve_worktree(connection, &selector)?;
        let rows =
            terminals::list(connection, Some(&worktree.id)).map_err(selectors::store_error)?;
        (worktree, rows)
    };
    if rows.is_empty() {
        return Err(no_active_terminal(&worktree));
    }
    // Check the daemon so a stale `running` row is not reported as active. A
    // missing daemon means nothing can be live, and is not an excuse to start
    // one.
    let live = match connect(&context).await {
        Ok(daemon) => {
            let known = daemon
                .list()
                .await
                .map_err(pty_error)?
                .into_iter()
                .filter(|info| !info.exited)
                .map(|info| info.pty_id)
                .collect::<std::collections::HashSet<_>>();
            rows.iter()
                .filter(|row| {
                    row.pty_id
                        .as_deref()
                        .is_some_and(|pty_id| known.contains(pty_id))
                })
                .max_by_key(|row| row.created_at)
                .map(|row| row.handle.clone())
        }
        Err(_) => None,
    };
    let handle = live.ok_or_else(|| no_active_terminal(&worktree))?;
    Ok(json!({
        "handle": handle,
        "terminal": { "handle": handle, "worktreeId": worktree.id },
    }))
}

fn no_active_terminal(worktree: &WorktreeRow) -> RpcError {
    RpcError::new(
        "no_active_terminal",
        format!(
            "No live terminal in worktree {:?} ({})",
            worktree.name, worktree.id
        ),
    )
}

async fn resolve_identity(
    context: HandlerContext,
    params: Option<Value>,
) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let selector = params::required_str(&params, "terminal")?;
    let row = {
        let store = open_store(&context)?;
        terminals::find(store.connection(), &selector).map_err(selectors::store_error)?
    };
    let Some(row) = row else {
        return Ok(json!({ "identity": { "live": false, "handle": selector } }));
    };
    let live = match connect(&context).await {
        Ok(daemon) => match observe(&daemon, &row).await {
            Ok(observation) => !observation.exited(),
            Err(_) => false,
        },
        Err(_) => false,
    };
    Ok(json!({
        "identity": {
            "live": live,
            "handle": row.handle,
            "ptyId": row.pty_id,
        }
    }))
}

async fn resolve_pane(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let pane_key = params::required_str(&params, "paneKey")?;
    let row = {
        let store = open_store(&context)?;
        terminals::find_by_pane_key(store.connection(), &pane_key)
            .map_err(selectors::store_error)?
    };
    let row = row.ok_or_else(|| {
        RpcError::new(
            "terminal_not_found",
            format!("No terminal has pane key {pane_key:?}"),
        )
    })?;
    Ok(json!({
        "handle": row.handle,
        "terminal": { "handle": row.handle, "worktreeId": row.worktree_id },
    }))
}

// ---------------------------------------------------------------------------
// Helpers for the orchestration family
// ---------------------------------------------------------------------------

/// Write raw bytes to a managed terminal. Returns false when the terminal is
/// gone, so the caller can report an honest delivery state.
pub(crate) async fn write_to_handle(
    context: &HandlerContext,
    handle: &str,
    payload: &[u8],
) -> Result<bool, RpcError> {
    let row = {
        let store = open_store(context)?;
        match terminals::find(store.connection(), handle).map_err(selectors::store_error)? {
            Some(row) => row,
            None => return Ok(false),
        }
    };
    let Some(pty_id) = row.pty_id.as_deref() else {
        return Ok(false);
    };
    let daemon = connect(context).await?;
    match daemon.write(pty_id, payload).await {
        Ok(()) => Ok(true),
        Err(error) if pty_is_missing(&error) || is_pty_exited(&error) => Ok(false),
        Err(error) => Err(pty_error(error)),
    }
}

/// Inject a prompt the way an agent TUI expects it: bracketed paste, then a
/// separate Enter. A plain newline inside the paste would submit early.
pub(crate) async fn send_agent_prompt(
    context: &HandlerContext,
    handle: &str,
    text: &str,
) -> Result<bool, RpcError> {
    let mut payload = Vec::with_capacity(text.len() + 14);
    payload.extend_from_slice(b"\x1b[200~");
    payload.extend_from_slice(text.as_bytes());
    payload.extend_from_slice(b"\x1b[201~");
    payload.push(b'\r');
    write_to_handle(context, handle, &payload).await
}

/// Wait until a terminal is idle (agent hooks first, output quiescence after).
pub(crate) async fn wait_idle(
    context: &HandlerContext,
    handle: &str,
    timeout: Duration,
) -> Result<bool, RpcError> {
    let row = {
        let store = open_store(context)?;
        find_terminal(store.connection(), handle)?
    };
    let quiescence = DEFAULT_QUIESCENCE.min(timeout);
    match wait_for_idle(context, &row, timeout, quiescence).await? {
        WaitOutcome::TimedOut => Ok(false),
        _ => Ok(true),
    }
}

/// The newest terminal output, lossily decoded, clipped to `limit` bytes.
pub(crate) async fn read_tail(
    context: &HandlerContext,
    handle: &str,
    limit: usize,
) -> Result<Option<String>, RpcError> {
    let row = {
        let store = open_store(context)?;
        match terminals::find(store.connection(), handle).map_err(selectors::store_error)? {
            Some(row) => row,
            None => return Ok(None),
        }
    };
    let Some(pty_id) = row.pty_id.as_deref() else {
        return Ok(None);
    };
    let daemon = connect(context).await?;
    let snapshot = match daemon.snapshot(pty_id).await {
        Ok(snapshot) => snapshot,
        Err(error) if pty_is_missing(&error) => return Ok(None),
        Err(error) => return Err(pty_error(error)),
    };
    let bytes = orca_ptyd::codec::decode(&snapshot.data).unwrap_or_default();
    let start = bytes.len().saturating_sub(limit);
    Ok(Some(String::from_utf8_lossy(&bytes[start..]).into_owned()))
}

/// Close one managed terminal and forget its row. Returns whether a live child
/// was killed; a missing row is `Ok(false)`.
pub(crate) async fn close_handle(context: &HandlerContext, handle: &str) -> Result<bool, RpcError> {
    let row = {
        let store = open_store(context)?;
        match terminals::find(store.connection(), handle).map_err(selectors::store_error)? {
            Some(row) => row,
            None => return Ok(false),
        }
    };
    let daemon = connect(context).await?;
    let killed = close_pty(&daemon, &row).await?;
    {
        let store = open_store(context)?;
        release_agent_token(context, &row.handle);
        terminals::delete(store.connection(), &row.handle).map_err(selectors::store_error)?;
    }
    Ok(killed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::path::Path;

    #[test]
    fn line_spans_keep_trailing_newlines_on_the_line_they_end() {
        let spans = line_spans(b"one\ntwo\n");
        assert_eq!(spans.len(), 2);
        assert_eq!(
            (spans[0].start, spans[0].end, spans[0].has_newline),
            (0, 3, true)
        );
        assert_eq!(
            (spans[1].start, spans[1].end, spans[1].has_newline),
            (4, 7, true)
        );
        assert_eq!(span_end(0, spans[1]), 8);

        // A partial last line has no newline of its own.
        let spans = line_spans(b"one\ntw");
        assert_eq!(spans.len(), 2);
        assert!(!spans[1].has_newline);
        assert_eq!(span_end(0, spans[1]), 6);
    }

    #[test]
    fn a_tail_read_returns_the_last_lines() {
        let page = read_page(b"one\ntwo\nthree\n", 14, None, 2, false);
        assert_eq!(page.lines, vec!["two", "three"]);
        assert_eq!(page.next, 14);
        assert!(page.trailing_newline);
        assert!(page.limited);
    }

    #[test]
    fn a_cursor_read_returns_only_new_output() {
        let first = read_page(b"one\n", 4, None, 120, false);
        assert_eq!(first.next, 4);
        let second = read_page(b"one\ntwo\n", 8, Some(first.next), 120, false);
        assert_eq!(second.lines, vec!["two"]);
        assert_eq!(second.next, 8);
        assert!(second.trailing_newline);

        // A cursor on a line boundary repeats nothing.
        let nothing = read_page(b"one\ntwo\n", 8, Some(8), 120, false);
        assert!(nothing.lines.is_empty());
        assert_eq!(nothing.next, 8);
    }

    #[test]
    fn a_cursor_read_resumes_inside_the_line_it_lands_in() {
        // The caller saw "one\n" and the cursor was taken mid-way through
        // "partial": only the rest of that line is new.
        let page = read_page(b"one\npartial\n", 12, Some(5), 120, false);
        assert_eq!(page.lines, vec!["artial"]);
        assert_eq!(page.next, 12);
    }

    #[test]
    fn a_cursor_older_than_the_ring_is_truncated() {
        // The ring holds the last 4 bytes, so a cursor at 10 is gone.
        let page = read_page(b"c\nd\n", 100, Some(10), 120, false);
        assert!(page.truncated);
        assert_eq!(page.oldest, 96);
        assert_eq!(page.lines, vec!["c", "d"]);
    }

    #[test]
    fn a_split_codepoint_is_delivered_whole_on_the_next_read() {
        // A three-byte euro sign written in two halves: the first read holds its
        // cursor before the incomplete codepoint instead of cutting through it.
        let first = read_page(b"ab\xe2\x82", 4, None, 120, false);
        assert_eq!(
            first.next, 2,
            "cursor must stop before the partial codepoint"
        );

        let second = read_page(b"ab\xe2\x82\xac\n", 6, Some(first.next), 120, false);
        // The cursor resumes inside the line, so only the codepoint from the
        // held boundary onwards is new.
        assert_eq!(second.lines, vec!["\u{20ac}"]);
        assert_eq!(second.next, 6);
    }

    #[test]
    fn complete_utf8_len_finds_the_last_boundary() {
        assert_eq!(complete_utf8_len(b"plain"), 5);
        assert_eq!(complete_utf8_len(b"plain\n"), 6);
        assert_eq!(complete_utf8_len(b"a\xe2"), 1);
        assert_eq!(complete_utf8_len(b"a\xe2\x82"), 1);
        assert_eq!(complete_utf8_len(b"a\xe2\x82\xac"), 4);
        // A dangling continuation byte cannot be decoded, so the whole tail is
        // held back.
        assert_eq!(complete_utf8_len(b"a\x82"), 1);
    }

    #[test]
    fn sanitize_strips_control_sequences() {
        assert_eq!(sanitize("\u{1b}[31mred\u{1b}[0m"), "red");
        assert_eq!(sanitize("\u{1b}]0;title\u{7}text"), "text");
        assert_eq!(sanitize("ab\u{8}c"), "ac");
        assert_eq!(sanitize("done\r"), "done");
        assert_eq!(sanitize("keep\tthis"), "keep\tthis");
    }

    #[test]
    fn orca_data_paths_are_not_inherited() {
        let data = Path::new("/srv/orca-rs-data");
        assert!(points_at_orca_data(
            OsStr::new("/srv/orca-rs-data/xdg"),
            data
        ));
        assert!(points_at_orca_data(
            OsStr::new("/home/h/.config/orca"),
            data
        ));
        assert!(points_at_orca_data(
            OsStr::new("/home/h/.config/orca/cli"),
            data
        ));
        assert!(!points_at_orca_data(OsStr::new("/usr/share/X11"), data));
        // A sibling directory is not the stock config folder.
        assert!(!points_at_orca_data(
            OsStr::new("/home/h/.config/orca-rs"),
            data
        ));
        assert!(!points_at_orca_data(
            OsStr::new("/home/h/.config/orca-rs/xdg"),
            data
        ));
    }

    #[test]
    fn a_partial_codepoint_is_not_decoded_in_a_read() {
        // A tail read must not turn the half-written euro sign into U+FFFD.
        let page = read_page(b"hi \xe2", 4, None, 120, false);
        assert_eq!(page.lines, vec!["hi "]);
        assert_eq!(page.next, 3, "the cursor stays before the partial byte");

        // The same for the preview shown by list/show.
        assert_eq!(preview(b"hi \xe2").as_deref(), Some("hi"));
    }

    #[test]
    fn caller_orca_variables_are_dropped_and_hook_env_wins() {
        let context = HandlerContext {
            runtime_id: "rt".into(),
            machine_name: "host".into(),
            app_version: "1.4.279".into(),
            capabilities: Vec::new(),
            data_dir: std::path::PathBuf::from("/tmp/orca-rs-env-test"),
            workspaces_dir: std::path::PathBuf::from("/tmp/orca-rs-env-test/workspaces"),
            hooks: crate::agent_hooks::AgentHooks::detached(),
            orchestration: std::sync::Arc::new(crate::orchestration::Hub::new()),
            ptyd_systemd_scope: false,
        };
        let worktree = WorktreeRow {
            id: "w1".into(),
            repo_id: "r1".into(),
            name: "w".into(),
            display_name: None,
            path: "/tmp/worktree".into(),
            branch: "feat/t".into(),
            identity_key: "k".into(),
            parent_worktree_id: None,
            active: false,
        };
        let mut caller = BTreeMap::new();
        caller.insert("ORCA_PANE_KEY".to_owned(), "evil".to_owned());
        caller.insert("ORCA_TERMINAL_HANDLE".to_owned(), "evil".to_owned());
        caller.insert("PATH".to_owned(), "/usr/bin".to_owned());
        let mut injected = BTreeMap::new();
        injected.insert("ORCA_AGENT_HOOK_TOKEN".to_owned(), "tok".to_owned());

        let env = terminal_env(&context, &worktree, "term_1", "pane-1", &caller, &injected);
        assert_eq!(env["ORCA_PANE_KEY"], "pane-1");
        assert_eq!(env["ORCA_TERMINAL_HANDLE"], "term_1");
        assert_eq!(env["ORCA_AGENT_HOOK_TOKEN"], "tok");
        assert_eq!(env["PATH"], "/usr/bin");
        assert!(!env.values().any(|value| value == "evil"));
    }

    // -----------------------------------------------------------------------
    // `send` status ordering: working before the write, and never reopening a
    // finished session
    // -----------------------------------------------------------------------

    /// A fake [`SendStatus`] whose store is a shared cell, so a test can make a
    /// hook fire while `send_with_working_status` is between its two steps.
    #[derive(Clone, Default)]
    struct FakeStatus {
        status: std::rc::Rc<std::cell::RefCell<Option<String>>>,
    }

    impl FakeStatus {
        fn new(status: &str) -> Self {
            Self {
                status: std::rc::Rc::new(std::cell::RefCell::new(Some(status.to_owned()))),
            }
        }

        fn set(&self, status: &str) {
            *self.status.borrow_mut() = Some(status.to_owned());
        }

        fn get(&self) -> Option<String> {
            self.status.borrow().clone()
        }
    }

    impl SendStatus for FakeStatus {
        fn mark_working(&mut self) -> Option<String> {
            let previous = self.get();
            self.set("working");
            previous
        }

        fn restore(&mut self, previous: Option<&str>) {
            if self.get().as_deref() != Some("working") {
                return;
            }
            *self.status.borrow_mut() = previous.map(str::to_owned);
        }
    }

    /// The old order (write, then mark) let this hook's idle be overwritten with
    /// `working`; the new order marks first, so the idle sticks and the next
    /// `tui-idle` wait returns promptly.
    #[tokio::test]
    async fn an_idle_hook_during_the_write_is_not_overwritten_by_the_mark() {
        let status = FakeStatus::new("idle");
        let hook = status.clone();
        let mut gate = status.clone();
        send_with_working_status(&mut gate, || {
            // The agent reads the input and reports idle before the write
            // returns, i.e. after the working mark.
            hook.set("idle");
            async { Ok(()) }
        })
        .await
        .expect("the write succeeds");
        assert_eq!(
            status.get().as_deref(),
            Some("idle"),
            "the hook's idle must not be overwritten with working"
        );
    }

    #[tokio::test]
    async fn a_failed_write_restores_its_own_working_mark() {
        let status = FakeStatus::new("idle");
        let mut gate = status.clone();
        let failed =
            send_with_working_status(&mut gate, || async { anyhow::bail!("pty write failed") })
                .await;
        assert!(failed.is_err());
        assert_eq!(status.get().as_deref(), Some("idle"));
    }

    fn test_context(data_dir: &Path) -> HandlerContext {
        HandlerContext {
            runtime_id: "rt".into(),
            machine_name: "host".into(),
            app_version: "test".into(),
            capabilities: Vec::new(),
            data_dir: data_dir.to_path_buf(),
            workspaces_dir: data_dir.join("workspaces"),
            hooks: crate::agent_hooks::AgentHooks::detached(),
            orchestration: std::sync::Arc::new(crate::orchestration::Hub::new()),
            ptyd_systemd_scope: false,
        }
    }

    fn seed_session(context: &HandlerContext, status: &str) {
        let store = open_store(context).expect("open the store");
        let connection = store.connection();
        connection
            .execute(
                "INSERT INTO repos (id, name, path, kind, created_at)
                 VALUES ('r1', 'r', '/tmp/r', 'local', 0)",
                [],
            )
            .expect("insert a repo");
        connection
            .execute(
                "INSERT INTO worktrees (id, repo_id, name, path, branch, identity_key, active, created_at)
                 VALUES ('w1', 'r1', 'w', '/tmp/w', 'main', 'k', 0, 0)",
                [],
            )
            .expect("insert a worktree");
        terminals::insert(
            connection,
            &NewTerminal {
                handle: "term_1",
                worktree_id: Some("w1"),
                pane_key: "pk",
                title: None,
                created_at: 0,
            },
        )
        .expect("insert a terminal");
        agents::insert(
            connection,
            &NewAgentSession {
                id: "agent_1",
                terminal_handle: "term_1",
                worktree_id: "w1",
                agent: "claude",
                name: None,
                status,
                launch_token: "tok",
                operation_id: None,
                created_at: 0,
            },
        )
        .expect("insert a session");
    }

    fn session_status(context: &HandlerContext) -> String {
        let store = open_store(context).expect("open the store");
        agents::find_by_terminal(store.connection(), "term_1")
            .expect("query the session")
            .expect("the session exists")
            .status
    }

    #[test]
    fn send_does_not_reopen_a_done_session() {
        let dir = tempfile::tempdir().expect("temp dir");
        let context = test_context(dir.path());
        seed_session(&context, "done");
        assert_eq!(mark_agent_working(&context, "term_1"), None);
        assert_eq!(session_status(&context), "done");
    }

    #[test]
    fn restore_leaves_a_status_a_hook_moved_alone() {
        let dir = tempfile::tempdir().expect("temp dir");
        let context = test_context(dir.path());
        seed_session(&context, "idle");

        // The write marks working, then a hook says waiting before the write
        // fails. Restoring the old idle would lose the hook's newer status.
        assert_eq!(
            mark_agent_working(&context, "term_1").as_deref(),
            Some("idle")
        );
        {
            let store = open_store(&context).expect("open the store");
            agents::set_status(store.connection(), "agent_1", "waiting", now())
                .expect("hook status");
        }
        restore_agent_status(&context, "term_1", Some("idle"));
        assert_eq!(session_status(&context), "waiting");

        // When nothing moved the status, the failed write restores it.
        assert_eq!(
            mark_agent_working(&context, "term_1").as_deref(),
            Some("waiting")
        );
        restore_agent_status(&context, "term_1", Some("waiting"));
        assert_eq!(session_status(&context), "waiting");
    }
}
