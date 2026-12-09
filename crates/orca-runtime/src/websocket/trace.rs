//! The opt-in wire trace (`[logging] wire_trace` / `ORCA_RS_WIRE_TRACE=1`).
//!
//! One line per event at `info`, so `journalctl --user -u orca-rs -f` shows the
//! trace without changing the configured level. Every line carries a connection
//! id and a `key=value` payload, which makes a capture easy to read and grep.
//!
//! The trace is a *metadata* log on purpose. It records the method, the request
//! id and the params **key names**, but never a value, token, ticket, key,
//! nonce, plaintext result or terminal byte. `tests.rs` pins that with known
//! secret strings.

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use orca_proto::RpcError;
use serde_json::Value;

use self::super::source::{classify, SourceClass};

/// Connection ids are process-local and only used to correlate trace lines.
static NEXT_CONNECTION_ID: AtomicU64 = AtomicU64::new(1);

/// Per-connection trace state.
pub(crate) struct WireTrace {
    enabled: bool,
    id: u64,
    peer: IpAddr,
    class: SourceClass,
    accepted: Instant,
    /// Set by the first close line, so a session that closes in a helper and
    /// then unwinds to `session_end` reports one close, not two.
    closed: AtomicBool,
    text_in: AtomicU64,
    binary_in: AtomicU64,
    text_out: AtomicU64,
    binary_out: AtomicU64,
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
    subscriptions: AtomicUsize,
}

impl WireTrace {
    /// A trace for one accepted connection. `enabled` is the effective switch
    /// (config file or `ORCA_RS_WIRE_TRACE`).
    pub(crate) fn new(enabled: bool, peer: IpAddr) -> Self {
        Self {
            enabled,
            id: NEXT_CONNECTION_ID.fetch_add(1, Ordering::Relaxed),
            peer,
            class: classify(peer),
            accepted: Instant::now(),
            closed: AtomicBool::new(false),
            text_in: AtomicU64::new(0),
            binary_in: AtomicU64::new(0),
            text_out: AtomicU64::new(0),
            binary_out: AtomicU64::new(0),
            bytes_in: AtomicU64::new(0),
            bytes_out: AtomicU64::new(0),
            subscriptions: AtomicUsize::new(0),
        }
    }

    fn line(&self, body: &str) {
        if !self.enabled {
            return;
        }
        tracing::info!(target: "orca_rs::wire", "conn={} {body}", self.id);
    }

    fn elapsed_ms(&self) -> u128 {
        self.accepted.elapsed().as_millis()
    }

    /// The accepted socket, its source class and its peer address.
    pub(crate) fn accept(&self) {
        self.line(&format!(
            "event=accept peer={} class={}",
            self.peer,
            self.class.as_str()
        ));
    }

    /// The connection was dropped before the handshake (policy, cap, budget).
    pub(crate) fn refused(&self, reason: &str) {
        self.line(&format!("event=refused reason=\"{reason}\""));
    }

    /// One handshake stage with its outcome.
    pub(crate) fn stage(&self, stage: &str, outcome: &str) {
        self.line(&format!("event=stage stage={stage} outcome={outcome}"));
    }

    /// A handshake stage that failed, with the fixed reason string.
    pub(crate) fn stage_reason(&self, stage: &str, outcome: &str, reason: &str) {
        self.line(&format!(
            "event=stage stage={stage} outcome={outcome} reason=\"{reason}\""
        ));
    }

    /// The `e2ee_hello` type, version, transport and byte size. Key material and
    /// the nonce are never read from `hello`.
    pub(crate) fn hello(&self, hello: &Value, bytes: usize) {
        if !self.enabled {
            return;
        }
        let version = hello.get("v").and_then(Value::as_u64).unwrap_or(0);
        let transport = hello
            .get("context")
            .and_then(|context| context.get("transport"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let framing = hello
            .get("capabilities")
            .and_then(|capabilities| capabilities.get("framing"))
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_u64)
                    .map(|value| value.to_string())
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .unwrap_or_default();
        let kinds = hello
            .get("capabilities")
            .and_then(|capabilities| capabilities.get("payloadKinds"))
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .unwrap_or_default();
        self.line(&format!(
            "event=hello msg=e2ee_hello v={version} framing={framing} payload_kinds={kinds} transport={transport} bytes={bytes}"
        ));
    }

    /// One handshake/E2EE message by type and byte size only.
    pub(crate) fn e2ee(&self, msg: &str, bytes: usize) {
        self.line(&format!("event=e2ee msg={msg} bytes={bytes}"));
    }

    /// An inbound WebSocket frame, and its contribution to the counters.
    pub(crate) fn frame_in(&self, kind: &str, bytes: usize) {
        if !self.enabled {
            return;
        }
        match kind {
            "text" => {
                self.text_in.fetch_add(1, Ordering::Relaxed);
            }
            "binary" => {
                self.binary_in.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
        self.bytes_in.fetch_add(bytes as u64, Ordering::Relaxed);
        self.line(&format!("event=frame dir=in kind={kind} bytes={bytes}"));
    }

    /// A frame that arrived but could not be decrypted. It was already counted
    /// by [`WireTrace::frame_in`]; this line only records the outcome.
    pub(crate) fn frame_note(&self, kind: &str, bytes: usize) {
        self.line(&format!("event=frame dir=in kind={kind} bytes={bytes}"));
    }

    /// An outbound WebSocket frame, and its contribution to the counters.
    pub(crate) fn frame_out(&self, kind: &str, bytes: usize) {
        if !self.enabled {
            return;
        }
        match kind {
            "text" => {
                self.text_out.fetch_add(1, Ordering::Relaxed);
            }
            "binary" => {
                self.binary_out.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
        self.bytes_out.fetch_add(bytes as u64, Ordering::Relaxed);
        self.line(&format!("event=frame dir=out kind={kind} bytes={bytes}"));
    }

    /// A decrypted request: method, request id and params key names only.
    pub(crate) fn request(&self, id: &str, method: &str, params: Option<&Value>) {
        if !self.enabled {
            return;
        }
        self.line(&format!(
            "event=request id={} method={} params={}",
            quote_value(id),
            method,
            param_keys(params)
        ));
    }

    /// A reply: ok, or the error code. Never the result values.
    pub(crate) fn response(
        &self,
        id: &str,
        method: &str,
        result: &Result<Value, RpcError>,
        elapsed_ms: u128,
    ) {
        if !self.enabled {
            return;
        }
        match result {
            Ok(_) => self.line(&format!(
                "event=response id={} method={} ok=true ms={elapsed_ms}",
                quote_value(id),
                method
            )),
            Err(error) => self.line(&format!(
                "event=response id={} method={} ok=false code={} ms={elapsed_ms}",
                quote_value(id),
                method,
                error.code
            )),
        }
    }

    /// A request the runtime does not implement, called out so a capture shows
    /// exactly what a client asked for.
    pub(crate) fn unsupported(&self, id: &str, method: &str) {
        self.line(&format!(
            "event=unsupported id={} method={}",
            quote_value(id),
            method
        ));
    }

    /// A frame that did not parse as a request.
    pub(crate) fn rejected_frame(&self, id: &str, code: &str) {
        self.line(&format!(
            "event=request_rejected id={} code={code}",
            quote_value(id)
        ));
    }

    /// A subscription opened or closed by request.
    pub(crate) fn subscription(&self, state: &str, method: &str, id: &str) {
        if !self.enabled {
            return;
        }
        if state == "opened" {
            self.subscriptions.fetch_add(1, Ordering::Relaxed);
        } else {
            let open = self.subscriptions.load(Ordering::Relaxed);
            self.subscriptions
                .store(open.saturating_sub(1), Ordering::Relaxed);
        }
        self.line(&format!(
            "event=subscription state={state} method={} id={}",
            method,
            quote_value(id)
        ));
    }

    /// The close frame, once, with the side that sent it.
    pub(crate) fn close(&self, side: &str, code: u16, reason: &str) {
        if !self.enabled || self.closed.swap(true, Ordering::Relaxed) {
            return;
        }
        self.line(&format!(
            "event=close side={side} code={code} reason=\"{}\" elapsed_ms={}",
            escape(reason),
            self.elapsed_ms()
        ));
    }

    /// The end of the session: counters, any subscriptions still open, and
    /// whether it ended on a stream error rather than a close frame.
    pub(crate) fn session_end(&self, stream_error: bool) {
        if !self.enabled {
            return;
        }
        let open = self.subscriptions.load(Ordering::Relaxed);
        if open > 0 {
            self.line(&format!(
                "event=subscription state=closed reason=connection-end count={open}"
            ));
        }
        if !self.closed.load(Ordering::Relaxed) {
            let reason = if stream_error {
                "stream error before a close frame"
            } else {
                "the peer went away without a close frame"
            };
            self.line(&format!(
                "event=close side=none code=1006 reason=\"{reason}\" elapsed_ms={}",
                self.elapsed_ms()
            ));
        }
        self.line(&format!(
            "event=session_end elapsed_ms={} text_in={} binary_in={} text_out={} binary_out={} bytes_in={} bytes_out={}",
            self.elapsed_ms(),
            self.text_in.load(Ordering::Relaxed),
            self.binary_in.load(Ordering::Relaxed),
            self.text_out.load(Ordering::Relaxed),
            self.binary_out.load(Ordering::Relaxed),
            self.bytes_in.load(Ordering::Relaxed),
            self.bytes_out.load(Ordering::Relaxed)
        ));
    }
}

/// Params are reduced to their key names (sorted for a stable line). A value is
/// never formatted: not for an object, not for an array, not for a scalar.
fn param_keys(params: Option<&Value>) -> String {
    match params {
        None | Some(Value::Null) => "none".to_owned(),
        Some(Value::Object(map)) => {
            let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
            keys.sort_unstable();
            format!("[{}]", keys.join(","))
        }
        Some(Value::Array(items)) => format!("[array:{}]", items.len()),
        Some(other) => format!("[{}]", json_kind(other)),
    }
}

fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// A request id is client-controlled and must not be able to break the line.
fn quote_value(value: &str) -> String {
    if value.bytes().all(|byte| {
        byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b':' | b'/' | b'+' | b'=')
    }) {
        value.to_owned()
    } else {
        format!("\"{}\"", escape(value))
    }
}

fn escape(value: &str) -> String {
    value
        .chars()
        .map(|character| match character {
            '\n' => ' ',
            '\r' => ' ',
            '\t' => ' ',
            '"' => '\'',
            other => other,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn params_reduce_to_sorted_key_names_only() {
        let params = json!({
            "text": "a value that must not appear",
            "terminal": {"handle": "another value"},
            "enter": true,
        });
        let keys = param_keys(Some(&params));
        assert_eq!(keys, "[enter,terminal,text]");
        assert!(!keys.contains("value"));
    }

    #[test]
    fn scalar_and_array_params_keep_only_their_kind() {
        assert_eq!(param_keys(None), "none");
        assert_eq!(param_keys(Some(&Value::Null)), "none");
        assert_eq!(param_keys(Some(&json!("secret"))), "[string]");
        assert_eq!(param_keys(Some(&json!([1, 2, 3]))), "[array:3]");
    }

    #[test]
    fn ids_stay_on_one_line() {
        assert_eq!(quote_value("plain-id"), "plain-id");
        assert_eq!(quote_value("with space\nnewline"), "\"with space newline\"");
    }
}
