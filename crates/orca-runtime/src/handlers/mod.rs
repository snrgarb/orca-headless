//! Method families. Each ticket adds a module and registers its methods in
//! [`crate::registry::Registry::with_builtin`].

use std::future::Future;

use orca_proto::{codes, RpcError};
use serde_json::Value;

use crate::registry::{HandlerContext, Registry};

pub mod agent;
pub mod git;
pub mod pairing;
pub mod params;
pub mod repo;
pub mod selectors;
pub mod status;
pub mod terminal;
pub mod terminal_daemon;
pub mod worktree;

/// Register an async method that receives a clone of the handler context.
pub(crate) fn register_async<F, Fut>(
    registry: &mut Registry,
    method: &'static str,
    context: &HandlerContext,
    handler: F,
) where
    F: Fn(HandlerContext, Option<Value>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Value, RpcError>> + Send + 'static,
{
    let context = context.clone();
    registry.register(method, move |params| handler(context.clone(), params));
}

/// Open the SQLite store for one request.
pub(crate) fn open_store(context: &HandlerContext) -> Result<orca_store::Store, RpcError> {
    orca_store::Store::open_in(&context.data_dir).map_err(|error| {
        RpcError::new(
            codes::INTERNAL_ERROR,
            format!("could not open the runtime store: {error}"),
        )
    })
}

/// Turn an id-generation failure into the runtime's internal error.
pub(crate) fn new_id(id: anyhow::Result<String>) -> Result<String, RpcError> {
    id.map_err(|error| {
        RpcError::new(
            codes::INTERNAL_ERROR,
            format!("could not generate an id: {error}"),
        )
    })
}
