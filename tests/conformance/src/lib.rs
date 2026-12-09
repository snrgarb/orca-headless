//! Conformance harness for the orca-rs runtime.
//!
//! The harness drives the **stock** Orca CLI (1.4.279) against a runtime under
//! test, and compares the requests the CLI sends with the golden fixtures in
//! `fixtures/`.
//!
//! Two runtimes are supported:
//!
//! * [`StubRuntime`] — an in-process NDJSON unix-socket server that answers from
//!   the committed fixtures. This is what OR-01 tests run against.
//! * A real runtime binary, spawned through [`Harness::spawn_runtime`]. OR-02 and
//!   later point that at `orca-rs serve`.
//!
//! Every CLI child process is started from an **empty environment** so that the
//! `ORCA_*` variables of the calling shell can never route it at the live
//! `~/.config/orca` runtime.

pub mod cases;
pub mod cli;
pub mod fixtures;
pub mod harness;
pub mod normalise;
pub mod runtime_file;
pub mod stub;

pub use cases::{Case, CaseSource, PHASE1_METHODS};
pub use cli::CliPaths;
pub use harness::Harness;
pub use normalise::Normaliser;
pub use runtime_file::RuntimeFile;
pub use stub::{ResponseBody, Script, StubRuntime};
