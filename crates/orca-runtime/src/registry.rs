//! The handler registry and the context handlers receive.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use orca_proto::RpcError;
use serde_json::Value;

use crate::handlers;

pub type HandlerFuture = Pin<Box<dyn Future<Output = Result<Value, RpcError>> + Send + 'static>>;
type HandlerFn = dyn Fn(Option<Value>) -> HandlerFuture + Send + Sync;

/// What a handler is allowed to know about the runtime it serves.
#[derive(Debug, Clone)]
pub struct HandlerContext {
    pub runtime_id: String,
    pub machine_name: String,
    pub app_version: String,
    pub capabilities: Vec<String>,
    /// The runtime's data folder; stateful families open the store from here.
    pub data_dir: std::path::PathBuf,
    /// Where `worktree.create` puts new checkouts.
    pub workspaces_dir: std::path::PathBuf,
    /// The loopback listener agent hooks report to.
    pub hooks: std::sync::Arc<crate::agent_hooks::AgentHooks>,
}

/// Method name → handler.
///
/// Each ticket registers its methods here; `status.get` is the only built-in in
/// OR-02.
#[derive(Clone, Default)]
pub struct Registry {
    handlers: HashMap<String, Arc<HandlerFn>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// The registry for a freshly started runtime: every method OR-02
    /// implements, plus the repo, worktree and terminal families.
    pub fn with_builtin(context: &HandlerContext) -> Self {
        let mut registry = Self::new();
        registry.register("status.get", handlers::status::handler(context.clone()));
        handlers::repo::register(&mut registry, context);
        handlers::worktree::register(&mut registry, context);
        handlers::terminal::register(&mut registry, context);
        handlers::agent::register(&mut registry, context);
        registry
    }

    pub fn register<F, Fut>(&mut self, method: impl Into<String>, handler: F)
    where
        F: Fn(Option<Value>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, RpcError>> + Send + 'static,
    {
        let handler: Arc<HandlerFn> = Arc::new(move |params| Box::pin(handler(params)));
        self.handlers.insert(method.into(), handler);
    }

    pub fn contains(&self, method: &str) -> bool {
        self.handlers.contains_key(method)
    }

    /// Call a method, or `None` when it is not implemented.
    pub fn call(&self, method: &str, params: Option<Value>) -> Option<HandlerFuture> {
        self.handlers.get(method).map(|handler| handler(params))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn context() -> HandlerContext {
        HandlerContext {
            runtime_id: "rt-test".into(),
            machine_name: "host".into(),
            app_version: "1.4.279".into(),
            capabilities: Vec::new(),
            data_dir: std::path::PathBuf::from("/tmp/orca-rs-test-data"),
            workspaces_dir: std::path::PathBuf::from("/tmp/orca-rs-test-data/workspaces"),
            hooks: crate::agent_hooks::AgentHooks::detached(),
        }
    }

    #[tokio::test]
    async fn builtin_status_handler_answers() -> anyhow::Result<()> {
        let registry = Registry::with_builtin(&context());
        assert!(registry.contains("status.get"));
        let future = registry
            .call("status.get", None)
            .expect("status.get is registered");
        let result = future
            .await
            .map_err(|error| anyhow::anyhow!("{}: {}", error.code, error.message))?;
        assert_eq!(result["runtimeId"], "rt-test");
        assert_eq!(result["graphStatus"], "ready");
        assert_eq!(result["capabilities"], json!([]));
        Ok(())
    }

    #[tokio::test]
    async fn unknown_methods_are_absent() {
        let registry = Registry::with_builtin(&context());
        assert!(registry.contains("repo.list"));
        assert!(registry.contains("worktree.list"));
        assert!(registry.contains("terminal.create"));
        // Split and focus are deliberately not implemented: a headless host has
        // no panes or focus to move, and pretending otherwise would hang the
        // CLI waiting for the user.
        assert!(!registry.contains("terminal.split"));
        assert!(!registry.contains("terminal.focus"));
        assert!(registry.call("terminal.focus", None).is_none());
    }
}
