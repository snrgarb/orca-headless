//! Decision gates: create a question, list open gates, resolve one.

use orca_proto::RpcError;
use orca_store::orchestration::{self, GateRow};
use serde_json::{json, Map, Value};

use crate::handlers::{new_id, open_store, params};
use crate::registry::HandlerContext;
use crate::time;

use super::{resolve_run, store_error};

fn gate_json(gate: &GateRow) -> Value {
    json!({
        "id": gate.id,
        "run_id": gate.run_id,
        "task_id": gate.task_id,
        "question": gate.question,
        "options": gate.options,
        "status": gate.status,
        "resolution": gate.resolution,
        "created_by": gate.created_by,
        "resolved_by": gate.resolved_by,
        "created_at": gate.created_at,
        "resolved_at": gate.resolved_at,
    })
}

fn options_text(params: &Map<String, Value>) -> Result<Option<String>, RpcError> {
    match params.get("options") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.trim().is_empty() => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(Value::Array(items)) => {
            let list: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
            Ok(Some(serde_json::to_string(&list).unwrap_or_default()))
        }
        Some(_) => Err(params::invalid(
            "options",
            "must be a JSON array of options",
        )),
    }
}

pub async fn create(
    context: HandlerContext,
    params: Map<String, Value>,
) -> Result<Value, RpcError> {
    let task_id = params::required_str(&params, "task")?;
    let question = params::required_str(&params, "question")?;
    let options = options_text(&params)?;
    let caller = params::optional_str(&params, "from")?;
    let store = open_store(&context)?;
    let connection = store.connection();
    let task = orchestration::find_task(connection, &task_id)
        .map_err(store_error)?
        .ok_or_else(|| {
            RpcError::new(
                orca_proto::codes::INVALID_ARGUMENT,
                format!("no task {task_id:?}"),
            )
        })?;
    // Stock refuses to open a gate under a supervised dispatch: the question
    // would race a worker that is already acting on the task.
    if let Some(active) =
        orchestration::dispatch_for_task(connection, &task_id).map_err(store_error)?
    {
        if matches!(
            active.status.as_str(),
            "starting" | "running" | "dispatched"
        ) {
            return Err(RpcError::new(
                "task_not_startable",
                format!(
                    "Task {task_id} cannot open a gate while supervised Dispatch {} is active; stop or settle its worker first.",
                    active.id
                ),
            ));
        }
    }
    let gate = GateRow {
        id: new_id(crate::ids::gate_id())?,
        run_id: task.run_id,
        task_id: task_id.clone(),
        question,
        options,
        status: "open".to_owned(),
        resolution: None,
        created_by: caller,
        resolved_by: None,
        created_at: time::now_millis(),
        resolved_at: None,
    };
    orchestration::insert_gate(connection, &gate).map_err(store_error)?;
    // An open gate holds the task: stock Orca moves it to `blocked` so a
    // coordinator cannot dispatch it behind the unanswered question.
    if matches!(task.status.as_str(), "pending" | "ready") {
        orchestration::set_task_status(connection, &task_id, "blocked", None, time::now_millis())
            .map_err(store_error)?;
    }
    Ok(json!({"gate": gate_json(&gate)}))
}

pub async fn list(context: HandlerContext, params: Map<String, Value>) -> Result<Value, RpcError> {
    let run = match params::optional_str(&params, "run")? {
        Some(id) => Some(id),
        None => resolve_run(&context, &params).ok().map(|run| run.id),
    };
    let task = params::optional_str(&params, "task")?;
    let status = params::optional_str(&params, "status")?;
    let store = open_store(&context)?;
    let rows = orchestration::list_gates(
        store.connection(),
        run.as_deref(),
        task.as_deref(),
        status.as_deref(),
    )
    .map_err(store_error)?;
    Ok(json!({
        "count": rows.len(),
        "gates": rows.iter().map(gate_json).collect::<Vec<_>>(),
        "runId": run,
    }))
}

pub async fn resolve(
    context: HandlerContext,
    params: Map<String, Value>,
) -> Result<Value, RpcError> {
    let id = params::required_str(&params, "id")?;
    let resolution = params::required_str(&params, "resolution")?;
    let caller = params::optional_str(&params, "from")?;
    let store = open_store(&context)?;
    let connection = store.connection();
    if orchestration::find_gate(connection, &id)
        .map_err(store_error)?
        .is_none()
    {
        return Err(RpcError::new(
            orca_proto::codes::INVALID_ARGUMENT,
            format!("no gate {id:?}; run `orca orchestration gate-list`"),
        ));
    }
    orchestration::resolve_gate(
        connection,
        &id,
        &resolution,
        caller.as_deref(),
        time::now_millis(),
    )
    .map_err(store_error)?;
    let gate = orchestration::find_gate(connection, &id)
        .map_err(store_error)?
        .ok_or_else(|| RpcError::new("internal_error", "the gate row disappeared"))?;
    // Stock returns the task to `ready` as soon as a gate is resolved.
    if let Some(task) = orchestration::find_task(connection, &gate.task_id).map_err(store_error)? {
        if task.status == "blocked" {
            orchestration::set_task_status(
                connection,
                &gate.task_id,
                "ready",
                None,
                time::now_millis(),
            )
            .map_err(store_error)?;
        }
    }
    Ok(json!({"gate": gate_json(&gate)}))
}
