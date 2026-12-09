//! `status.get`: the CLI's capability and health probe.

use std::sync::Arc;

use orca_proto::{codes, RpcError, StatusGetResult};
use serde_json::Value;

use crate::registry::{HandlerContext, HandlerFuture};

/// Build the `status.get` handler for a runtime.
pub fn handler(context: HandlerContext) -> impl Fn(Option<Value>) -> HandlerFuture + Send + Sync {
    let context = Arc::new(context);
    move |_params| {
        let context = Arc::clone(&context);
        Box::pin(async move {
            let result = StatusGetResult::new(
                context.runtime_id.clone(),
                context.machine_name.clone(),
                context.capabilities.clone(),
                context.app_version.clone(),
            );
            serde_json::to_value(result).map_err(|error| {
                RpcError::new(
                    codes::INTERNAL_ERROR,
                    format!("could not serialise status.get: {error}"),
                )
            })
        })
    }
}
