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
                codes::INVALID_ARGUMENT,
                format!("no Dispatch {id:?}; run `orca orchestration worker-list`"),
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
    let agent_name = params::required_str(&params, "agent")?;
    let agent = AgentKind::parse(&agent_name).ok_or_else(|| {
        RpcError::new(
            codes::INVALID_ARGUMENT,
            format!("Unknown TUI agent {agent_name:?}; expected claude, codex or opencode"),
        )
    })?;
    let model = params::optional_str(&params, "model")?;
    let effort = params::optional_str(&params, "effort")?;
    let timeout = match params::optional_u64(&params, "timeoutMs")? {
        Some(ms) if ms > 0 => {
            Duration::from_millis(ms).clamp(Duration::from_secs(1), MAX_READY_TIMEOUT)
        }
        _ => DEFAULT_READY_TIMEOUT,
    };

    let handle = new_id(crate::ids::terminal_handle())?;
    let pane_key = new_id(crate::ids::pane_key())?;
    let session_id = new_id(crate::ids::agent_session_id())?;
    let token = new_id(crate::ids::hook_token())?;
    let plan = {
        let launch = LaunchContext {
            data_dir: &context.data_dir,
            session_id: &session_id,
            token: &token,
            pane_key: &pane_key,
            terminal_handle: &handle,
            worktree_id: &worktree.id,
            port: context.hooks.port(),
            model: model.as_deref(),
            effort: effort.as_deref(),
        };
        agent_launch::prepare(agent, &launch).map_err(|error| {
            RpcError::new(
                codes::INTERNAL_ERROR,
                format!("could not prepare the {} launch: {error}", agent.id()),
            )
        })?
    };

    insert_rows(
        &context,
        &worktree.id,
        &handle,
        &pane_key,
        &session_id,
        &token,
        agent,
    )?;
    context.hooks.register(&token, &session_id, &pane_key);
    let spawned = terminal::spawn_agent_pty(
        &context, &worktree, &handle, &pane_key, plan.argv, &plan.env,
    )
    .await;
    if let Err(error) = spawned {
        context.hooks.unregister(&token);
        if let Ok(store) = open_store(&context) {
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
        let store = open_store(&context)?;
        let connection = store.connection();
        let now = time::now_millis();
        let dispatch = DispatchRow {
            id: new_id(crate::ids::dispatch_id())?,
            run_id: run.id.clone(),
            task_id: task.id.clone(),
            status: "starting".to_owned(),
            assignee_handle: Some(handle.clone()),
            creator_handle: caller.clone(),
            worktree_id: Some(worktree.id.clone()),
            agent: Some(agent.id().to_owned()),
            terminal_handle: Some(handle.clone()),
            agent_session_id: Some(session_id.clone()),
            keep_open: false,
            outcome: None,
            error: None,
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

    let ready = terminal::wait_idle(&context, &handle, timeout).await?;
    let mut dispatch = {
        let store = open_store(&context)?;
        orchestration::find_dispatch(store.connection(), &dispatch.id)
            .map_err(store_error)?
            .unwrap_or(dispatch)
    };
    if !ready {
        dispatch.error = Some(format!(
            "the agent did not report readiness within {} ms",
            timeout.as_millis()
        ));
    }

    let text = build_preamble(&task, &dispatch);
    let wrote = terminal::send_agent_prompt(&context, &handle, &text).await?;
    if !wrote {
        let store = open_store(&context)?;
        orchestration::set_dispatch_status(
            store.connection(),
            &dispatch.id,
            "failed",
            None,
            Some("the worker terminal exited before the task was injected"),
            time::now_millis(),
        )
        .map_err(store_error)?;
        orchestration::set_task_status(
            store.connection(),
            &task.id,
            "ready",
            None,
            time::now_millis(),
        )
        .map_err(store_error)?;
        return Ok(start_result(
            &dispatch,
            &task,
            &run,
            run_created,
            &worktree.id,
            &handle,
            creates_worktree,
            "failed",
            Some("the worker terminal exited before the task was injected"),
        ));
    }

    Ok(start_result(
        &dispatch,
        &task,
        &run,
        run_created,
        &worktree.id,
        &handle,
        creates_worktree,
        "ready",
        dispatch.error.as_deref(),
    ))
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

#[allow(clippy::too_many_arguments)]
fn insert_rows(
    context: &HandlerContext,
    worktree_id: &str,
    handle: &str,
    pane_key: &str,
    session_id: &str,
    token: &str,
    agent: AgentKind,
) -> Result<(), RpcError> {
    let store = open_store(context)?;
    let connection = store.connection();
    let now = time::now_millis();
    terminals::insert(
        connection,
        &NewTerminal {
            handle,
            worktree_id: Some(worktree_id),
            pane_key,
            title: Some(agent.id()),
            created_at: now,
        },
    )
    .map_err(store_error)?;
    agents::insert(
        connection,
        &NewAgentSession {
            id: session_id,
            terminal_handle: handle,
            worktree_id,
            agent: agent.id(),
            name: None,
            status: "starting",
            launch_token: token,
            operation_id: None,
            created_at: now,
        },
    )
    .map_err(store_error)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn start_result(
    dispatch: &DispatchRow,
    task: &TaskRow,
    run: &orca_store::orchestration::RunRow,
    run_created: bool,
    worktree_id: &str,
    handle: &str,
    creates_worktree: bool,
    state: &str,
    last_error: Option<&str>,
) -> Value {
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
        "autoReleaseAt": Value::Null,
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

pub async fn stop(context: HandlerContext, params: Map<String, Value>) -> Result<Value, RpcError> {
    let id = params::required_str(&params, "dispatch")?;
    let dispatch = find_dispatch(&context, &id)?;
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
    let daemon = terminal::connect(&context).await?;
    let killed = match row.pty_id.as_deref() {
        Some(pty_id) => match daemon.snapshot(pty_id).await {
            Ok(snapshot) if !snapshot.exited => {
                daemon.kill(pty_id).await.map_err(|error| {
                    RpcError::new(
                        codes::INTERNAL_ERROR,
                        format!("could not stop the worker: {error}"),
                    )
                })?;
                true
            }
            Ok(_) => false,
            Err(error) if error.to_string().contains("missing") => false,
            Err(error) => {
                return Ok(stop_result(
                    &dispatch,
                    "stop_unknown",
                    "none",
                    Some(&format!("could not inspect the worker PTY: {error}")),
                ))
            }
        },
        None => false,
    };
    {
        let store = open_store(&context)?;
        let now = time::now_millis();
        if let Some(pty_id) = row.pty_id.as_deref() {
            let _ = daemon.reap(pty_id).await;
        }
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
    let dispatch = find_dispatch(&context, &id)?;
    if dispatch.terminal_handle.is_none() {
        return Ok(json!({
            "dispatchId": dispatch.id,
            "state": "released",
            "reason": "no_owned_resource",
            "processAction": "none",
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
    }
    Ok(json!({
        "dispatchId": dispatch.id,
        "state": "retained",
        "reason": Value::Null,
        "processAction": "none",
        "lastError": Value::Null,
    }))
}

pub async fn release(
    context: HandlerContext,
    params: Map<String, Value>,
) -> Result<Value, RpcError> {
    let id = params::required_str(&params, "dispatch")?;
    let dispatch = find_dispatch(&context, &id)?;
    let Some(handle) = dispatch.terminal_handle.clone() else {
        return Ok(release_result(&dispatch, "already_finished", "none"));
    };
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
        return Ok(release_result(&dispatch, "released", "none"));
    }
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
    Ok(release_result(
        &dispatch,
        "released",
        if closed { "closed" } else { "none" },
    ))
}

fn release_result(dispatch: &DispatchRow, state: &str, process_action: &str) -> Value {
    json!({
        "dispatchId": dispatch.id,
        "state": state,
        "reason": Value::Null,
        "processAction": process_action,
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
