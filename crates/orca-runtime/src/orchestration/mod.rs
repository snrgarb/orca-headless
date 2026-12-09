//! The orchestration method family: Runs, Tasks, Dispatch, workers, mail and
//! decision gates.
//!
//! The stock CLI 1.4.279 is the only client. Every mutating method carries the
//! `orchestration.contract.v1` envelope (`orchestrationContractVersion`) and an
//! idempotency key (`orchestrationRequestId`); a retry with the same key must
//! return the stored result without repeating the effect (matrix §1, §5).
//!
//! Scope is the minimal subset orcad exposes locally: no federation, no peer
//! mail and no bot tables. Unsupported federation flags answer a structured
//! error rather than pretending to work (TC-13).

use std::future::Future;

use orca_proto::{codes, RpcError};
use serde_json::{Map, Value};

use crate::handlers::{open_store, params};
use crate::registry::{CallContext, HandlerContext, Registry, Visibility};

pub mod caller;
pub mod dispatch;
pub mod gates;
pub mod hub;
pub mod messages;
pub mod monitor;
pub mod preamble;
pub mod runs;
pub mod tasks;
pub mod wake;
pub mod workers;

pub use hub::Hub;

/// Register every orchestration method this build implements.
pub fn register(registry: &mut Registry, context: &HandlerContext) {
    // Runs.
    register_mutation(registry, context, "orchestration.runCreate", runs::create);
    register_mutation(registry, context, "orchestration.runUse", runs::use_run);
    register_read(registry, context, "orchestration.runCurrent", runs::current);
    register_read(registry, context, "orchestration.runList", runs::list);
    register_read(registry, context, "orchestration.runShow", runs::show);
    register_mutation(registry, context, "orchestration.runStop", runs::stop);
    register_mutation(registry, context, "orchestration.reset", runs::reset);

    // Tasks.
    register_mutation(registry, context, "orchestration.taskCreate", tasks::create);
    register_mutation(registry, context, "orchestration.taskUpdate", tasks::update);
    register_read(registry, context, "orchestration.taskList", tasks::list);

    // Dispatch.
    register_mutation(
        registry,
        context,
        "orchestration.dispatch",
        dispatch::dispatch,
    );
    register_read(
        registry,
        context,
        "orchestration.dispatchShow",
        dispatch::show,
    );

    // Workers.
    register_read(registry, context, "orchestration.workerList", workers::list);
    register_read(registry, context, "orchestration.workerShow", workers::show);
    register_read(registry, context, "orchestration.workerRead", workers::read);
    register_mutation(
        registry,
        context,
        "orchestration.workerStart",
        workers::start,
    );
    register_mutation(registry, context, "orchestration.workerStop", workers::stop);
    register_mutation(
        registry,
        context,
        "orchestration.workerRelease",
        workers::release,
    );
    register_mutation(
        registry,
        context,
        "orchestration.workerRetain",
        workers::retain,
    );
    // `worker-keep-open` in 1.4.279 maps to `workerRetain`; registering the
    // old name as the same handler is harmless and helps older clients.
    register_mutation(
        registry,
        context,
        "orchestration.workerKeepOpen",
        workers::retain,
    );
    register_mutation(
        registry,
        context,
        "orchestration.workerAbandon",
        workers::abandon,
    );

    // Mail. `check` is not contract-gated: `--peek` and `--all` are reads the
    // CLI sends without an envelope, and the default read only marks its own
    // batch handled.
    register_read(registry, context, "orchestration.check", messages::check);
    register_mutation(registry, context, "orchestration.send", messages::send);
    register_mutation(registry, context, "orchestration.reply", messages::reply);
    register_read(registry, context, "orchestration.inbox", messages::inbox);
    register_mutation(registry, context, "orchestration.ask", messages::ask);
    register_mutation(
        registry,
        context,
        "orchestration.approvalAnswer",
        messages::approval_answer,
    );

    // Decision gates.
    register_mutation(registry, context, "orchestration.gateCreate", gates::create);
    register_read(registry, context, "orchestration.gateList", gates::list);
    register_mutation(
        registry,
        context,
        "orchestration.gateResolve",
        gates::resolve,
    );

    // Caller info.
    register_read(
        registry,
        context,
        "orchestration.requestShow",
        caller::request_show,
    );
    register_read(
        registry,
        context,
        "orchestration.callerShow",
        caller::caller_show,
    );
    register_read(
        registry,
        context,
        "orchestration.partyLocation",
        caller::party_location,
    );
}

/// The error every mutation returns without the contract envelope.
pub fn migration_required() -> RpcError {
    RpcError::new(
        "orchestration_migration_required",
        "The connected Orca runtime does not support the current orchestration \
         contract. No effects were applied.",
    )
    .with_data(serde_json::json!({
        "reason": "runtime_capability_missing",
        "requiredContractVersion": 1,
        "effectsApplied": false,
        "guide": {},
        "nextCommandArgs": ["skills", "get", "orchestration", "--full"],
        "nextSteps": ["Run `orca skills get orchestration --full` and follow the guide."],
    }))
}

/// A read-only orchestration method: no contract, no idempotency.
fn register_read<F, Fut>(
    registry: &mut Registry,
    context: &HandlerContext,
    method: &'static str,
    handler: F,
) where
    F: Fn(HandlerContext, Map<String, Value>) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Result<Value, RpcError>> + Send + 'static,
{
    let context = context.clone();
    registry.register_scoped(method, Visibility::Any, move |_call, params| {
        let context = context.clone();
        let handler = handler.clone();
        Box::pin(async move {
            let params = params::object(params)?;
            handler(context, params).await
        })
    });
}

/// A mutating orchestration method: enforce the contract and replay a stored
/// result for the same `orchestrationRequestId`.
fn register_mutation<F, Fut>(
    registry: &mut Registry,
    context: &HandlerContext,
    method: &'static str,
    handler: F,
) where
    F: Fn(HandlerContext, Map<String, Value>) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Result<Value, RpcError>> + Send + 'static,
{
    let context = context.clone();
    registry.register_scoped(method, Visibility::Any, move |call, params| {
        let context = context.clone();
        let handler = handler.clone();
        let call = call.clone();
        Box::pin(async move {
            let params = params::object(params)?;
            run_mutation(&context, &call, method, params, handler).await
        })
    });
}

async fn run_mutation<F, Fut>(
    context: &HandlerContext,
    call: &CallContext,
    method: &'static str,
    params: Map<String, Value>,
    handler: F,
) -> Result<Value, RpcError>
where
    F: Fn(HandlerContext, Map<String, Value>) -> Fut,
    Fut: Future<Output = Result<Value, RpcError>>,
{
    // `dispatch --dry-run` applies nothing, and the CLI sends no envelope for
    // it; every other mutation must carry the contract.
    let dry_run = method == "orchestration.dispatch"
        && params.get("dryRun").and_then(Value::as_bool) == Some(true);
    if !dry_run {
        require_contract(call)?;
    }
    let request_id = call
        .orchestration()
        .and_then(|envelope| envelope.request_id())
        .map(str::to_owned);

    if let Some(request_id) = request_id.as_deref() {
        let hash = params_hash(&params);
        if let Some(outcome) = lookup_request(context, request_id, method, &hash)? {
            match outcome {
                StoredOutcome::Completed(value) => return Ok(value),
                StoredOutcome::Failed(error) => return Err(error),
                StoredOutcome::Pending => {
                    // Another connection claimed the same id a moment ago. Its
                    // effect is not finished, so tell the caller to retry
                    // rather than run it twice.
                    return Err(RpcError::new(
                        "runtime_busy",
                        "This orchestration request is still being applied. Retry the same request id.",
                    )
                    .with_data(serde_json::json!({"orchestrationRequestId": request_id})));
                }
            }
        }
        let opened = {
            let store = open_store(context)?;
            orca_store::orchestration::begin_request(
                store.connection(),
                request_id,
                method,
                &params_hash(&params),
                crate::time::now_millis(),
            )
            .map_err(store_error)?
        };
        if !opened {
            // A concurrent caller inserted the row between our read and the
            // `INSERT OR IGNORE`; re-read so a method mismatch is still caught.
            if let Some(outcome) =
                lookup_request(context, request_id, method, &params_hash(&params))?
            {
                match outcome {
                    StoredOutcome::Completed(value) => return Ok(value),
                    StoredOutcome::Failed(error) => return Err(error),
                    StoredOutcome::Pending => {
                        return Err(RpcError::new(
                            "runtime_busy",
                            "This orchestration request is still being applied. Retry the same request id.",
                        )
                        .with_data(serde_json::json!({"orchestrationRequestId": request_id})));
                    }
                }
            }
        }
    }

    let outcome = handler(context.clone(), params).await;
    if let Some(request_id) = request_id.as_deref() {
        record_outcome(context, request_id, &outcome)?;
    }
    outcome
}

/// Version 1 is the contract this build implements. A replay-only retry is
/// version 2 in the CLI envelope, and it is the same contract on the wire.
fn require_contract(call: &CallContext) -> Result<(), RpcError> {
    match call
        .orchestration()
        .and_then(|envelope| envelope.contract_version)
    {
        Some(1 | 2) => Ok(()),
        _ => Err(migration_required()),
    }
}

/// What a previously seen request id means for this call.
enum StoredOutcome {
    Completed(Value),
    Failed(RpcError),
    Pending,
}

/// A stable hash of a mutation's params, for replay comparison.
///
/// Stock hashes the canonical params too: the same request id reused with
/// different input is `request_mismatch`, not a replay. Keys are sorted so the
/// hash does not depend on the JSON object's insertion order.
fn params_hash(params: &Map<String, Value>) -> String {
    fn canonical(value: &Value) -> String {
        match value {
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                let fields: Vec<String> = keys
                    .into_iter()
                    .map(|key| {
                        format!(
                            "{:?}:{}",
                            key,
                            map.get(key).map(canonical).unwrap_or_default()
                        )
                    })
                    .collect();
                format!("{{{}}}", fields.join(","))
            }
            Value::Array(items) => {
                let items: Vec<String> = items.iter().map(canonical).collect();
                format!("[{}]", items.join(","))
            }
            other => serde_json::to_string(other).unwrap_or_default(),
        }
    }
    // FNV-1a is spelled out here because the receipt is persisted: the hash
    // must stay identical across releases, which `DefaultHasher` does not
    // promise.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in canonical(&Value::Object(params.clone())).as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Read a stored receipt, checking that the method and params match.
fn lookup_request(
    context: &HandlerContext,
    request_id: &str,
    method: &str,
    params_hash: &str,
) -> Result<Option<StoredOutcome>, RpcError> {
    let store = open_store(context)?;
    let Some(row) = orca_store::orchestration::find_request(store.connection(), request_id)
        .map_err(store_error)?
    else {
        return Ok(None);
    };
    if row.method != method {
        return Err(request_mismatch(request_id));
    }
    if row
        .params_hash
        .as_deref()
        .is_some_and(|stored| stored != params_hash)
    {
        return Err(request_mismatch(request_id));
    }
    Ok(Some(match row.state.as_str() {
        "completed" => StoredOutcome::Completed(
            row.result
                .as_deref()
                .and_then(|text| serde_json::from_str(text).ok())
                .unwrap_or(Value::Null),
        ),
        "failed" => StoredOutcome::Failed(
            row.error
                .as_deref()
                .and_then(|text| serde_json::from_str::<RpcError>(text).ok())
                .unwrap_or_else(|| {
                    RpcError::new(codes::INTERNAL_ERROR, "the stored request failed")
                }),
        ),
        _ => StoredOutcome::Pending,
    }))
}

fn request_mismatch(request_id: &str) -> RpcError {
    RpcError::new(
        "request_mismatch",
        format!("Mutation request {request_id} was already used with different input."),
    )
}
fn record_outcome(
    context: &HandlerContext,
    request_id: &str,
    outcome: &Result<Value, RpcError>,
) -> Result<(), RpcError> {
    let store = open_store(context)?;
    let connection = store.connection();
    let now = crate::time::now_millis();
    match outcome {
        Ok(value) => {
            let result = serde_json::to_string(value).map_err(|error| {
                RpcError::new(
                    codes::INTERNAL_ERROR,
                    format!("could not store the request result: {error}"),
                )
            })?;
            let dispatch_id = value.get("dispatchId").and_then(Value::as_str).or_else(|| {
                value
                    .get("dispatch")
                    .and_then(|dispatch| dispatch.get("id"))
                    .and_then(Value::as_str)
            });
            orca_store::orchestration::finish_request(
                connection,
                request_id,
                Some(&result),
                None,
                dispatch_id,
                now,
            )
            .map_err(store_error)
        }
        Err(error) => {
            let text = serde_json::to_string(error).unwrap_or_default();
            orca_store::orchestration::finish_request(
                connection,
                request_id,
                None,
                Some(&text),
                None,
                now,
            )
            .map_err(store_error)
        }
    }
}

pub(crate) fn store_error(error: orca_store::rusqlite::Error) -> RpcError {
    RpcError::new(
        codes::INTERNAL_ERROR,
        format!("orchestration store error: {error}"),
    )
}

/// The Run a command should use, honouring `run` and the caller binding.
pub(crate) fn resolve_run(
    context: &HandlerContext,
    params: &Map<String, Value>,
) -> Result<orca_store::orchestration::RunRow, RpcError> {
    let store = open_store(context)?;
    let connection = store.connection();
    if let Some(id) = params::optional_str(params, "run")? {
        return orca_store::orchestration::find_run(connection, &id)
            .map_err(store_error)?
            .ok_or_else(|| {
                RpcError::new(
                    codes::INVALID_ARGUMENT,
                    format!("no Run {id:?}; run `orca orchestration run-list`"),
                )
            });
    }
    let caller = params::optional_str(params, "from")?.or_else(|| {
        params::optional_str(params, "callerTerminalHandle")
            .ok()
            .flatten()
    });
    orca_store::orchestration::current_run(connection, caller.as_deref())
        .map_err(store_error)?
        .ok_or_else(|| {
            RpcError::new(
                "no_current_run",
                "No Run is bound to this terminal. Create one with `orca orchestration run-create`.",
            )
        })
}

/// The Run an idempotency-friendly mutation may create implicitly.
pub(crate) fn ensure_run(
    context: &HandlerContext,
    params: &Map<String, Value>,
    objective: &str,
) -> Result<orca_store::orchestration::RunRow, RpcError> {
    match resolve_run(context, params) {
        Ok(run) => Ok(run),
        Err(error) if error.code == "no_current_run" => {
            let store = open_store(context)?;
            let now = crate::time::now_millis();
            let run = orca_store::orchestration::RunRow {
                id: crate::handlers::new_id(crate::ids::run_id())?,
                objective: objective.to_owned(),
                status: "active".to_owned(),
                bound_handle: params::optional_str(params, "from")?,
                current: true,
                created_at: now,
                updated_at: now,
            };
            orca_store::orchestration::insert_run(store.connection(), &run).map_err(store_error)?;
            Ok(run)
        }
        Err(error) => Err(error),
    }
}
