//! Request-frame validation, in the order the capability matrix §3 documents.
//!
//! Parsing stops at the first problem: invalid JSON, then a missing/empty `id`,
//! then a missing/empty `method`. The auth-token checks (rows 4 and 5) happen in
//! the server because they decide whether the connection is closed.

use orca_proto::{codes, RpcError};
use serde_json::Value;

pub const INVALID_JSON: &str = "Invalid JSON request";
pub const MISSING_ID: &str = "Missing request id";
pub const MISSING_METHOD: &str = "Missing RPC method";
pub const MISSING_TOKEN: &str = "Missing auth token";
pub const INVALID_TOKEN: &str = "Invalid auth token";
pub const REQUEST_TOO_LARGE: &str = "Request exceeds the 1 MiB limit";
pub const INTERNAL_FAILURE: &str = "The runtime failed to handle the request";

/// The id used when the frame did not carry a usable one.
pub const UNKNOWN_ID: &str = "unknown";

/// A well-formed request.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidRequest {
    pub id: String,
    pub method: String,
    pub params: Option<Value>,
    pub auth_token: Option<String>,
    /// Top-level fields that are not part of the base envelope, such as
    /// `orchestrationContractVersion` and `orchestrationRequestId`.
    pub extra: serde_json::Map<String, Value>,
}

/// The outcome of parsing one line.
#[derive(Debug, Clone, PartialEq)]
pub enum ParsedFrame {
    Request(ValidRequest),
    /// Reply with this error. The connection stays open (matrix §3 rows 1–3).
    Reject {
        id: String,
        error: RpcError,
    },
}

/// Parse one NDJSON request line.
pub fn parse_frame(raw: &[u8]) -> ParsedFrame {
    let Ok(value) = serde_json::from_slice::<Value>(raw) else {
        return reject(UNKNOWN_ID, codes::BAD_REQUEST, INVALID_JSON);
    };

    let Some(id) = value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
    else {
        return reject(UNKNOWN_ID, codes::BAD_REQUEST, MISSING_ID);
    };

    let Some(method) = value
        .get("method")
        .and_then(Value::as_str)
        .filter(|method| !method.is_empty())
        .map(str::to_owned)
    else {
        return reject(&id, codes::BAD_REQUEST, MISSING_METHOD);
    };

    let extra = match &value {
        Value::Object(map) => map
            .iter()
            .filter(|(key, _)| !matches!(key.as_str(), "id" | "method" | "params" | "authToken"))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        _ => serde_json::Map::new(),
    };

    ParsedFrame::Request(ValidRequest {
        id,
        method,
        params: value
            .get("params")
            .filter(|params| !params.is_null())
            .cloned(),
        auth_token: value
            .get("authToken")
            .and_then(Value::as_str)
            .map(str::to_owned),
        extra,
    })
}

fn reject(id: &str, code: &str, message: &str) -> ParsedFrame {
    ParsedFrame::Reject {
        id: id.to_owned(),
        error: RpcError::new(code, message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rejected(raw: &[u8]) -> (String, RpcError) {
        match parse_frame(raw) {
            ParsedFrame::Reject { id, error } => (id, error),
            ParsedFrame::Request(request) => panic!("expected a rejection, got {request:?}"),
        }
    }

    #[test]
    fn invalid_json_is_a_bad_request_with_unknown_id() {
        let (id, error) = rejected(b"not json at all");
        assert_eq!(id, "unknown");
        assert_eq!(error.code, "bad_request");
        assert_eq!(error.message, "Invalid JSON request");
    }

    #[test]
    fn missing_and_empty_ids_are_rejected() {
        for raw in [
            json!({"method": "status.get"}),
            json!({"id": "", "method": "status.get"}),
        ] {
            let (id, error) = rejected(raw.to_string().as_bytes());
            assert_eq!(id, "unknown");
            assert_eq!(error.code, "bad_request");
            assert_eq!(error.message, "Missing request id");
        }
    }

    #[test]
    fn missing_and_empty_methods_are_rejected() {
        for raw in [json!({"id": "r1"}), json!({"id": "r1", "method": ""})] {
            let (id, error) = rejected(raw.to_string().as_bytes());
            assert_eq!(id, "r1");
            assert_eq!(error.code, "bad_request");
            assert_eq!(error.message, "Missing RPC method");
        }
    }

    #[test]
    fn a_valid_frame_keeps_its_fields() {
        let frame = json!({
            "id": "r1",
            "authToken": "tok",
            "method": "status.get",
            "orchestrationContractVersion": 1,
        });
        let ParsedFrame::Request(request) = parse_frame(frame.to_string().as_bytes()) else {
            panic!("expected a request");
        };
        assert_eq!(request.id, "r1");
        assert_eq!(request.method, "status.get");
        assert_eq!(request.auth_token.as_deref(), Some("tok"));
        assert_eq!(request.params, None);
    }

    #[test]
    fn null_params_are_treated_as_absent() {
        let frame = json!({"id": "r1", "authToken": "tok", "method": "m", "params": null});
        let ParsedFrame::Request(request) = parse_frame(frame.to_string().as_bytes()) else {
            panic!("expected a request");
        };
        assert_eq!(request.params, None);
    }

    #[test]
    fn non_utf8_bytes_are_invalid_json() {
        let (id, error) = rejected(&[0xff, 0xfe, b'{']);
        assert_eq!(id, "unknown");
        assert_eq!(error.code, "bad_request");
    }
}
