//! Worker lifecycle: start, inspect, stop, retain, release and abandon.
//!
//! A worker is a Dispatch plus a managed agent terminal. `workerStart` reuses
//! the OR-06 launch path (prepare, PTY spawn, hook registration) so an
//! orchestration worker is the same kind of process as `agent launch`; the
//! difference is the preamble written to it and the Dispatch row that records
//! who is responsible for the task.

use std::collections::BTreeMap;
use std::time::Duration;

use orca_proto::{codes, RpcError};
use orca_store::agents::{self, NewAgentSession};
use orca_store::orchestration::{self, DispatchRow, TaskRow};
use orca_store::terminals::{self, NewTerminal};
use serde_json::{json, Map, Value};

use crate::agent_launch::{self, AgentKind, LaunchContext};
use crate::handlers::{new_id, open_store, params, terminal, worktree as worktree_handler};
use crate::registry::HandlerContext;
use crate::time;

use super::dispatch::{build_preamble, dispatch_json};
use super::{ensure_run, store_error};

const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_READY_TIMEOUT: Duration = Duration::from_secs(600);

fn find_dispatch(context: &HandlerContext, id: &str) -> Result<DispatchRow, RpcError> {
    let store = open_store(context)?;
    orchestration::find_dispatch(store.connection(), id)
        .map_err(store_error)?
        .ok_or_else(|| {
            RpcError::new(
                "dispatch_not_found",
                format!("Dispatch {id} was not found."),
            )
        })
}

fn find_task(context: &HandlerContext, id: &str) -> Result<TaskRow, RpcError> {
    let store = open_store(context)?;
    orchestration::find_task(store.connection(), id)
        .map_err(store_error)?
        .ok_or_else(|| {
            RpcError::new(
                codes::INVALID_ARGUMENT,
                format!("no task {id:?}; run `orca orchestration task-list`"),
            )
        })
}

// ---------------------------------------------------------------------------
// workerStart
// ---------------------------------------------------------------------------

pub async fn start(context: HandlerContext, params: Map<String, Value>) -> Result<Value, RpcError> {
    let task = resolve_task(&context, &params).await?;
    let caller = params::optional_str(&params, "from")?;
    let existing_run = {
        let store = open_store(&context)?;
        orchestration::current_run(store.connection(), caller.as_deref()).map_err(store_error)?
    };
    let run = ensure_run(&context, &params, &task.spec)?;
    let run_created = existing_run
        .as_ref()
        .map(|existing| existing.id != run.id)
        .unwrap_or(true);
    let creates_worktree = matches!(
        params::optional_str(&params, "worktree")?.as_deref(),
        Some("new-child" | "new-top-level")
    );
    let worktree = resolve_worktree(&context, &params, &task).await?;
    let launch = parse_launch(&params)?;
    let timeout = launch.timeout;
    let launched = launch_worker(&context, &task, &run, &worktree, caller.clone(), launch).await?;

    let ready = terminal::wait_idle(&context, &launched.handle, timeout).await?;
    let mut dispatch = {
        let store = open_store(&context)?;
        orchestration::find_dispatch(store.connection(), &launched.dispatch.id)
            .map_err(store_error)?
            .unwrap_or(launched.dispatch)
    };
    if !ready {
        dispatch.error = Some(format!(
            "the agent did not report readiness within {} ms",
            timeout.as_millis()
        ));
    }

    let text = build_preamble(&task, &dispatch);
    let wrote = terminal::send_agent_prompt(&context, &launched.handle, &text).await?;
    if !wrote {
        fail_injection(&context, &dispatch, &task).await?;
        return Ok(start_result(StartReceipt {
            dispatch: &dispatch,
            task: &task,
            run: &run,
            run_created,
            worktree_id: &worktree.id,
            handle: &launched.handle,
            creates_worktree,
            state: "failed",
            last_error: Some("the worker terminal exited before the task was injected"),
        }));
    }

    Ok(start_result(StartReceipt {
        dispatch: &dispatch,
        task: &task,
        run: &run,
        run_created,
        worktree_id: &worktree.id,
        handle: &launched.handle,
        creates_worktree,
        state: "ready",
        last_error: dispatch.error.as_deref(),
    }))
}

/// The agent, model and readiness budget `worker-start` was asked for.
struct LaunchRequest {
    agent: AgentKind,
    model: Option<String>,
    effort: Option<String>,
    timeout: Duration,
}

fn parse_launch(params: &Map<String, Value>) -> Result<LaunchRequest, RpcError> {
    let agent_name = params::required_str(params, "agent")?;
    let agent = AgentKind::parse(&agent_name).ok_or_else(|| {
        RpcError::new(
            codes::INVALID_ARGUMENT,
            format!("Unknown TUI agent {agent_name:?}; expected claude, codex or opencode"),
        )
    })?;
    let timeout = match params::optional_u64(params, "timeoutMs")? {
        Some(ms) if ms > 0 => {
            Duration::from_millis(ms).clamp(Duration::from_secs(1), MAX_READY_TIMEOUT)
        }
        _ => DEFAULT_READY_TIMEOUT,
    };
    Ok(LaunchRequest {
        agent,
        model: params::optional_str(params, "model")?,
        effort: params::optional_str(params, "effort")?,
        timeout,
    })
}

/// A worker whose terminal is up and whose Dispatch row exists.
struct LaunchedWorker {
    dispatch: DispatchRow,
    handle: String,
}

async fn launch_worker(
    context: &HandlerContext,
    task: &TaskRow,
    run: &orca_store::orchestration::RunRow,
    worktree: &orca_store::worktrees::WorktreeRow,
    caller: Option<String>,
    launch: LaunchRequest,
) -> Result<LaunchedWorker, RpcError> {
    let handle = new_id(crate::ids::terminal_handle())?;
    let pane_key = new_id(crate::ids::pane_key())?;
    let session_id = new_id(crate::ids::agent_session_id())?;
    let token = new_id(crate::ids::hook_token())?;
    // Probe before touching the store: a rusqlite connection is not `Send`, so
    // it must not be held across this await.
    let opencode_major = if launch.agent == AgentKind::Opencode {
        agent_launch::installed_opencode_major(launch.agent.binary()).await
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
            model: launch.model.as_deref(),
            effort: launch.effort.as_deref(),
            opencode_major,
        };
        agent_launch::prepare(launch.agent, &launch_context).map_err(|error| {
            RpcError::new(
                codes::INTERNAL_ERROR,
                format!(
                    "could not prepare the {} launch: {error}",
                    launch.agent.id()
                ),
            )
        })?
    };

    insert_rows(
        context,
        WorkerRows {
            worktree_id: &worktree.id,
            handle: &handle,
            pane_key: &pane_key,
            session_id: &session_id,
            token: &token,
            agent: launch.agent,
        },
    )?;
    context.hooks.register(&token, &session_id, &pane_key);
    let spawned =
        terminal::spawn_agent_pty(context, worktree, &handle, &pane_key, plan.argv, &plan.env)
            .await;
    if let Err(error) = spawned {
        context.hooks.unregister(&token);
        if let Ok(store) = open_store(context) {
            let _ = terminals::delete(store.connection(), &handle);
            let _ = agents::set_status(
                store.connection(),
                &session_id,
                "exited",
                time::now_millis(),
            );
        }
        return Err(error);
    }

    let dispatch = {
        let store = open_store(context)?;
        let connection = store.connection();
        let now = time::now_millis();
        let dispatch = DispatchRow {
            id: new_id(crate::ids::dispatch_id())?,
            run_id: run.id.clone(),
            task_id: task.id.clone(),
            status: "starting".to_owned(),
            assignee_handle: Some(handle.clone()),
            creator_handle: caller,
            worktree_id: Some(worktree.id.clone()),
            agent: Some(launch.agent.id().to_owned()),
            terminal_handle: Some(handle.clone()),
            agent_session_id: Some(session_id.clone()),
            keep_open: false,
            outcome: None,
            error: None,
            auto_release_at: None,
            assignee_pane_key: Some(pane_key.clone()),
            created_at: now,
            updated_at: now,
        };
        orchestration::insert_dispatch(connection, &dispatch).map_err(store_error)?;
        orchestration::assign_task(connection, &task.id, &dispatch.id, &handle, now)
            .map_err(store_error)?;
        orchestration::set_dispatch_terminal(
            connection,
            &dispatch.id,
            &handle,
            Some(&session_id),
            now,
        )
        .map_err(store_error)?;
        dispatch
    };
    Ok(LaunchedWorker { dispatch, handle })
}

/// The terminal died before the task was typed into it: settle the Dispatch
/// and hand the Task back, stock's failed-injection path.
async fn fail_injection(
    context: &HandlerContext,
    dispatch: &DispatchRow,
    task: &TaskRow,
) -> Result<(), RpcError> {
    let store = open_store(context)?;
    let connection = store.connection();
    let now = time::now_millis();
    orchestration::set_dispatch_status(
        connection,
        &dispatch.id,
        "failed",
        None,
        Some("the worker terminal exited before the task was injected"),
        now,
    )
    .map_err(store_error)?;
    orchestration::set_task_status(connection, &task.id, "ready", None, now).map_err(store_error)
}

async fn resolve_task(
    context: &HandlerContext,
    params: &Map<String, Value>,
) -> Result<TaskRow, RpcError> {
    if let Some(id) = params::optional_str(params, "task")? {
        return find_task(context, &id);
    }
    let spec = params::optional_str(params, "spec")?.unwrap_or_default();
    if spec.trim().is_empty() {
        return Err(params::invalid(
            "spec",
            "is required when worker-start has no --task",
        ));
    }
    let created = super::tasks::create(context.clone(), params.clone()).await?;
    let id = created
        .get("task")
        .and_then(|task| task.get("id"))
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::new(codes::INTERNAL_ERROR, "the new task has no id"))?;
    find_task(context, id)
}

async fn resolve_worktree(
    context: &HandlerContext,
    params: &Map<String, Value>,
    task: &TaskRow,
) -> Result<orca_store::worktrees::WorktreeRow, RpcError> {
    let selector = params::optional_str(params, "worktree")?
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "current".to_owned());
    if selector != "new-child" && selector != "new-top-level" {
        let store = open_store(context)?;
        return terminal::resolve_worktree(store.connection(), selector_or_active(&selector));
    }
    create_worktree(context, params, task, selector == "new-top-level").await
}

/// The worktree a terminal handle belongs to, when it has one.
fn caller_worktree(
    connection: &orca_store::rusqlite::Connection,
    params: &Map<String, Value>,
) -> Result<Option<orca_store::worktrees::WorktreeRow>, RpcError> {
    let Some(handle) = params::optional_str(params, "from")? else {
        return Ok(None);
    };
    let Some(terminal_row) =
        orca_store::terminals::find(connection, &handle).map_err(store_error)?
    else {
        return Ok(None);
    };
    let Some(worktree_id) = terminal_row.worktree_id else {
        return Ok(None);
    };
    orca_store::worktrees::find_by_id(connection, &worktree_id).map_err(store_error)
}

/// `current` means the active worktree; `active` is the store's spelling.
fn selector_or_active(selector: &str) -> &str {
    if selector == "current" {
        "active"
    } else {
        selector
    }
}

async fn create_worktree(
    context: &HandlerContext,
    params: &Map<String, Value>,
    task: &TaskRow,
    top_level: bool,
) -> Result<orca_store::worktrees::WorktreeRow, RpcError> {
    let name = params::optional_str(params, "name")?
        .or_else(|| params::optional_str(params, "displayName").ok().flatten())
        .unwrap_or_else(|| format!("worker-{}", task.id));
    let (repo, parent) = {
        let store = open_store(context)?;
        let connection = store.connection();
        // A child worktree nests under the caller's own worktree first, then
        // the active one: the coordinator terminal is the closest thing to a
        // parent that a stock `worker-start --worktree new-child` names.
        let parent = match params::optional_str(params, "parentWorktree")? {
            Some(selector) => Some(terminal::resolve_worktree(connection, &selector)?),
            None if top_level => None,
            None => caller_worktree(connection, params)?
                .or_else(|| terminal::resolve_worktree(connection, "active").ok()),
        };
        let repo = match params::optional_str(params, "repo")? {
            Some(selector) => selector,
            None => match parent.as_ref() {
                Some(parent) => format!("id:{}", parent.repo_id),
                None => {
                    let repos = orca_store::repos::list(connection).map_err(store_error)?;
                    match repos.as_slice() {
                        [repo] => format!("id:{}", repo.id),
                        _ => return Err(params::invalid(
                            "repo",
                            "is required when more than one repo exists and no worktree is active",
                        )),
                    }
                }
            },
        };
        (repo, parent)
    };

    let mut create = Map::new();
    create.insert("repo".to_owned(), json!(repo));
    create.insert("name".to_owned(), json!(name));
    create.insert(
        "branchNameOverride".to_owned(),
        json!(params::optional_str(params, "name")?.unwrap_or_else(|| name.clone())),
    );
    if let Some(display) = params::optional_str(params, "displayName")? {
        create.insert("displayName".to_owned(), json!(display));
    }
    if let Some(base) = params::optional_str(params, "baseBranch")? {
        create.insert("baseBranch".to_owned(), json!(base));
    }
    if top_level {
        create.insert("noParent".to_owned(), json!(true));
    } else if let Some(parent) = parent.as_ref() {
        create.insert(
            "parentWorktree".to_owned(),
            json!(format!("id:{}", parent.id)),
        );
    }
    let created = worktree_handler::create(context.clone(), Some(Value::Object(create))).await?;
    let id = created
        .get("worktree")
        .and_then(|worktree| worktree.get("id"))
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::new(codes::INTERNAL_ERROR, "the new worktree has no id"))?;
    let store = open_store(context)?;
    orca_store::worktrees::find_by_id(store.connection(), id)
        .map_err(store_error)?
        .ok_or_else(|| RpcError::new(codes::INTERNAL_ERROR, "the new worktree row disappeared"))
}

/// The rows a freshly launched worker needs before its PTY starts.
struct WorkerRows<'a> {
    worktree_id: &'a str,
    handle: &'a str,
    pane_key: &'a str,
    session_id: &'a str,
    token: &'a str,
    agent: AgentKind,
}

fn insert_rows(context: &HandlerContext, rows: WorkerRows<'_>) -> Result<(), RpcError> {
    let store = open_store(context)?;
    let connection = store.connection();
    let now = time::now_millis();
    terminals::insert(
        connection,
        &NewTerminal {
            handle: rows.handle,
            worktree_id: Some(rows.worktree_id),
            pane_key: rows.pane_key,
            title: Some(rows.agent.id()),
            created_at: now,
        },
    )
    .map_err(store_error)?;
    agents::insert(
        connection,
        &NewAgentSession {
            id: rows.session_id,
            terminal_handle: rows.handle,
            worktree_id: rows.worktree_id,
            agent: rows.agent.id(),
            name: None,
            status: "starting",
            launch_token: rows.token,
            operation_id: None,
            created_at: now,
        },
    )
    .map_err(store_error)?;
    Ok(())
}

/// Everything a start receipt names.
struct StartReceipt<'a> {
    dispatch: &'a DispatchRow,
    task: &'a TaskRow,
    run: &'a orca_store::orchestration::RunRow,
    run_created: bool,
    worktree_id: &'a str,
    handle: &'a str,
    creates_worktree: bool,
    state: &'a str,
    last_error: Option<&'a str>,
}

fn start_result(receipt: StartReceipt<'_>) -> Value {
    let StartReceipt {
        dispatch,
        task,
        run,
        run_created,
        worktree_id,
        handle,
        creates_worktree,
        state,
        last_error,
    } = receipt;
    json!({
        "dispatchId": dispatch.id,
        "taskId": task.id,
        "runId": run.id,
        "run": { "id": run.id, "objective": run.objective, "created": run_created },
        "state": state,
        "receipt": {
            "dispatchId": dispatch.id,
            "taskId": task.id,
            "state": state,
        },
        "launch": {
            "requested": { "agent": dispatch.agent },
            "effective": { "agent": dispatch.agent },
        },
        "effects": [
            { "kind": "worktree", "id": worktree_id },
            { "kind": "terminal", "role": "agent", "id": handle },
        ],
        "keepOpenByDefault": creates_worktree,
        "lastError": last_error,
    })
}

// ---------------------------------------------------------------------------
// list / show / read
// ---------------------------------------------------------------------------

pub async fn list(context: HandlerContext, params: Map<String, Value>) -> Result<Value, RpcError> {
    let run = params::optional_str(&params, "run")?;
    let scope = if let Some(run) = run.clone() {
        json!({ "run": run, "source": "flag" })
    } else {
        json!({ "source": "all" })
    };
    let rows = {
        let store = open_store(&context)?;
        orchestration::list_dispatches(store.connection(), run.as_deref()).map_err(store_error)?
    };
    let mut counts = BTreeMap::new();
    let mut workers = Vec::with_capacity(rows.len());
    for row in &rows {
        let state = worker_state(row);
        *counts.entry(state.clone()).or_insert(0) += 1;
        workers.push(json!({
            "dispatchId": row.id,
            "taskId": row.task_id,
            "runId": row.run_id,
            "workerState": state,
            "dispatchStatus": row.status,
            "agentTerminalHandle": row.terminal_handle,
            "terminalState": terminal_state(&context, row)?,
            "resource": { "worktreeId": row.worktree_id },
            "outcome": row.outcome,
        }));
    }
    let mut result = json!({
        "workers": workers,
        "counts": counts,
        "scope": scope,
    });
    if params::bool_or(&params, "paginate", false)? {
        result["page"] = json!({ "hasMore": false, "nextCursor": Value::Null });
    }
    Ok(result)
}

fn worker_state(dispatch: &DispatchRow) -> String {
    match dispatch.status.as_str() {
        "starting" => "starting".to_owned(),
        "completed" => "completed".to_owned(),
        "failed" => "failed".to_owned(),
        "abandoned" => "abandoned".to_owned(),
        "stopped" => "stopped".to_owned(),
        "released" => "released".to_owned(),
        _ => "running".to_owned(),
    }
}

fn terminal_state(context: &HandlerContext, dispatch: &DispatchRow) -> Result<Value, RpcError> {
    let Some(handle) = dispatch.terminal_handle.as_deref() else {
        return Ok(json!("released"));
    };
    let store = open_store(context)?;
    let row = terminals::find(store.connection(), handle).map_err(store_error)?;
    Ok(match row {
        None => json!("released"),
        Some(row) if row.status == "exited" => json!("released"),
        Some(_) if dispatch.keep_open => json!("retained"),
        Some(_) => json!("active"),
    })
}

pub async fn show(context: HandlerContext, params: Map<String, Value>) -> Result<Value, RpcError> {
    let id = params::required_str(&params, "dispatch")?;
    let dispatch = find_dispatch(&context, &id)?;
    let state = worker_state(&dispatch);
    Ok(json!({
        "dispatch": dispatch_json(&dispatch),
        "worker": {
            "dispatchId": dispatch.id,
            "taskId": dispatch.task_id,
            "state": state,
            "stage": if state == "running" { "working" } else { state.as_str() },
            "agentTerminalHandle": dispatch.terminal_handle,
            "worktreeId": dispatch.worktree_id,
            "lastError": dispatch.error,
        },
        "terminalResource": {
            "terminalHandle": dispatch.terminal_handle,
            "worktreeId": dispatch.worktree_id,
            // `releaseState` is what the CLI's compact `worker-show` reads;
            // `terminalState` is the name `workerList` uses for the same fact.
            "releaseState": terminal_state(&context, &dispatch)?,
            "terminalState": terminal_state(&context, &dispatch)?,
        },
        "observation": { "agentWait": Value::Null },
        "autoReleaseAt": dispatch
            .auto_release_at
            .map(|at| json!(crate::time::iso8601_from_millis(at)))
            .unwrap_or(Value::Null),
    }))
}

pub async fn read(context: HandlerContext, params: Map<String, Value>) -> Result<Value, RpcError> {
    let id = params::required_str(&params, "dispatch")?;
    let dispatch = find_dispatch(&context, &id)?;
    let Some(handle) = dispatch.terminal_handle.as_deref() else {
        return Ok(json!({
            "source": "terminal",
            "terminal": { "tail": [] },
            "status": { "worker": worker_state(&dispatch), "liveness": "exited" },
            "archived": false,
        }));
    };
    let tail = terminal::read_tail(&context, handle, 8000).await?;
    let lines: Vec<&str> = tail.as_deref().unwrap_or_default().lines().collect();
    Ok(json!({
        "source": "terminal",
        "sourceExact": true,
        "terminal": { "tail": lines },
        "status": {
            "worker": worker_state(&dispatch),
            "liveness": if tail.is_some() { "live" } else { "exited" },
        },
        "archived": false,
    }))
}

// ---------------------------------------------------------------------------
// stop / retain / release / abandon
// ---------------------------------------------------------------------------

/// The daemon says the PTY id it was given does not exist.
fn pty_missing(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<orca_ptyd::client::RpcError>()
        .is_some_and(|rpc| rpc.code == "not_found")
}

pub async fn stop(context: HandlerContext, params: Map<String, Value>) -> Result<Value, RpcError> {
    let id = params::required_str(&params, "dispatch")?;
    let dispatch = find_dispatch(&context, &id)?;
    // Stock refuses to stop a terminal the user kept open from its tab
    // (`terminal_kept_open`). That is the tab-level Keep open, which marks the
    // resource `user_kept`; `worker-retain` and `worker-start --keep-open` mark
    // it `user_requested` and stay stoppable, and this runtime has no tab UI.
    let Some(handle) = dispatch.terminal_handle.as_deref() else {
        return Ok(stop_result(&dispatch, "already_finished", "none", None));
    };
    let row = {
        let store = open_store(&context)?;
        terminals::find(store.connection(), handle).map_err(store_error)?
    };
    let Some(row) = row else {
        return Ok(stop_result(&dispatch, "already_finished", "none", None));
    };
    // A Dispatch names exactly one terminal. If the row now belongs to
    // somebody else, killing it would stop a process this dispatch does not
    // own, so the stop is unconfirmed instead.
    if row.handle != handle {
        return Ok(stop_result(
            &dispatch,
            "stop_unknown",
            "none",
            Some("the dispatch's terminal identity no longer matches"),
        ));
    }
    let Some(pty_id) = row.pty_id.as_deref() else {
        // No PTY to inspect: only an already-exited row proves the process is
        // gone. Anything else is an unverified stop, not a settlement.
        if row.status == "exited" {
            return Ok(stop_result(&dispatch, "already_finished", "none", None));
        }
        return Ok(stop_result(
            &dispatch,
            "stop_unknown",
            "none",
            Some("the terminal has no PTY to verify against"),
        ));
    };
    let daemon = terminal::connect(&context).await?;
    let mut killed = false;
    match daemon.snapshot(pty_id).await {
        Ok(snapshot) if !snapshot.exited => match daemon.kill(pty_id).await {
            Ok(()) => killed = true,
            Err(error) if pty_missing(&error) => {}
            Err(error) => {
                return Err(RpcError::new(
                    codes::INTERNAL_ERROR,
                    format!("could not stop the worker: {error}"),
                ))
            }
        },
        Ok(_) => {}
        Err(error) if pty_missing(&error) => {}
        Err(error) => {
            return Ok(stop_result(
                &dispatch,
                "stop_unknown",
                "none",
                Some(&format!("could not inspect the worker PTY: {error}")),
            ))
        }
    }
    // Reaping drops the PTY record; a snapshot afterwards must say missing or
    // exited. If it still looks alive, the kill did not take and the Dispatch
    // must not be declared stopped.
    if let Err(error) = daemon.reap(pty_id).await {
        if !pty_missing(&error) {
            return Ok(stop_result(
                &dispatch,
                "stop_unknown",
                "none",
                Some(&format!("could not verify the worker exited: {error}")),
            ));
        }
    }
    match daemon.snapshot(pty_id).await {
        Ok(snapshot) if !snapshot.exited => {
            return Ok(stop_result(
                &dispatch,
                "stop_unknown",
                "none",
                Some("the worker process is still running"),
            ))
        }
        Ok(_) => {}
        Err(error) if pty_missing(&error) => {}
        Err(error) => {
            return Ok(stop_result(
                &dispatch,
                "stop_unknown",
                "none",
                Some(&format!("could not verify the worker exited: {error}")),
            ))
        }
    }
    {
        let store = open_store(&context)?;
        let now = time::now_millis();
        terminals::set_exit(store.connection(), handle, "exited", None, None, now)
            .map_err(store_error)?;
        orchestration::set_dispatch_status(
            store.connection(),
            &dispatch.id,
            "stopped",
            Some("stopped"),
            None,
            now,
        )
        .map_err(store_error)?;
        orchestration::set_task_status(store.connection(), &dispatch.task_id, "ready", None, now)
            .map_err(store_error)?;
    }
    Ok(stop_result(
        &dispatch,
        "stopped",
        if killed { "killed" } else { "none" },
        None,
    ))
}

fn stop_result(
    dispatch: &DispatchRow,
    state: &str,
    process_action: &str,
    last_error: Option<&str>,
) -> Value {
    json!({
        "dispatchId": dispatch.id,
        "state": state,
        "reason": if state == "stopped" { Value::Null } else { json!("the worker had already finished") },
        "processAction": process_action,
        "lastError": last_error,
        "helpers": [],
        "warnings": [],
    })
}

pub async fn retain(
    context: HandlerContext,
    params: Map<String, Value>,
) -> Result<Value, RpcError> {
    let id = params::required_str(&params, "dispatch")?;
    let dispatch = {
        let store = open_store(&context)?;
        orchestration::find_dispatch(store.connection(), &id)
            .map_err(store_error)?
            .ok_or_else(|| {
                RpcError::new(
                    "dispatch_not_found",
                    format!("Dispatch {id} was not found."),
                )
            })?
    };
    if dispatch.status == "released" {
        return Ok(json!({
            "dispatchId": dispatch.id,
            "state": "already_released",
            "processAction": "none",
            "archive": Value::Null,
            "lastError": Value::Null,
        }));
    }
    if !matches!(
        dispatch.status.as_str(),
        "completed" | "failed" | "stopped" | "abandoned"
    ) && dispatch.terminal_handle.is_none()
    {
        return Err(RpcError::new(
            "dispatch_inactive",
            format!(
                "Dispatch {id} is {}; only a settled dispatch can retain.",
                dispatch.status
            ),
        ));
    }
    if dispatch.terminal_handle.is_none() {
        return Ok(json!({
            "dispatchId": dispatch.id,
            "state": "retained",
            "reason": "no_owned_resource",
            "processAction": "none",
            "archive": Value::Null,
            "lastError": Value::Null,
        }));
    }
    {
        let store = open_store(&context)?;
        orchestration::set_dispatch_keep_open(
            store.connection(),
            &dispatch.id,
            true,
            time::now_millis(),
        )
        .map_err(store_error)?;
        // Retaining is stock's `user_requested`: cancel any pending auto-release.
        orchestration::set_dispatch_auto_release_at(
            store.connection(),
            &dispatch.id,
            None,
            time::now_millis(),
        )
        .map_err(store_error)?;
    }
    Ok(json!({
        "dispatchId": dispatch.id,
        "state": "retained",
        "reason": "user_requested",
        "processAction": "none",
        "archive": Value::Null,
        "lastError": Value::Null,
    }))
}

pub async fn release(
    context: HandlerContext,
    params: Map<String, Value>,
) -> Result<Value, RpcError> {
    let id = params::required_str(&params, "dispatch")?;
    let dispatch = {
        let store = open_store(&context)?;
        orchestration::find_dispatch(store.connection(), &id)
            .map_err(store_error)?
            .ok_or_else(|| {
                RpcError::new(
                    "dispatch_not_found",
                    format!("Dispatch {id} was not found."),
                )
            })?
    };
    if dispatch.status == "released" {
        return Ok(release_result(&dispatch, "already_released", "none", None));
    }
    // Release is post-completion cleanup. A live worker is stopped with
    // worker-stop; closing it here would kill work that is still running.
    if !matches!(
        dispatch.status.as_str(),
        "completed" | "failed" | "stopped" | "abandoned"
    ) {
        return Err(RpcError::new(
            "dispatch_inactive",
            format!(
                "Dispatch {id} is {}; only a settled worker can release. \
                 Use worker-stop to cancel an active worker.",
                dispatch.status
            ),
        ));
    }
    let Some(handle) = dispatch.terminal_handle.clone() else {
        return Ok(release_result(
            &dispatch,
            "retained",
            "none",
            Some("no_owned_resource"),
        ));
    };
    // A stopped or abandoned worker's terminal identity is not proven: the
    // process may have been killed without the runtime seeing it go.
    if matches!(dispatch.status.as_str(), "stopped" | "abandoned") {
        return Ok(release_result(
            &dispatch,
            "retained",
            "none",
            Some("identity_unproven"),
        ));
    }
    // Only close a terminal when this Dispatch is its last claimant.
    let shared = {
        let store = open_store(&context)?;
        orchestration::list_dispatches(store.connection(), Some(&dispatch.run_id))
            .map_err(store_error)?
            .into_iter()
            .filter(|other| {
                other.id != dispatch.id
                    && other.terminal_handle.as_deref() == Some(handle.as_str())
                    && matches!(other.status.as_str(), "starting" | "running" | "dispatched")
            })
            .count()
    };
    if shared > 0 {
        let store = open_store(&context)?;
        orchestration::set_dispatch_status(
            store.connection(),
            &dispatch.id,
            "released",
            None,
            None,
            time::now_millis(),
        )
        .map_err(store_error)?;
        return Ok(release_result(&dispatch, "released", "none", None));
    }
    // An exited terminal has nothing left to close, and stock reports that as
    // a different action than closing a live agent.
    let exited = {
        let store = open_store(&context)?;
        orca_store::terminals::find(store.connection(), &handle)
            .map_err(store_error)?
            .is_none_or(|terminal| terminal.status == "exited")
    };
    let closed = terminal::close_handle(&context, &handle).await?;
    {
        let store = open_store(&context)?;
        orchestration::set_dispatch_status(
            store.connection(),
            &dispatch.id,
            "released",
            None,
            None,
            time::now_millis(),
        )
        .map_err(store_error)?;
    }
    let process_action = if exited {
        "closed_exited_terminal"
    } else if closed {
        "closed_agent_terminal"
    } else {
        "none"
    };
    Ok(release_result(&dispatch, "released", process_action, None))
}

fn release_result(
    dispatch: &DispatchRow,
    state: &str,
    process_action: &str,
    reason: Option<&str>,
) -> Value {
    json!({
        "dispatchId": dispatch.id,
        "state": state,
        "reason": reason,
        "processAction": process_action,
        "archive": Value::Null,
        "lastError": Value::Null,
        "helpers": [],
    })
}

pub async fn abandon(
    context: HandlerContext,
    params: Map<String, Value>,
) -> Result<Value, RpcError> {
    let id = params::required_str(&params, "dispatch")?;
    let dispatch = find_dispatch(&context, &id)?;
    {
        let store = open_store(&context)?;
        let now = time::now_millis();
        orchestration::set_dispatch_status(
            store.connection(),
            &dispatch.id,
            "abandoned",
            Some("abandoned"),
            None,
            now,
        )
        .map_err(store_error)?;
        orchestration::set_task_status(store.connection(), &dispatch.task_id, "ready", None, now)
            .map_err(store_error)?;
    }
    Ok(json!({
        "dispatchId": dispatch.id,
        "state": "abandoned",
        "warning": "The worker process, if it is still running, was left alone. Stop it with worker-stop if needed.",
    }))
}
