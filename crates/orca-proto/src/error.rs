//! Structured runtime errors.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Error codes the runtime emits, matching the capability matrix.
pub mod codes {
    /// The frame was not valid JSON, or a required field was missing.
    pub const BAD_REQUEST: &str = "bad_request";
    /// The auth token was missing or wrong.
    pub const UNAUTHORIZED: &str = "unauthorized";
    /// No handler is registered for the method.
    pub const METHOD_NOT_FOUND: &str = "method_not_found";
    /// A selector named nothing the runtime stores.
    pub const SELECTOR_NOT_FOUND: &str = "selector_not_found";
    /// A request field was missing or not acceptable.
    pub const INVALID_ARGUMENT: &str = "invalid_argument";
    /// The request frame exceeded the configured size cap.
    pub const REQUEST_TOO_LARGE: &str = "request_too_large";
    /// A handler failed unexpectedly.
    pub const INTERNAL_ERROR: &str = "internal_error";
}

/// An error body inside a failed reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
}
