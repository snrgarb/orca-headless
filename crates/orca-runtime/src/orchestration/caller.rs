//! Caller and idempotency-request introspection.

use orca_proto::RpcError;
use serde_json::{json, Map, Value};

use crate::handlers::{open_store, params};
use crate::registry::HandlerContext;

use super::store_error;

/// `orchestration.requestShow`: did this mutation already take effect?
pub async fn request_show(
    context: HandlerContext,
    params: Map<String, Value>,
) -> Result<Value, RpcError> {
    let request_id = params::required_str(&params, "request")?;
    let store = open_store(&context)?;
    let row = orca_store::orchestration::find_request(store.connection(), &request_id)
        .map_err(store_error)?;
    let Some(row) = row else {
        return Ok(json!({
            "requestId": request_id,
            "state": "unknown",
            "interpretation": "No record of this orchestration request.",
            "request": { "id": request_id, "state": "unknown" },
        }));
    };
    let interpretation = match row.state.as_str() {
        "completed" => "The request completed; the stored result is final.",
        "failed" => "The request failed; a retry with the same id returns the same failure.",
        _ => "The request is still being applied.",
    };
    Ok(json!({
        "requestId": row.request_id,
        "state": row.state,
        "method": row.method,
        "dispatchId": row.dispatch_id,
        "interpretation": interpretation,
        "request": {
            "id": row.request_id,
            "state": row.state,
            "method": row.method,
            "dispatchId": row.dispatch_id,
        },
    }))
}

/// Only reachable from inside an Orca agent in the stock CLI; this runtime has
/// no agent-session caller identity outside a terminal, so it says so.
pub async fn caller_show(
    _context: HandlerContext,
    _params: Map<String, Value>,
) -> Result<Value, RpcError> {
    Ok(json!({
        "caller": { "handle": Value::Null, "kind": "terminal" },
        "taskId": Value::Null,
        "dispatchId": Value::Null,
    }))
}

/// Where an address lives. Peer locations are out of scope (D5).
pub async fn party_location(
    _context: HandlerContext,
    params: Map<String, Value>,
) -> Result<Value, RpcError> {
    let address = params::optional_str(&params, "address")?.unwrap_or_default();
    Ok(json!({
        "address": address,
        "location": { "kind": "local", "available": false },
    }))
}
