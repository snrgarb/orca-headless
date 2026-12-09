//! The orca-rs PTY daemon (`orca-ptyd`) and its client library.
//!
//! `orca-ptyd` is a separate, long-lived process that owns PTYs for the
//! orca-rs runtime. The runtime talks to it over a private unix socket using
//! newline-delimited JSON ([`protocol`]); PTY bytes travel base64-encoded
//! ([`codec`]). The daemon outlives the runtime, so agent sessions survive a
//! runtime restart or crash.
//!
//! The runtime uses [`client::connect_or_spawn`], which attaches to a live
//! daemon when one answers `hello` and otherwise launches a fully detached one.
//!
//! # Lifetime
//!
//! A daemon started by the client runs in its own session (`setsid`) with its
//! standard streams redirected to a log file, so it is not a child that dies
//! with the runtime. For deployments where systemd's `KillMode` would tear
//! down the runtime's cgroup, [`ConnectOptions::systemd_scope`] launches it
//! through `systemd-run --user --scope` instead. That launch path is **off by
//! default** and is not exercised by the test suite; OR-10 wires the unit.
//!
//! # Security
//!
//! The socket lives in the data directory (0700) with mode 0600, and every
//! connection must send the token from `orca-ptyd.token` (0600) in `hello`.
//! The token is compared in constant time, so another local user cannot attach
//! or write to a session.

pub mod client;
pub mod codec;
pub mod daemon;
pub mod protocol;
pub mod pty;
pub mod ring;
pub mod spawn;

pub use client::{Client, ConnectOptions, PtyOutput};
pub use daemon::DaemonConfig;
pub use protocol::{
    AttachResult, CreateParams, CreateResult, ExitStatus, HelloResult, ListResult, PtyInfo,
    SnapshotResult,
};
pub use pty::PtySpec;

/// The private runtime/daemon protocol version reported by `hello`.
pub const PROTOCOL_VERSION: u32 = 1;

/// Default scrollback retained per PTY.
pub const DEFAULT_SCROLLBACK_BYTES: usize = 1024 * 1024;

/// Largest scrollback a client may ask for.
pub const MAX_SCROLLBACK_BYTES: usize = 16 * 1024 * 1024;

/// Socket file name inside the data directory.
pub const SOCKET_FILE: &str = "orca-ptyd.sock";

/// Token file name inside the data directory.
pub const TOKEN_FILE: &str = "orca-ptyd.token";

/// Daemon log file name inside the data directory.
pub const LOG_FILE: &str = "orca-ptyd.log";

/// The path of the daemon socket for `data_dir`.
pub fn socket_path(data_dir: &std::path::Path) -> std::path::PathBuf {
    data_dir.join(SOCKET_FILE)
}

/// The path of the daemon token file for `data_dir`.
pub fn token_path(data_dir: &std::path::Path) -> std::path::PathBuf {
    data_dir.join(TOKEN_FILE)
}

/// The crate version.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
