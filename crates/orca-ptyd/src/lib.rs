//! The orca-rs PTY daemon library.
//!
//! Skeleton only: OR-03 adds the daemon protocol, the client and the PTY
//! management. This crate exists now so the workspace layout and the binary
//! name are settled.

/// The crate version, the only thing the skeleton daemon reports.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
