//! Request and reply envelopes.
//!
//! Every reply — success, error or keepalive — is one JSON object on one line.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// A parsed request frame.
///
/// Validation of the required fields happens in the runtime in a fixed order
/// (see the capability matrix, §3); this type is what the runtime hands to a
/// handler once a frame is known to be well formed.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    pub id: String,
    #[serde(default)]
    pub auth_token: Option<String>,
    pub method: String,
    /// Omitted, never `null`, for methods that take no parameters.
    #[serde(default)]
    pub params: Option<Value>,
    /// Contract fields (`orchestrationContractVersion`, …) are carried through
    /// untouched; OR-02 ignores them.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A reply frame. `_meta.runtimeId` is present on every reply, errors included.
#[derive(Debug, Clone, Serialize)]
pub struct Response {
    pub id: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<super::RpcError>,
    #[serde(rename = "_meta")]
    pub meta: Meta,
}

/// The `_meta` object attached to every reply.
#[derive(Debug, Clone, Serialize)]
pub struct Meta {
    #[serde(rename = "runtimeId")]
    pub runtime_id: String,
}

impl Response {
    /// A successful reply carrying `result`.
    pub fn success(id: impl Into<String>, result: Value, runtime_id: &str) -> Self {
        Self {
            id: id.into(),
            ok: true,
            result: Some(result),
            error: None,
            meta: Meta {
                runtime_id: runtime_id.to_owned(),
            },
        }
    }

    /// A failed reply carrying a structured error.
    pub fn failure(id: impl Into<String>, error: super::RpcError, runtime_id: &str) -> Self {
        Self {
            id: id.into(),
            ok: false,
            result: None,
            error: Some(error),
            meta: Meta {
                runtime_id: runtime_id.to_owned(),
            },
        }
    }

    /// Serialise to one NDJSON line, without the trailing newline.
    ///
    /// A `Response` is always serialisable; the fallback keeps the server from
    /// panicking if it ever were not.
    pub fn to_line(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| {
            r#"{"id":"unknown","ok":false,"error":{"code":"internal_error","message":"reply serialisation failed"},"_meta":{"runtimeId":"unknown"}}"#
                .to_owned()
        })
    }
}

/// An out-of-band keepalive line, sent while a slow handler runs.
pub fn keepalive_frame() -> Value {
    let mut object = Map::new();
    object.insert(super::KEEPALIVE_FIELD.to_owned(), Value::Bool(true));
    Value::Object(object)
}
