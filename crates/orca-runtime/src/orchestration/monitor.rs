//! Background escalation for workers that stop without reporting.
//!
//! Stock Orca distinguishes three cases for a worker that is not talking:
//! finished (the process ended), needs-input (an unanswered question) and
//! background-wait (an idle agent that is still alive). Only a proven process
//! exit fails the Dispatch; an idle agent is mailed about and left running, its
//! Dispatch open and its Task still dispatched. The monitor never kills
//! anything and never invents a worker report.

use std::time::Duration;

use orca_ptyd::client::Client;
use orca_store::orchestration::{self, DispatchRow};
use orca_store::rusqlite::Connection;
use orca_store::Store;
use serde_json::json;

use crate::registry::HandlerContext;

use super::store_error;
use super::wake;

const TICK: Duration = Duration::from_secs(1);
/// How long an agent may sit at rest before the coordinator is told, stock's
/// 1.5s `VSe` debounce after a turn ends.
const IDLE_GRACE_MS: i64 = 1_500;

/// Start the monitor. It lives as long as the runtime process.
///
/// It runs on its own thread because a rusqlite `Connection` is not `Send`: the
/// thread opens the store once and keeps it, instead of reopening (and running
/// migrations on) the database every second.
pub fn spawn(context: HandlerContext) {
    let _ = std::thread::Builder::new()
        .name("orca-orchestration-monitor".into())
        .spawn(move || run(context));
}

fn run(context: HandlerContext) {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    let mut store: Option<Store> = None;
    loop {
        std::thread::sleep(TICK);
        if store.is_none() {
            store = Store::open_in(&context.data_dir).ok();
        }
        let Some(store) = store.as_ref() else {
            continue;
        };
        let _ = runtime.block_on(tick(&context, store));
    }
}

/// Why a worker stopped talking, in stock's terms.
#[derive(Clone, Copy)]
enum StopReason {
    /// The agent ended its turn and is still running.
    Finished,
    /// The process is proven gone.
    Exited,
}

impl StopReason {
    fn key(self) -> &'static str {
        match self {
            StopReason::Finished => "finished",
            StopReason::Exited => "exited",
        }
    }

    fn subject(self) -> &'static str {
        match self {
            StopReason::Finished => "Worker stopped without reporting",
            StopReason::Exited => "Worker exited without reporting",
        }
    }
}

async fn tick(context: &HandlerContext, store: &Store) -> Result<(), orca_proto::RpcError> {
    let (active, due) = {
        let connection = store.connection();
        (
            orchestration::active_dispatches(connection).map_err(store_error)?,
            orchestration::due_auto_releases(connection, crate::time::now_millis())
                .map_err(store_error)?,
        )
    };

    // A settled, unkept worker's terminal closes through the same release path
    // the CLI uses, once its persisted deadline has passed.
    let delay_ms = context.orchestration.auto_release().as_millis() as i64;
    for dispatch_id in due {
        let mut params = serde_json::Map::new();
        params.insert(
            "dispatch".to_owned(),
            serde_json::Value::String(dispatch_id),
        );
        let _ = super::workers::release(context.clone(), params).await;
    }

    // Nothing is running: do not even talk to the PTY daemon.
    if active.is_empty() {
        return Ok(());
    }
    let Ok(daemon) = Client::connect(&context.data_dir).await else {
        // No daemon means no PTY to inspect; hooks still settle workers.
        return Ok(());
    };
    let ptys = match daemon.list().await {
        Ok(ptys) => ptys,
        Err(_) => return Ok(()),
    };

    let mut wakes = Vec::new();
    {
        let connection = store.connection();
        for dispatch in active {
            // A hook may have settled it since the list was read.
            let Some(dispatch) =
                orchestration::find_dispatch(connection, &dispatch.id).map_err(store_error)?
            else {
                continue;
            };
            if !is_active(&dispatch.status) {
                continue;
            }
            let Some(reason) = inspect(connection, &dispatch, &ptys)? else {
                continue;
            };
            if let Some(recipient) = act(connection, &dispatch, reason, delay_ms)? {
                if let Some(wake) = wake_target(context, connection, &recipient) {
                    wakes.push(wake);
                }
            }
        }
    }

    for (pty_id, line) in wakes {
        let payload = wake::agent_prompt_payload(&line);
        let _ = daemon.write(&pty_id, &payload).await;
    }
    Ok(())
}

fn is_active(status: &str) -> bool {
    matches!(status, "starting" | "running" | "dispatched")
}

/// Inspect one Dispatch without writing anything.
fn inspect(
    connection: &Connection,
    dispatch: &DispatchRow,
    ptys: &[orca_ptyd::PtyInfo],
) -> Result<Option<StopReason>, orca_proto::RpcError> {
    // A proven exit is the only case that settles the Dispatch.
    if let Some(terminal) = dispatch
        .terminal_handle
        .as_deref()
        .map(|handle| orca_store::terminals::find(connection, handle))
        .transpose()
        .map_err(store_error)?
        .flatten()
    {
        if let Some(pty_id) = terminal.pty_id.as_deref() {
            match ptys.iter().find(|pty| pty.pty_id == pty_id) {
                Some(pty) if pty.exited => return Ok(Some(StopReason::Exited)),
                Some(_) => {}
                None if terminal.status == "running" => return Ok(Some(StopReason::Exited)),
                None => {}
            }
        }
    }

    let Some(handle) = dispatch.terminal_handle.as_deref() else {
        return Ok(None);
    };
    let Some(agent) =
        orca_store::agents::find_by_terminal(connection, handle).map_err(store_error)?
    else {
        return Ok(None);
    };
    if !matches!(agent.status.as_str(), "idle" | "done") {
        return Ok(None);
    }
    // Stock waits about 1.5s after a turn ends before it reports a finish, so
    // an agent that is only briefly quiet is not mailed about.
    if crate::time::now_millis().saturating_sub(agent.updated_at) < IDLE_GRACE_MS {
        return Ok(None);
    }
    let settled = orchestration::has_message_of_type(connection, &dispatch.id, "worker_done")
        .map_err(store_error)?;
    let already = orchestration::has_message_of_type(connection, &dispatch.id, "escalation")
        .map_err(store_error)?;
    // An agent waiting on its own unanswered question is not abandoned.
    let waiting = orchestration::has_pending_question(connection, handle).map_err(store_error)?;
    if settled || already || waiting {
        return Ok(None);
    }
    Ok(Some(StopReason::Finished))
}

/// The mail stock's `cys` writes for a stop reason.
fn escalation_body(dispatch: &DispatchRow, reason: StopReason) -> String {
    let handle = dispatch
        .terminal_handle
        .as_deref()
        .or(dispatch.assignee_handle.as_deref())
        .unwrap_or("<unknown>");
    let headline = match reason {
        StopReason::Finished => format!(
            "Worker {handle} ended its turn without sending worker_done for task {}.",
            dispatch.task_id
        ),
        StopReason::Exited => format!(
            "Worker {handle} exited (process ended) without sending worker_done for task {}.",
            dispatch.task_id
        ),
    };
    let mut lines = vec![headline];
    if matches!(reason, StopReason::Finished) {
        lines.push(
            "If it is idle on purpose, leave it: its later idle turns are not reported until \
             you write to it."
                .to_owned(),
        );
    }
    lines.push(format!(
        "Full output: orchestration worker-read --dispatch {}",
        dispatch.id
    ));
    lines.join("\n")
}

/// Apply a stop reason. A proven exit settles the Dispatch and frees the Task;
/// an idle agent is only mailed about. Returns the recipient to wake.
fn act(
    connection: &Connection,
    dispatch: &DispatchRow,
    reason: StopReason,
    auto_release_ms: i64,
) -> Result<Option<String>, orca_proto::RpcError> {
    // Dedupe only the idle ("finished") escalation: a worker that idled once
    // must not be mailed about every tick. A proven exit is a new fact with no
    // turn, and always settles the Dispatch even after an earlier escalation.
    let already = orchestration::has_message_of_type(connection, &dispatch.id, "escalation")
        .map_err(store_error)?;
    if already && matches!(reason, StopReason::Finished) {
        return Ok(None);
    }
    let now = crate::time::now_millis();
    let body = escalation_body(dispatch, reason);
    if matches!(reason, StopReason::Exited) {
        orchestration::set_dispatch_status(
            connection,
            &dispatch.id,
            "failed",
            None,
            Some(&body),
            now,
        )
        .map_err(store_error)?;
        let result = json!({
            "provenance": "worker_exit",
            "outcome": "failed",
            "dispatchId": dispatch.id,
            "taskId": dispatch.task_id,
            "reason": reason.key(),
        })
        .to_string();
        orchestration::set_task_status(connection, &dispatch.task_id, "ready", Some(&result), now)
            .map_err(store_error)?;
        if !dispatch.keep_open {
            orchestration::set_dispatch_auto_release_at(
                connection,
                &dispatch.id,
                Some(now.saturating_add(auto_release_ms)),
                now,
            )
            .map_err(store_error)?;
        }
    }

    let recipient = dispatch.creator_handle.clone().or_else(|| {
        orchestration::find_run(connection, &dispatch.run_id)
            .ok()
            .flatten()
            .and_then(|run| run.bound_handle)
    });
    let payload = json!({
        "taskId": dispatch.task_id,
        "dispatchId": dispatch.id,
        "handle": dispatch.terminal_handle,
        "stopReason": reason.key(),
    })
    .to_string();
    orchestration::insert_message(
        connection,
        &orca_store::orchestration::MessageRow {
            id: crate::handlers::new_id(crate::ids::message_id())?,
            run_id: Some(dispatch.run_id.clone()),
            // Stock sends the stop report from the worker it is about.
            from_handle: dispatch
                .terminal_handle
                .clone()
                .or_else(|| dispatch.assignee_handle.clone())
                .unwrap_or_else(|| "orca".to_owned()),
            to_handle: recipient.clone(),
            kind: "escalation".to_owned(),
            subject: Some(reason.subject().to_owned()),
            body: Some(body),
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

/// The PTY and line stock Orca writes, debounced per terminal.
///
/// Only an agent terminal is woken: the line contains a backtick command, so
/// typing it into a plain shell would execute it.
fn wake_target(
    context: &HandlerContext,
    connection: &Connection,
    recipient: &str,
) -> Option<(String, String)> {
    // A worker terminal must not be woken mid-task; only a coordinator is.
    if orchestration::dispatch_for_terminal(connection, recipient)
        .ok()
        .flatten()
        .is_some()
    {
        return None;
    }
    match orca_store::agents::find_by_terminal(connection, recipient) {
        Ok(Some(agent)) if agent.status != "exited" => {}
        _ => return None,
    }
    if !context.orchestration.claim_wake(recipient) {
        return None;
    }
    let terminal = orca_store::terminals::find(connection, recipient)
        .ok()
        .flatten()?;
    let pty_id = terminal.pty_id?;
    let line = wake::wake_line(1, None, Some(recipient), &[]);
    Some((pty_id, line))
}
