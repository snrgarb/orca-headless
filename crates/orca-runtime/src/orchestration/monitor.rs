//! Background escalation for workers that stop without reporting.
//!
//! Stock Orca notices a worker whose process ended (or went idle) without a
//! `worker_done`, fails the Dispatch, returns the Task to `ready`, and tells
//! the coordinator. The monitor does the same by reading the PTY daemon; it
//! never kills anything and never invents a worker report.
//!
//! The idle path needs a grace window so an agent that pauses to think is not
//! mistaken for one that gave up: an agent must be idle, with no `worker_done`
//! and no escalation, for [`IDLE_GRACE_MS`] before it is escalated.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use orca_ptyd::client::Client;
use orca_store::orchestration::{self, DispatchRow};
use orca_store::rusqlite::Connection;
use orca_store::Store;
use serde_json::json;

use super::hub::Hub;
use super::store_error;

fn open_store(data_dir: &std::path::Path) -> Result<Store, orca_proto::RpcError> {
    Store::open_in(data_dir).map_err(|error| {
        orca_proto::RpcError::new(
            orca_proto::codes::INTERNAL_ERROR,
            format!("could not open the runtime store: {error}"),
        )
    })
}

const TICK: Duration = Duration::from_secs(1);
/// How long an idle agent may sit without reporting before escalation.
const IDLE_GRACE_MS: i64 = 30_000;

/// Start the monitor. It lives as long as the runtime process.
pub fn spawn(data_dir: PathBuf, hub: Arc<Hub>) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(TICK).await;
            let _ = tick(&data_dir, &hub).await;
        }
    });
}

async fn tick(data_dir: &std::path::Path, hub: &Hub) -> Result<(), orca_proto::RpcError> {
    let active = {
        let store = open_store(data_dir)?;
        orchestration::active_dispatches(store.connection()).map_err(store_error)?
    };
    if active.is_empty() {
        return Ok(());
    }
    let Ok(daemon) = Client::connect(data_dir).await else {
        // No daemon means no PTY to inspect; hooks still settle workers.
        return Ok(());
    };
    let ptys = match daemon.list().await {
        Ok(ptys) => ptys,
        Err(_) => return Ok(()),
    };
    for dispatch in active {
        let store = open_store(data_dir)?;
        let connection = store.connection();
        let terminal = match dispatch.terminal_handle.as_deref() {
            Some(handle) => orca_store::terminals::find(connection, handle).map_err(store_error)?,
            None => None,
        };
        let mut reason = None;
        if let Some(terminal) = terminal.as_ref() {
            if let Some(pty_id) = terminal.pty_id.as_deref() {
                match ptys.iter().find(|pty| pty.pty_id == pty_id) {
                    Some(pty) if pty.exited => {
                        reason = Some("the worker exited without sending worker_done");
                    }
                    Some(_) => {}
                    None if terminal.status == "running" => {
                        reason = Some("the worker PTY disappeared without sending worker_done");
                    }
                    None => {}
                }
            }
        }
        if reason.is_none() {
            if let Some(handle) = dispatch.terminal_handle.as_deref() {
                if let Some(agent) =
                    orca_store::agents::find_by_terminal(connection, handle).map_err(store_error)?
                {
                    let idle = matches!(agent.status.as_str(), "idle" | "done" | "exited");
                    let settled =
                        orchestration::has_message_of_type(connection, &dispatch.id, "worker_done")
                            .map_err(store_error)?;
                    let already =
                        orchestration::has_message_of_type(connection, &dispatch.id, "escalation")
                            .map_err(store_error)?;
                    let aged =
                        crate::time::now_millis().saturating_sub(agent.updated_at) >= IDLE_GRACE_MS;
                    if idle && !settled && !already && aged {
                        reason = Some("the worker went idle without sending worker_done");
                    }
                }
            }
        }
        let Some(reason) = reason else { continue };
        let provenance = if reason.contains("idle") {
            "worker_idle"
        } else {
            "worker_exit"
        };
        if let Some(recipient) = escalate(connection, &dispatch, reason, provenance)? {
            hub.notify_new_mail();
            if let Some((pty_id, line)) = wake_target(hub, connection, &recipient) {
                let _ = daemon.write(&pty_id, line.as_bytes()).await;
            }
        }
    }
    Ok(())
}

/// Fail the Dispatch, return the Task to `ready`, and mail the coordinator.
/// Returns the recipient to wake, if any.
fn escalate(
    connection: &Connection,
    dispatch: &DispatchRow,
    reason: &str,
    provenance: &str,
) -> Result<Option<String>, orca_proto::RpcError> {
    let already = orchestration::has_message_of_type(connection, &dispatch.id, "escalation")
        .map_err(store_error)?;
    if already {
        return Ok(None);
    }
    let now = crate::time::now_millis();
    orchestration::set_dispatch_status(connection, &dispatch.id, "failed", None, Some(reason), now)
        .map_err(store_error)?;
    let result = json!({
        "provenance": provenance,
        "outcome": "failed",
        "dispatchId": dispatch.id,
        "taskId": dispatch.task_id,
        "reason": reason,
    })
    .to_string();
    orchestration::set_task_status(connection, &dispatch.task_id, "ready", Some(&result), now)
        .map_err(store_error)?;
    let recipient = dispatch.creator_handle.clone().or_else(|| {
        orchestration::find_run(connection, &dispatch.run_id)
            .ok()
            .flatten()
            .and_then(|run| run.bound_handle)
    });
    let payload = json!({
        "dispatchId": dispatch.id,
        "taskId": dispatch.task_id,
    })
    .to_string();
    orchestration::insert_message(
        connection,
        &orca_store::orchestration::MessageRow {
            id: crate::handlers::new_id(crate::ids::message_id())?,
            run_id: Some(dispatch.run_id.clone()),
            from_handle: "orca".to_owned(),
            to_handle: recipient.clone(),
            kind: "escalation".to_owned(),
            subject: Some(
                if provenance == "worker_idle" {
                    "Worker idle without reporting"
                } else {
                    "Worker exited without reporting"
                }
                .to_owned(),
            ),
            body: Some(reason.to_owned()),
            payload: Some(payload),
            priority: "high".to_owned(),
            thread_id: None,
            read: false,
            created_at: now,
        },
    )
    .map_err(store_error)?;
    Ok(recipient)
}

/// The one-line wake stock Orca writes, debounced per terminal.
///
/// Returns the PTY and payload so the caller can await the write without
/// holding the SQLite connection across a yield point.
fn wake_target(hub: &Hub, connection: &Connection, recipient: &str) -> Option<(String, String)> {
    // A worker terminal must not be woken mid-task; only a coordinator is.
    if orchestration::dispatch_for_terminal(connection, recipient)
        .ok()
        .flatten()
        .is_some()
    {
        return None;
    }
    if !hub.claim_wake(recipient) {
        return None;
    }
    let terminal = orca_store::terminals::find(connection, recipient)
        .ok()
        .flatten()?;
    let pty_id = terminal.pty_id?;
    let line = format!(
        "\nYou have 1 orchestration message. Run `orca orchestration check --terminal {recipient}`\n"
    );
    Some((pty_id, line))
}
