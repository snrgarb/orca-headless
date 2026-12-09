//! `orchestration.dispatch` and `dispatchShow`.
//!
//! Dispatch assigns a Task to an existing terminal. `workerStart` uses the same
//! row and the same preamble (see `workers.rs`).

use orca_proto::{codes, RpcError};
use orca_store::orchestration::{self, DispatchRow, TaskRow};
use serde_json::{json, Map, Value};

use crate::handlers::{open_store, params, terminal};
use crate::registry::HandlerContext;
use crate::time;

use super::preamble::{self, Preamble};
use super::{ensure_run, store_error};

pub(crate) fn dispatch_json(dispatch: &DispatchRow) -> Value {
    json!({
        "id": dispatch.id,
        "run_id": dispatch.run_id,
        "task_id": dispatch.task_id,
        "status": dispatch.status,
        "assignee_handle": dispatch.assignee_handle,
        "creator_handle": dispatch.creator_handle,
        "worktree_id": dispatch.worktree_id,
        "agent": dispatch.agent,
        "terminal_handle": dispatch.terminal_handle,
        "agent_session_id": dispatch.agent_session_id,
        "keep_open": dispatch.keep_open,
        "outcome": dispatch.outcome,
        "error": dispatch.error,
        "created_at": dispatch.created_at,
        "updated_at": dispatch.updated_at,
    })
}

pub(crate) fn build_preamble(task: &TaskRow, dispatch: &DispatchRow) -> String {
    preamble::render(&Preamble {
        cli: "orca",
        task_id: &task.id,
        dispatch_id: &dispatch.id,
        worker_handle: dispatch.terminal_handle.as_deref().unwrap_or("unknown"),
        coordinator_handle: dispatch.creator_handle.as_deref(),
        task_spec: &task.spec,
        can_subdispatch: false,
    })
}

/// Write a dispatch preamble into its terminal. `Ok(false)` means the terminal
/// vanished; callers decide whether that is an error.
pub(crate) async fn inject(
    context: &HandlerContext,
    dispatch: &DispatchRow,
    task: &TaskRow,
) -> Result<bool, RpcError> {
    let Some(handle) = dispatch.terminal_handle.as_deref() else {
        return Ok(false);
    };
    let text = build_preamble(task, dispatch);
    terminal::send_agent_prompt(context, handle, &text).await
}

pub async fn dispatch(
    context: HandlerContext,
    params: Map<String, Value>,
) -> Result<Value, RpcError> {
    let task_id = params::required_str(&params, "task")?;
    let to = params::required_str(&params, "to")?;
    let caller = params::optional_str(&params, "from")?;
    let dry_run = params::bool_or(&params, "dryRun", false)?;
    let return_preamble = params::bool_or(&params, "returnPreamble", false)?;
    let inject_now = params::bool_or(&params, "inject", false)?;

    let store = open_store(&context)?;
    let connection = store.connection();
    let task = orchestration::find_task(connection, &task_id)
        .map_err(store_error)?
        .ok_or_else(|| {
            RpcError::new(
                codes::INVALID_ARGUMENT,
                format!("no task {task_id:?}; run `orca orchestration task-list`"),
            )
        })?;
    let run = if params.contains_key("run") || task.run_id.is_empty() {
        ensure_run(&context, &params, &task.spec)?
    } else {
        orchestration::find_run(connection, &task.run_id)
            .map_err(store_error)?
            .ok_or_else(|| {
                RpcError::new(
                    codes::INTERNAL_ERROR,
                    format!("task {task_id:?} refers to a missing Run"),
                )
            })?
    };

    let now = time::now_millis();
    // Bind reports to the target pane now, while its terminal row exists. The
    // handle alone is public in `worker-list`, so it is not proof.
    let assignee_pane_key = orca_store::terminals::find(connection, &to)
        .map_err(store_error)?
        .map(|terminal| terminal.pane_key);
    let mut dispatch = DispatchRow {
        id: crate::handlers::new_id(crate::ids::dispatch_id())?,
        run_id: run.id.clone(),
        task_id: task.id.clone(),
        status: "running".to_owned(),
        assignee_handle: Some(to.clone()),
        creator_handle: caller.clone(),
        worktree_id: None,
        agent: None,
        terminal_handle: Some(to.clone()),
        agent_session_id: None,
        keep_open: false,
        outcome: None,
        error: None,
        auto_release_at: None,
        assignee_pane_key,
        created_at: now,
        updated_at: now,
    };
    if dry_run {
        let text = build_preamble(&task, &dispatch);
        return Ok(json!({"dispatch": dispatch_json(&dispatch), "preamble": text}));
    }
    orchestration::insert_dispatch(connection, &dispatch).map_err(store_error)?;
    orchestration::assign_task(connection, &task.id, &dispatch.id, &to, now)
        .map_err(store_error)?;

    // Unlike the stock `--inject` flag (off by default), a dispatch that names
    // a live managed terminal delivers its preamble: a dispatch that never
    // reaches the worker would otherwise look successful.
    let delivered = inject_now || true;
    let wrote = if delivered {
        match inject(&context, &dispatch, &task).await {
            Ok(wrote) => wrote,
            Err(error) => {
                // The dispatch row exists; do not lose it because the terminal
                // vanished mid-write.
                let store = open_store(&context)?;
                let _ = orchestration::set_dispatch_status(
                    store.connection(),
                    &dispatch.id,
                    "failed",
                    None,
                    Some(&error.message),
                    time::now_millis(),
                );
                return Err(error);
            }
        }
    } else {
        false
    };
    if !wrote && delivered {
        let store = open_store(&context)?;
        orchestration::set_dispatch_status(
            store.connection(),
            &dispatch.id,
            "failed",
            None,
            Some("the target terminal is not live"),
            time::now_millis(),
        )
        .map_err(store_error)?;
        dispatch.status = "failed".to_owned();
        dispatch.error = Some("the target terminal is not live".to_owned());
    }
    let mut result = json!({"dispatch": dispatch_json(&dispatch)});
    if return_preamble {
        result["preamble"] = json!(build_preamble(&task, &dispatch));
    }
    Ok(result)
}

pub async fn show(context: HandlerContext, params: Map<String, Value>) -> Result<Value, RpcError> {
    let task_id = params::required_str(&params, "task")?;
    let want_preamble = params::bool_or(&params, "preamble", false)?;
    let store = open_store(&context)?;
    let connection = store.connection();
    let dispatch = orchestration::dispatch_for_task(connection, &task_id).map_err(store_error)?;
    let Some(dispatch) = dispatch else {
        return Ok(json!({"dispatch": Value::Null}));
    };
    let mut result = json!({"dispatch": dispatch_json(&dispatch)});
    if want_preamble {
        if let Some(task) = orchestration::find_task(connection, &task_id).map_err(store_error)? {
            result["preamble"] = json!(build_preamble(&task, &dispatch));
        }
    }
    Ok(result)
}
