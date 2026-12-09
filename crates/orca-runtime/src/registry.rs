//! The handler registry and the context handlers receive.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use orca_proto::RpcError;
use serde_json::Value;

use crate::handlers;

pub type HandlerFuture = Pin<Box<dyn Future<Output = Result<Value, RpcError>> + Send + 'static>>;
type HandlerFn = dyn Fn(CallContext, Option<Value>) -> HandlerFuture + Send + Sync;

/// Which transport a request arrived on.
///
/// A method registered [`Visibility::LocalOnly`] is reachable only from the
/// unix socket, whose caller proved it holds the runtime's local `authToken`.
/// A paired device over the WebSocket transport never is: the pairing admin
/// methods (`pairing.createOffer`, the `orcaRs.devices.*` RPCs) change who may
/// connect, so a device that already connected must not be able to call them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    UnixSocket,
    WebSocket,
}

/// Who is calling: the transport, and for a WebSocket session the device the
/// E2EE credential resolved to.
#[derive(Debug, Clone)]
pub struct CallContext {
    pub transport: Transport,
    /// `Some(device_id)` once a WebSocket session completed `e2ee_auth`.
    pub device_id: Option<String>,
    /// The orchestration contract fields carried beside the RPC envelope.
    pub orchestration: Option<OrchestrationEnvelope>,
}

/// The extra top-level fields every orchestration call may carry (matrix §1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrchestrationEnvelope {
    pub contract_version: Option<i64>,
    pub request_id: Option<String>,
    pub invocation_id: Option<String>,
    pub replay_only: bool,
}

impl OrchestrationEnvelope {
    /// Read the contract fields out of a request's flattened extra map.
    pub fn from_extra(extra: &serde_json::Map<String, Value>) -> Option<Self> {
        let has_any = extra.contains_key("orchestrationContractVersion")
            || extra.contains_key("orchestrationRequestId")
            || extra.contains_key("compatibilityInvocationId");
        if !has_any {
            return None;
        }
        Some(Self {
            contract_version: extra
                .get("orchestrationContractVersion")
                .and_then(Value::as_i64),
            request_id: extra
                .get("orchestrationRequestId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
            invocation_id: extra
                .get("compatibilityInvocationId")
                .and_then(Value::as_str)
                .map(str::to_owned),
            replay_only: extra
                .get("orchestrationReplayOnly")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }

    pub fn request_id(&self) -> Option<&str> {
        self.request_id.as_deref()
    }
}

impl CallContext {
    /// The local unix-socket caller (the CLI holding the `authToken`).
    pub fn local() -> Self {
        Self {
            transport: Transport::UnixSocket,
            device_id: None,
            orchestration: None,
        }
    }

    /// An authenticated WebSocket device.
    pub fn remote(device_id: impl Into<String>) -> Self {
        Self {
            transport: Transport::WebSocket,
            device_id: Some(device_id.into()),
            orchestration: None,
        }
    }

    /// Attach the orchestration contract fields carried by this request.
    pub fn with_orchestration(mut self, envelope: Option<OrchestrationEnvelope>) -> Self {
        self.orchestration = envelope;
        self
    }

    pub fn is_local(&self) -> bool {
        self.transport == Transport::UnixSocket
    }

    pub fn orchestration(&self) -> Option<&OrchestrationEnvelope> {
        self.orchestration.as_ref()
    }
}

/// Whether a method is reachable from a paired device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visibility {
    /// Reachable from either transport.
    Any,
    /// Reachable only from the local unix socket.
    LocalOnly,
}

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
    /// Signalling for `check --wait` and coordinator wake-ups.
    pub orchestration: std::sync::Arc<crate::orchestration::Hub>,
    /// Launch the PTY daemon in its own systemd scope (packaged unit only).
    pub ptyd_systemd_scope: bool,
}

/// Method name → handler.
///
/// Each ticket registers its methods here; `status.get` is the only built-in in
/// OR-02.
#[derive(Clone, Default)]
pub struct Registry {
    handlers: std::collections::HashMap<String, Arc<HandlerFn>>,
    local_only: HashSet<String>,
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
        handlers::pairing::register(&mut registry, context);
        handlers::agent::register(&mut registry, context);
        crate::orchestration::register(&mut registry, context);
        registry
    }

    /// Register a method whose handler ignores the caller. Existing families
    /// use this; `Visibility::Any` is implied.
    pub fn register<F, Fut>(&mut self, method: impl Into<String>, handler: F)
    where
        F: Fn(Option<Value>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, RpcError>> + Send + 'static,
    {
        let handler: Arc<HandlerFn> =
            Arc::new(move |_context: CallContext, params| Box::pin(handler(params)));
        self.handlers.insert(method.into(), handler);
    }

    /// Register a method that needs to know who is calling.
    pub fn register_scoped<F, Fut>(
        &mut self,
        method: impl Into<String>,
        visibility: Visibility,
        handler: F,
    ) where
        F: Fn(CallContext, Option<Value>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, RpcError>> + Send + 'static,
    {
        let method = method.into();
        if visibility == Visibility::LocalOnly {
            self.local_only.insert(method.clone());
        }
        let handler: Arc<HandlerFn> =
            Arc::new(move |context: CallContext, params| Box::pin(handler(context, params)));
        self.handlers.insert(method, handler);
    }

    pub fn contains(&self, method: &str) -> bool {
        self.handlers.contains_key(method)
    }

    /// Call a method as the local unix-socket caller, or `None` when it is not
    /// implemented.
    pub fn call(&self, method: &str, params: Option<Value>) -> Option<HandlerFuture> {
        self.call_from(&CallContext::local(), method, params)
    }

    /// Call a method for a specific caller, hiding local-only methods from a
    /// paired device.
    ///
    /// A hidden method answers exactly like an unimplemented one, so a device
    /// cannot even learn that the pairing admin surface exists.
    pub fn call_from(
        &self,
        context: &CallContext,
        method: &str,
        params: Option<Value>,
    ) -> Option<HandlerFuture> {
        if context.transport == Transport::WebSocket && self.local_only.contains(method) {
            return None;
        }
        self.handlers
            .get(method)
            .map(|handler| handler(context.clone(), params))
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
            orchestration: std::sync::Arc::new(crate::orchestration::Hub::new()),
            ptyd_systemd_scope: false,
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

    #[tokio::test]
    async fn local_only_methods_are_invisible_to_a_paired_device() {
        let mut registry = Registry::new();
        registry.register_scoped(
            "probe",
            Visibility::LocalOnly,
            |context, _params| async move { Ok(json!({"local": context.is_local()})) },
        );

        let local = registry
            .call_from(&CallContext::local(), "probe", None)
            .expect("the local caller reaches it")
            .await
            .expect("no error");
        assert_eq!(local["local"], true);

        assert!(
            registry
                .call_from(&CallContext::remote("dev-1"), "probe", None)
                .is_none(),
            "a paired device must not learn that a local-only method exists"
        );
    }

    #[tokio::test]
    async fn scoped_handlers_see_the_calling_device() {
        let mut registry = Registry::new();
        registry.register_scoped("who", Visibility::Any, |context, _params| async move {
            Ok(json!({"deviceId": context.device_id}))
        });
        let result = registry
            .call_from(&CallContext::remote("dev-7"), "who", None)
            .expect("registered")
            .await
            .expect("no error");
        assert_eq!(result["deviceId"], "dev-7");
    }
}
