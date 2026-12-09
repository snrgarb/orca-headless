//! Run lifecycle: create, use, current, list, show, stop and reset.

use orca_proto::{codes, RpcError};
use orca_store::orchestration::{self, RunRow};
use serde_json::{json, Map, Value};

use crate::handlers::{new_id, open_store, params};
use crate::registry::HandlerContext;
use crate::time;

use super::{resolve_run, store_error};

pub fn run_json(run: &RunRow) -> Value {
    json!({
        "id": run.id,
        "objective": run.objective,
        "status": run.status,
        "bound_handle": run.bound_handle,
        "current": run.current,
        "consumer_generation": 1,
        "created_at": run.created_at,
        "updated_at": run.updated_at,
    })
}

pub async fn create(
    context: HandlerContext,
    params: Map<String, Value>,
) -> Result<Value, RpcError> {
    let objective = params::required_str(&params, "objective")?;
    let caller = params::optional_str(&params, "from")?;
    let now = time::now_millis();
    let run = RunRow {
        id: new_id(crate::ids::run_id())?,
        objective: objective.clone(),
        status: "active".to_owned(),
        bound_handle: caller.clone(),
        current: true,
        created_at: now,
        updated_at: now,
    };
    let store = open_store(&context)?;
    let connection = store.connection();
    orchestration::insert_run(connection, &run).map_err(store_error)?;
    orchestration::mark_current(connection, &run.id, now).map_err(store_error)?;
    Ok(json!({"run": run_json(&run)}))
}

pub async fn use_run(
    context: HandlerContext,
    params: Map<String, Value>,
) -> Result<Value, RpcError> {
    let id = params::required_str(&params, "id")?;
    let caller = params::optional_str(&params, "from")?;
    let now = time::now_millis();
    let store = open_store(&context)?;
    let connection = store.connection();
    let run = orchestration::find_run(connection, &id)
        .map_err(store_error)?
        .ok_or_else(|| not_found(&id))?;
    orchestration::mark_current(connection, &run.id, now).map_err(store_error)?;
    orchestration::bind_run(connection, &run.id, caller.as_deref(), now).map_err(store_error)?;
    let run = orchestration::find_run(connection, &id)
        .map_err(store_error)?
        .ok_or_else(|| not_found(&id))?;
    Ok(json!({"run": run_json(&run)}))
}

pub async fn current(
    context: HandlerContext,
    params: Map<String, Value>,
) -> Result<Value, RpcError> {
    let caller = params::optional_str(&params, "from")?;
    let store = open_store(&context)?;
    let run =
        orchestration::current_run(store.connection(), caller.as_deref()).map_err(store_error)?;
    Ok(json!({"run": run.as_ref().map(run_json)}))
}

pub async fn list(context: HandlerContext, params: Map<String, Value>) -> Result<Value, RpcError> {
    let limit = params::optional_u64(&params, "limit")?
        .unwrap_or(10)
        .clamp(1, 200);
    let cursor = params::optional_u64(&params, "cursor")?;
    let store = open_store(&context)?;
    let rows = orchestration::list_runs(store.connection(), limit + 1, cursor.map(|c| c as i64))
        .map_err(store_error)?;
    let has_more = rows.len() as u64 > limit;
    let runs: Vec<Value> = rows.iter().take(limit as usize).map(run_json).collect();
    let next_cursor = if has_more {
        rows.get(limit as usize).map(|row| json!(row.created_at))
    } else {
        None
    };
    Ok(json!({"runs": runs, "nextCursor": next_cursor}))
}

pub async fn show(context: HandlerContext, params: Map<String, Value>) -> Result<Value, RpcError> {
    let id = params::required_str(&params, "id")?;
    let store = open_store(&context)?;
    let run = orchestration::find_run(store.connection(), &id)
        .map_err(store_error)?
        .ok_or_else(|| not_found(&id))?;
    Ok(json!({"run": run_json(&run)}))
}

pub async fn stop(context: HandlerContext, params: Map<String, Value>) -> Result<Value, RpcError> {
    let id = params::required_str(&params, "id")?;
    let store = open_store(&context)?;
    let connection = store.connection();
    let run = orchestration::find_run(connection, &id)
        .map_err(store_error)?
        .ok_or_else(|| not_found(&id))?;
    orchestration::stop_run(connection, &id, time::now_millis()).map_err(store_error)?;
    Ok(json!({"run": run_json(&run), "stopped": true}))
}

pub async fn reset(context: HandlerContext, params: Map<String, Value>) -> Result<Value, RpcError> {
    let all = params::bool_or(&params, "all", false)?;
    let tasks = params::bool_or(&params, "tasks", false)?;
    let messages = params::bool_or(&params, "messages", false)?;
    if !all && !tasks && !messages {
        return Err(params::invalid(
            "all",
            "choose exactly one reset scope: all, tasks or messages",
        ));
    }
    let store = open_store(&context)?;
    let connection = store.connection();
    let mut removed = json!({"tasks": 0, "dispatches": 0, "workers": 0, "runs": 0});
    if messages {
        let count = orchestration::delete_messages(connection).map_err(store_error)?;
        removed["messages"] = json!(count);
        return Ok(json!({"reset": "messages", "removed": removed}));
    }

    let dispatch_count = orchestration::delete_dispatches(connection).map_err(store_error)?;
    orchestration::delete_gates(connection).map_err(store_error)?;
    let task_count = orchestration::delete_tasks(connection).map_err(store_error)?;
    removed["tasks"] = json!(task_count);
    removed["dispatches"] = json!(dispatch_count);
    removed["workers"] = json!(dispatch_count);
    if all {
        let run_count = orchestration::delete_runs(connection).map_err(store_error)?;
        removed["runs"] = json!(run_count);
        Ok(json!({"reset": "all", "removed": removed}))
    } else {
        Ok(json!({"reset": "tasks", "removed": removed}))
    }
}

/// Resolve the Run a caller means, for methods that accept `run`.
pub fn for_params(
    context: &HandlerContext,
    params: &Map<String, Value>,
) -> Result<RunRow, RpcError> {
    resolve_run(context, params)
}

fn not_found(id: &str) -> RpcError {
    RpcError::new(
        codes::INVALID_ARGUMENT,
        format!("no Run {id:?}; run `orca orchestration run-list`"),
    )
}
