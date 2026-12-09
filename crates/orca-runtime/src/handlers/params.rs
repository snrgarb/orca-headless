//! Small helpers for reading RPC parameters without panicking.
//!
//! Every accessor turns a missing or mistyped field into an `invalid_argument`
//! error with the field name, so a malformed request never reaches a handler's
//! logic.

use orca_proto::{codes, RpcError};
use serde_json::{Map, Value};

/// Present `params` as an object. Methods with no parameters may omit it.
pub fn object(params: Option<Value>) -> Result<Map<String, Value>, RpcError> {
    match params {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(map)) => Ok(map),
        Some(_) => Err(invalid("params", "expected a JSON object")),
    }
}

/// A required non-empty string field.
pub fn required_str(map: &Map<String, Value>, key: &str) -> Result<String, RpcError> {
    match map.get(key) {
        Some(Value::String(value)) if !value.is_empty() => Ok(value.clone()),
        Some(Value::String(_)) => Err(invalid(key, "must not be empty")),
        Some(_) => Err(invalid(key, "must be a string")),
        None => Err(invalid(key, "is required")),
    }
}

/// An optional string field. `null` counts as absent.
pub fn optional_str(map: &Map<String, Value>, key: &str) -> Result<Option<String>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if value.is_empty() => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(invalid(key, "must be a string")),
    }
}

/// A field where an explicit `null` means "clear it", and an absent field means
/// "leave it alone".
pub fn nullable_str(
    map: &Map<String, Value>,
    key: &str,
) -> Result<Option<Option<String>>, RpcError> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(value)) if value.is_empty() => Ok(Some(None)),
        Some(Value::String(value)) => Ok(Some(Some(value.clone()))),
        Some(_) => Err(invalid(key, "must be a string or null")),
    }
}

/// A boolean field with a default.
pub fn bool_or(map: &Map<String, Value>, key: &str, default: bool) -> Result<bool, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(invalid(key, "must be a boolean")),
    }
}

/// A required boolean field.
pub fn required_bool(map: &Map<String, Value>, key: &str) -> Result<bool, RpcError> {
    match map.get(key) {
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(invalid(key, "must be a boolean")),
        None => Err(invalid(key, "is required")),
    }
}

/// An optional positive integer field.
pub fn optional_u64(map: &Map<String, Value>, key: &str) -> Result<Option<u64>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(value)) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| invalid(key, "must be a non-negative integer")),
        Some(_) => Err(invalid(key, "must be a non-negative integer")),
    }
}

/// A nested object field, for `repo.update`'s `updates`.
pub fn optional_object(
    map: &Map<String, Value>,
    key: &str,
) -> Result<Map<String, Value>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(inner)) => Ok(inner.clone()),
        Some(_) => Err(invalid(key, "must be an object")),
    }
}

/// The `invalid_argument` error for a bad field.
pub fn invalid(key: &str, problem: &str) -> RpcError {
    RpcError::new(
        codes::INVALID_ARGUMENT,
        format!("Parameter {key:?} {problem}"),
    )
}
