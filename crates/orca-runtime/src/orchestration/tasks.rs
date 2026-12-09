//! Task creation, dependency readiness and status updates.

use orca_proto::{codes, RpcError};
use orca_store::orchestration::{self, TaskRow, TASK_STATUSES};
use orca_store::rusqlite::{self, Connection};
use serde_json::{json, Map, Value};

use crate::handlers::{new_id, open_store, params};
use crate::registry::HandlerContext;
use crate::time;

use super::{ensure_run, resolve_run, store_error};

pub fn task_json(task: &TaskRow) -> Value {
    json!({
        "id": task.id,
        "run_id": task.run_id,
        "spec": task.spec,
        "display_name": task.display_name,
        "task_title": task.task_title,
        "status": task.status,
        "deps": task.deps,
        "parent_id": task.parent_id,
        "dispatch_id": task.dispatch_id,
        "assignee_handle": task.assignee_handle,
        "result": task.result,
        "created_by_handle": task.created_by_handle,
        "created_at": task.created_at,
        "updated_at": task.updated_at,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn new_task_row(
    run_id: &str,
    spec: &str,
    display_name: Option<String>,
    task_title: Option<String>,
    deps: String,
    parent: Option<String>,
    caller: Option<String>,
    status: String,
) -> TaskRow {
    let now = time::now_millis();
    TaskRow {
        id: String::new(),
        run_id: run_id.to_owned(),
        spec: spec.to_owned(),
        display_name,
        task_title,
        status,
        deps,
        parent_id: parent,
        dispatch_id: None,
        assignee_handle: None,
        result: None,
        created_by_handle: caller,
        created_at: now,
        updated_at: now,
    }
}

pub async fn create(
    context: HandlerContext,
    params: Map<String, Value>,
) -> Result<Value, RpcError> {
    let spec = params::optional_str(&params, "spec")?.unwrap_or_default();
    let task_title = params::optional_str(&params, "taskTitle")?;
    let display_name = params::optional_str(&params, "displayName")?;
    if spec.trim().is_empty() && task_title.is_none() {
        return Err(params::invalid("spec", "is required"));
    }
    let deps = normalize_deps(&params)?;
    let parent = params::optional_str(&params, "parent")?;
    let caller = params::optional_str(&params, "callerTerminalHandle")?
        .or_else(|| params::optional_str(&params, "from").ok().flatten());
    let run = ensure_run(&context, &params, &spec)?;

    let store = open_store(&context)?;
    let connection = store.connection();
    if let Some(parent) = parent.as_deref() {
        if orchestration::find_task(connection, parent)
            .map_err(store_error)?
            .is_none()
        {
            return Err(RpcError::new(
                codes::INVALID_ARGUMENT,
                format!("no parent task {parent:?}"),
            ));
        }
    }
    let status = if deps_satisfied(connection, &deps).map_err(store_error)? {
        "ready"
    } else {
        "pending"
    };
    let mut task = new_task_row(
        &run.id,
        &spec,
        display_name,
        task_title,
        deps,
        parent,
        caller,
        status.to_owned(),
    );
    task.id = new_id(crate::ids::task_id())?;
    orchestration::insert_task(connection, &task).map_err(store_error)?;
    Ok(json!({"task": task_json(&task)}))
}

pub async fn update(
    context: HandlerContext,
    params: Map<String, Value>,
) -> Result<Value, RpcError> {
    let id = params::required_str(&params, "id")?;
    let status = params::required_str(&params, "status")?;
    if !TASK_STATUSES.contains(&status.as_str()) {
        return Err(params::invalid(
            "status",
            &format!(
                "invalid status {status:?}, expected one of {}",
                TASK_STATUSES.join(", ")
            ),
        ));
    }
    let result = match params.get("result") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(other) => Some(other.to_string()),
    };
    let store = open_store(&context)?;
    let connection = store.connection();
    if orchestration::find_task(connection, &id)
        .map_err(store_error)?
        .is_none()
    {
        return Err(not_found(&id));
    }
    orchestration::set_task_status(
        connection,
        &id,
        &status,
        result.as_deref(),
        time::now_millis(),
    )
    .map_err(store_error)?;
    if status == "completed" {
        promote_ready_dependents(connection).map_err(store_error)?;
    }
    let task = orchestration::find_task(connection, &id)
        .map_err(store_error)?
        .ok_or_else(|| not_found(&id))?;
    Ok(json!({"task": task_json(&task)}))
}

pub async fn list(context: HandlerContext, params: Map<String, Value>) -> Result<Value, RpcError> {
    let status = params::optional_str(&params, "status")?;
    let ready = params::bool_or(&params, "ready", false)?;
    let run_id = match params::optional_str(&params, "run")? {
        Some(id) => Some(id),
        None => resolve_run(&context, &params).ok().map(|run| run.id),
    };

    let store = open_store(&context)?;
    let connection = store.connection();
    promote_ready_dependents(connection).map_err(store_error)?;
    let rows = orchestration::list_tasks(connection, run_id.as_deref(), status.as_deref())
        .map_err(store_error)?;
    let rows: Vec<TaskRow> = if ready {
        rows.into_iter()
            .filter(|task| task.status == "ready")
            .collect()
    } else {
        rows
    };
    let count = rows.len();
    Ok(json!({
        "count": count,
        "tasks": rows.iter().map(task_json).collect::<Vec<_>>(),
        "runId": run_id,
    }))
}

/// `--deps` is a JSON array sent as a string; accept an array too.
pub fn normalize_deps(params: &Map<String, Value>) -> Result<String, RpcError> {
    match params.get("deps") {
        None | Some(Value::Null) => Ok("[]".to_owned()),
        Some(Value::String(text)) if text.trim().is_empty() => Ok("[]".to_owned()),
        Some(Value::String(text)) => {
            let ids: Vec<String> = serde_json::from_str(text)
                .map_err(|_| params::invalid("deps", "must be a JSON array of task ids"))?;
            Ok(serde_json::to_string(&ids).unwrap_or_else(|_| "[]".to_owned()))
        }
        Some(Value::Array(items)) => {
            let mut ids = Vec::with_capacity(items.len());
            for item in items {
                let id = item
                    .as_str()
                    .ok_or_else(|| params::invalid("deps", "must contain task ids"))?;
                ids.push(id.to_owned());
            }
            Ok(serde_json::to_string(&ids).unwrap_or_else(|_| "[]".to_owned()))
        }
        Some(_) => Err(params::invalid("deps", "must be a JSON array of task ids")),
    }
}

pub fn deps_satisfied(connection: &Connection, deps: &str) -> rusqlite::Result<bool> {
    let ids: Vec<String> = serde_json::from_str(deps).unwrap_or_default();
    for id in ids {
        let Some(task) = orchestration::find_task(connection, &id)? else {
            return Ok(false);
        };
        if task.status != "completed" {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A pending task whose dependencies are all completed becomes ready.
pub fn promote_ready_dependents(connection: &Connection) -> rusqlite::Result<()> {
    let now = time::now_millis();
    for task in orchestration::list_tasks(connection, None, Some("pending"))? {
        if deps_satisfied(connection, &task.deps)? {
            orchestration::set_task_status(connection, &task.id, "ready", None, now)?;
        }
    }
    Ok(())
}

fn not_found(id: &str) -> RpcError {
    RpcError::new(
        codes::INVALID_ARGUMENT,
        format!("no task {id:?}; run `orca orchestration task-list`"),
    )
}
