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
//! default**; when it fails, the plain spawn is used instead. OR-10 wires the
//! unit.
//!
//! # Security
//!
//! The socket lives in the data directory (0700) with mode 0600, and every
//! connection must send the token from `orca-ptyd.token` (0600) in `hello`.
//! The token is compared in constant time, so another local user cannot attach
//! or write to a session. Request frames are size-capped before and after
//! `hello` (see [`MAX_FRAME_BEFORE_AUTH`] and [`MAX_FRAME_AFTER_AUTH`]) so an
//! unauthenticated peer cannot make the daemon buffer an unbounded line.
//!
//! # One daemon per data directory
//!
//! The daemon takes an exclusive `flock` on `orca-ptyd.lock` before it reads or
//! creates the token or replaces a stale socket, and holds it until it exits. A
//! second daemon on the same data directory therefore exits with "already
//! running" instead of racing the first one for the socket.

pub mod client;
pub mod codec;
pub mod daemon;
pub mod frame;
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

/// Largest request frame the daemon reads before `hello` has authenticated the
/// connection. A client has no reason to send anything bigger, so an
/// unauthenticated peer cannot make the daemon buffer an unbounded line.
pub const MAX_FRAME_BEFORE_AUTH: usize = 64 * 1024;

/// Largest request frame the daemon reads after authentication. `write` frames
/// carry base64 PTY input, so this bounds one write to about 3 MiB.
pub const MAX_FRAME_AFTER_AUTH: usize = 4 * 1024 * 1024;

/// Largest frame the client accepts from the daemon: a `snapshot`/`attach`
/// reply holding the largest allowed scrollback, base64-expanded, plus the JSON
/// envelope. The daemon's own frames therefore need a bigger cap than requests.
pub const MAX_DAEMON_FRAME_BYTES: usize = MAX_SCROLLBACK_BYTES / 3 * 4 + 64 * 1024;

/// How many output or response frames a connection may queue before it is
/// considered too slow to keep up and its subscriptions are dropped.
pub const CLIENT_OUT_QUEUE: usize = 256;

/// Socket file name inside the data directory.
pub const SOCKET_FILE: &str = "orca-ptyd.sock";

/// Token file name inside the data directory.
pub const TOKEN_FILE: &str = "orca-ptyd.token";

/// Daemon log file name inside the data directory.
pub const LOG_FILE: &str = "orca-ptyd.log";

/// Lock file name inside the data directory. The daemon that holds an exclusive
/// `flock` on it is the only one allowed to touch the socket and token file.
pub const LOCK_FILE: &str = "orca-ptyd.lock";

/// The path of the daemon socket for `data_dir`.
pub fn socket_path(data_dir: &std::path::Path) -> std::path::PathBuf {
    data_dir.join(SOCKET_FILE)
}

/// The path of the daemon token file for `data_dir`.
pub fn token_path(data_dir: &std::path::Path) -> std::path::PathBuf {
    data_dir.join(TOKEN_FILE)
}

/// The path of the daemon lock file for `data_dir`.
pub fn lock_path(data_dir: &std::path::Path) -> std::path::PathBuf {
    data_dir.join(LOCK_FILE)
}

/// The crate version.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
