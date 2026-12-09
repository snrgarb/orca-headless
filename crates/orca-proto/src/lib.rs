//! Wire types and protocol constants for the orca-rs runtime.
//!
//! The stock Orca CLI 1.4.279 speaks newline-delimited JSON over a unix socket;
//! these types describe that wire contract. Nothing here does I/O beyond the
//! discovery file helpers in [`discovery`].

pub mod capabilities;
pub mod discovery;
pub mod envelope;
pub mod error;
pub mod status;

pub use capabilities::{capabilities, CAPABILITIES};
pub use discovery::{RuntimeFile, Transport, RUNTIME_FILE_NAME};
pub use envelope::{Meta, Request, Response};
pub use error::{codes, RpcError};
pub use status::StatusGetResult;

/// Protocol version advertised by this runtime (`status.get`).
pub const RUNTIME_PROTOCOL_VERSION: u32 = 3;
/// Oldest client protocol this runtime accepts (`status.get`).
pub const MIN_COMPATIBLE_RUNTIME_CLIENT_VERSION: u32 = 2;
/// Version string the CLI shows for the host application.
pub const APP_VERSION: &str = "1.4.279";
/// The field name of an out-of-band keepalive line.
pub const KEEPALIVE_FIELD: &str = "_keepalive";
