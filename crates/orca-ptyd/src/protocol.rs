//! The private runtime/daemon wire protocol.
//!
//! One JSON object per line over a unix socket. Requests are
//! `{"id": <u64>, "method": "<name>", "params": {...}}`; replies echo the id and
//! carry either `result` or `error`. The daemon also pushes unsolicited event
//! frames such as PTY output; those have no `id` and carry an `event` tag.
//!
//! PTY bytes are base64 (`data`) so frames stay one line of UTF-8 JSON. Output
//! events carry the byte `offset` of the chunk relative to the PTY's lifetime,
//! and snapshots carry the total `cursor`, so a client that reattaches can drop
//! chunks it already rendered.

use serde::{Deserialize, Serialize};

/// Error codes returned in `error.code`.
pub mod codes {
    /// The connection has not sent a valid `hello`.
    pub const UNAUTHORIZED: &str = "unauthorized";
    /// The request could not be parsed or its parameters are invalid.
    pub const BAD_REQUEST: &str = "bad_request";
    /// The requested method does not exist.
    pub const METHOD_NOT_FOUND: &str = "method_not_found";
    /// The requested PTY id is unknown.
    pub const NOT_FOUND: &str = "not_found";
    /// The PTY has exited and cannot accept writes or signals.
    pub const PTY_EXITED: &str = "pty_exited";
    /// The `hello` protocol version is not supported.
    pub const VERSION_MISMATCH: &str = "version_mismatch";
    /// The daemon failed internally.
    pub const INTERNAL: &str = "internal";
}

/// A request line.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestFrame {
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

/// A response line. Exactly one of `result` and `error` is set.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseFrame {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorBody>,
}

impl ResponseFrame {
    /// A successful response.
    pub fn ok(id: u64, result: serde_json::Value) -> Self {
        Self {
            id,
            result: Some(result),
            error: None,
        }
    }

    /// A failed response.
    pub fn err(id: u64, error: ErrorBody) -> Self {
        Self {
            id,
            result: None,
            error: Some(error),
        }
    }
}

/// The structured error payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
}

impl ErrorBody {
    /// Build an error with a code and a message.
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
        }
    }
}

/// A frame the daemon pushes without a request: PTY output or an exit notice.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum EventFrame {
    /// Bytes produced by the PTY, base64 in `data`.
    Output {
        pty_id: String,
        offset: u64,
        data: String,
    },
    /// The PTY's child process exited.
    Exit { pty_id: String, status: ExitStatus },
    /// Output continuity broke: some chunks were dropped before delivery.
    ///
    /// `skipped` is the number of output chunks lost when it is known (0 when
    /// the whole subscription was dropped), and `cursor` is the PTY byte offset
    /// the consumer should treat as the end of what it has rendered. A client
    /// that needs the missing bytes must take a fresh `snapshot`/`attach`.
    Gap {
        pty_id: String,
        skipped: u64,
        cursor: u64,
    },
}

impl EventFrame {
    /// The PTY the event belongs to.
    pub fn pty_id(&self) -> &str {
        match self {
            Self::Output { pty_id, .. } | Self::Exit { pty_id, .. } | Self::Gap { pty_id, .. } => {
                pty_id
            }
        }
    }
}

/// How a PTY's child process ended.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExitStatus {
    /// Exit code when the process exited normally.
    pub code: Option<i32>,
    /// Signal number when the process was terminated by a signal.
    pub signal: Option<i32>,
    /// True when the process exited with status 0.
    pub success: bool,
}

/// `hello` parameters.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloParams {
    /// The protocol version the client speaks.
    pub version: u32,
    /// The token from `orca-ptyd.token`.
    pub token: String,
}

/// `hello` result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloResult {
    /// The protocol version the daemon speaks.
    pub version: u32,
    /// The daemon's process id.
    pub pid: u32,
}

/// `create` parameters.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateParams {
    /// Program and arguments; `argv[0]` is resolved through `PATH`.
    pub argv: Vec<String>,
    /// Working directory, or the daemon's when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Extra environment variables overlaid on the daemon's environment.
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    /// Start from an empty environment instead of inheriting the daemon's.
    #[serde(default)]
    pub env_clear: bool,
    /// Initial terminal width.
    #[serde(default)]
    pub cols: u16,
    /// Initial terminal height.
    #[serde(default)]
    pub rows: u16,
    /// Scrollback capacity in bytes; the daemon default when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scrollback_bytes: Option<usize>,
}

impl CreateParams {
    /// A request to run `argv` with the default 80x24 geometry.
    pub fn new(argv: Vec<String>) -> Self {
        Self {
            argv,
            cwd: None,
            env: std::collections::BTreeMap::new(),
            env_clear: false,
            cols: 80,
            rows: 24,
            scrollback_bytes: None,
        }
    }
}

/// `create` result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateResult {
    /// The stable PTY id.
    pub pty_id: String,
    /// The child process id.
    pub pid: u32,
}

/// A PTY's current state, as returned by `list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PtyInfo {
    /// The stable PTY id.
    pub pty_id: String,
    /// The child process id.
    pub pid: u32,
    /// Current terminal width.
    pub cols: u16,
    /// Current terminal height.
    pub rows: u16,
    /// Whether the child has exited.
    pub exited: bool,
    /// The exit status once known.
    pub exit_status: Option<ExitStatus>,
}

/// `list` result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListResult {
    /// Every PTY the daemon knows, in creation order.
    pub ptys: Vec<PtyInfo>,
}

/// `snapshot` result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotResult {
    /// The PTY id.
    pub pty_id: String,
    /// The buffered scrollback, base64.
    pub data: String,
    /// Total bytes the PTY has produced; the end of this snapshot.
    pub cursor: u64,
    /// Whether the child has exited.
    pub exited: bool,
    /// The exit status once known.
    pub exit_status: Option<ExitStatus>,
}

/// `attach` result: the snapshot to render plus the stream that follows.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachResult {
    /// The PTY id.
    pub pty_id: String,
    /// The buffered scrollback, base64.
    pub snapshot: String,
    /// Where the snapshot ends in the PTY's byte stream.
    pub cursor: u64,
    /// Current terminal width.
    pub cols: u16,
    /// Current terminal height.
    pub rows: u16,
    /// Whether the child has exited.
    pub exited: bool,
    /// The exit status once known.
    pub exit_status: Option<ExitStatus>,
}

/// `write` parameters.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteParams {
    /// The PTY id.
    pub pty_id: String,
    /// Bytes to write, base64.
    pub data: String,
}

/// `resize` parameters.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResizeParams {
    /// The PTY id.
    pub pty_id: String,
    /// New width.
    pub cols: u16,
    /// New height.
    pub rows: u16,
}

/// `signal` parameters.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignalParams {
    /// The PTY id.
    pub pty_id: String,
    /// The signal number to send (for example 15 for SIGTERM).
    pub signal: i32,
}

/// `pty` parameters for methods that take only an id.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PtyParams {
    /// The PTY id.
    pub pty_id: String,
}

/// `attach`/`detach` parameters.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachParams {
    /// The PTY id.
    pub pty_id: String,
}

/// An empty acknowledgement result.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default)]
pub struct Ack {
    /// Always true.
    pub ok: bool,
}

impl Default for HelloParams {
    fn default() -> Self {
        Self {
            version: crate::PROTOCOL_VERSION,
            token: String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{EventFrame, ExitStatus, RequestFrame, ResponseFrame};

    #[test]
    fn request_frames_round_trip() {
        let line = r#"{"id":7,"method":"write","params":{"pty_id":"p-1","data":"aGk="}}"#;
        let frame: RequestFrame = serde_json::from_str(line).expect("parse request");
        assert_eq!(frame.id, 7);
        assert_eq!(frame.method, "write");
        assert_eq!(frame.params["pty_id"], "p-1");
    }

    #[test]
    fn events_round_trip() {
        let event = EventFrame::Output {
            pty_id: "p-1".into(),
            offset: 42,
            data: "aGk=".into(),
        };
        let line = serde_json::to_string(&event).expect("serialise event");
        assert!(line.contains("\"event\":\"output\""));
        let decoded: EventFrame = serde_json::from_str(&line).expect("parse event");
        assert_eq!(decoded, event);
    }

    #[test]
    fn gap_events_round_trip() {
        let event = EventFrame::Gap {
            pty_id: "p-1".into(),
            skipped: 3,
            cursor: 96,
        };
        let line = serde_json::to_string(&event).expect("serialise gap");
        assert!(line.contains("\"event\":\"gap\""));
        let decoded: EventFrame = serde_json::from_str(&line).expect("parse gap");
        assert_eq!(decoded, event);
    }

    #[test]
    fn exit_status_serialises_stably() {
        let status = ExitStatus {
            code: None,
            signal: Some(9),
            success: false,
        };
        let line = serde_json::to_string(&status).expect("serialise status");
        assert_eq!(line, r#"{"code":null,"signal":9,"success":false}"#);
    }

    #[test]
    fn responses_omit_the_unused_half() {
        let ok = ResponseFrame::ok(1, serde_json::json!({"ok": true}));
        assert!(!serde_json::to_string(&ok)
            .expect("serialise")
            .contains("error"));
        assert!(!serde_json::to_string(&ok)
            .expect("serialise")
            .contains("params"));
    }
}
