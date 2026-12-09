//! The `terminalDaemon.*` methods.
//!
//! Orca's desktop daemon can be *severed*: still running, with its program
//! files (an AppImage) deleted underneath it, so a restart would lose terminals
//! but keeping it loses new ones. On Linux that condition is directly visible
//! as a `/proc/<pid>/exe` link ending in `" (deleted)"`, which is what these
//! handlers report rather than guessing.
//!
//! `restartSevered` ends every PTY, exactly like SIGTERM, through the daemon's
//! own `shutdown` request. Only the pid the caller was shown may be ended, so a
//! daemon that was already replaced is never killed by a stale request.

use orca_proto::{codes, RpcError};
use orca_ptyd::client::Client;
use serde_json::{json, Value};

use crate::handlers::{params, register_async};
use crate::registry::{HandlerContext, Registry};

pub fn register(registry: &mut Registry, context: &HandlerContext) {
    register_async(
        registry,
        "terminalDaemon.severedStatus",
        context,
        severed_status,
    );
    register_async(
        registry,
        "terminalDaemon.restartSevered",
        context,
        restart_severed,
    );
}

/// How `severedStatus` describes the daemon: attach without spawning one, since
/// a status command must not start a process.
enum DaemonState {
    Live { pid: u32, live: u64, severed: bool },
    Absent,
}

async fn daemon_state(context: &HandlerContext) -> Result<DaemonState, RpcError> {
    let Ok(client) = Client::connect(&context.data_dir).await else {
        return Ok(DaemonState::Absent);
    };
    let live = client
        .list()
        .await
        .map_err(|error| pty_unavailable(&error))?
        .into_iter()
        .filter(|pty| !pty.exited)
        .count() as u64;
    let pid = client.daemon_pid();
    Ok(DaemonState::Live {
        pid,
        live,
        severed: program_files_gone(pid),
    })
}

/// Whether the daemon's executable was deleted while it kept running.
fn program_files_gone(pid: u32) -> bool {
    match std::fs::read_link(format!("/proc/{pid}/exe")) {
        Ok(target) => target.to_string_lossy().ends_with(" (deleted)"),
        // A daemon that still answers but has no readable executable link is
        // not reported as severed: unknown is not the same as broken.
        Err(_) => false,
    }
}

fn pty_unavailable(error: &anyhow::Error) -> RpcError {
    RpcError::new(
        codes::INTERNAL_ERROR,
        format!("could not query the terminal daemon: {error}"),
    )
}

async fn severed_status(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    // The method takes no parameters; an absent or empty object is both fine.
    let _ = params::object(params)?;
    Ok(match daemon_state(&context).await? {
        DaemonState::Absent => json!({
            "severed": Value::Null,
            "daemon": {
                "verdict": "exited",
                "pid": Value::Null,
                "detail": "no terminal daemon is running; the next terminal starts one",
                "liveSessionCount": 0,
            }
        }),
        DaemonState::Live { pid, live, severed } => {
            let mut result = json!({
                "severed": Value::Null,
                "daemon": {
                    "verdict": "live",
                    "pid": pid,
                    "detail": "the terminal daemon answers and keeps terminals across runtime restarts",
                    "liveSessionCount": live,
                    "hasAttachedPty": live > 0,
                }
            });
            if severed {
                result["severed"] = json!({ "pid": pid, "liveSessionCount": live });
            }
            result
        }
    })
}

async fn restart_severed(
    context: HandlerContext,
    params: Option<Value>,
) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let requested = params::optional_u64(&params, "pid")?;
    let client = match Client::connect(&context.data_dir).await {
        Ok(client) => client,
        Err(_) => return Ok(json!({ "reason": "not-severed" })),
    };
    let pid = client.daemon_pid();
    // A request naming a different process is stale: that daemon is already
    // gone, and this one must not be ended for it.
    if requested.is_some_and(|requested| requested != u64::from(pid)) {
        return Ok(json!({ "reason": "replaced" }));
    }
    if !program_files_gone(pid) {
        return Ok(json!({ "reason": "not-severed" }));
    }
    let killed = client
        .list()
        .await
        .map_err(|error| pty_unavailable(&error))?
        .into_iter()
        .filter(|pty| !pty.exited)
        .count() as u64;
    // A connection that closes without acknowledging still means the daemon
    // accepted the shutdown, so the answer is the same either way.
    let _ = client.shutdown().await;
    Ok(json!({ "status": "restarted", "killedCount": killed }))
}
