//! The orca-rs runtime: a tokio server the stock Orca CLI can talk to.
//!
//! OR-02 provides the transport, authentication, discovery, handler registry and
//! the `status.get` handshake. Method families live in `handlers/` and are added
//! ticket by ticket.

pub mod agent_hooks;
pub mod agent_launch;
pub mod auth;
pub mod config;
pub mod frame;
pub mod handlers;
pub mod host;
pub mod ids;
pub mod logging;
pub mod orchestration;
pub mod pairing;
pub mod registry;
pub mod runtime;
pub mod server;
pub mod shutdown;
pub mod time;
pub mod websocket;

pub use config::Config;
pub use runtime::serve;
pub use server::{RuntimeInfo, Server, ServerConfig};
