//! Mail: `check`, `send`, `reply`, `inbox`, `ask` and `approvalAnswer`.
//!
//! The store is the queue. A direct send targets one terminal or Dispatch; a
//! `@group` send fans out to the workers of the Run. `worker_done` is not just
//! another message: it settles the Dispatch and its Task, so a coordinator's
//! `check` and `dispatchShow` agree with the report.

use std::time::Duration;

use orca_proto::{codes, RpcError};
use orca_store::orchestration::{self, DispatchRow, MessageRow, RunRow};
use serde_json::{json, Map, Value};
use subtle::ConstantTimeEq;

use crate::handlers::{new_id, open_store, params, terminal};
use crate::registry::HandlerContext;
use crate::time;

use super::wake;
use super::{resolve_run, store_error};

/// The timeout a `check --wait` uses when the CLI does not pick one.
const DEFAULT_WAIT: Duration = Duration::from_secs(30);
/// The longest a single `check --wait` may hold the request open.
const MAX_WAIT: Duration = Duration::from_secs(300);

fn caller(params: &Map<String, Value>) -> Result<Option<String>, RpcError> {
    if let Some(from) = params::optional_str(params, "from")? {
        return Ok(Some(from));
    }
    params::optional_str(params, "callerTerminalHandle")
}

fn message_json(message: &MessageRow) -> Value {
    json!({
        "id": message.id,
        "run_id": message.run_id,
        "from_handle": message.from_handle,
        "to_handle": message.to_handle,
        "type": message.kind,
        "subject": message.subject,
        "body": message.body,
        "payload": message.payload,
        "priority": message.priority,
        "thread_id": message.thread_id,
        "read": if message.read { 1 } else { 0 },
        "created_at": message.created_at,
    })
}

fn payload_text(params: &Map<String, Value>) -> Option<String> {
    match params.get("payload") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.is_empty() => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(other) => Some(other.to_string()),
    }
}

struct NewMessage<'a> {
    run_id: Option<&'a str>,
    from: &'a str,
    to: Option<&'a str>,
    kind: &'a str,
    subject: Option<&'a str>,
    body: Option<&'a str>,
    payload: Option<&'a str>,
    priority: &'a str,
    thread_id: Option<&'a str>,
}

fn insert_message(
    connection: &orca_store::rusqlite::Connection,
    message: NewMessage<'_>,
) -> Result<MessageRow, RpcError> {
    let row = MessageRow {
        id: new_id(crate::ids::message_id())?,
        run_id: message.run_id.map(str::to_owned),
        from_handle: message.from.to_owned(),
        to_handle: message.to.map(str::to_owned),
        kind: message.kind.to_owned(),
        subject: message.subject.map(str::to_owned),
        body: message.body.map(str::to_owned),
        payload: message.payload.map(str::to_owned),
        priority: message.priority.to_owned(),
        thread_id: message.thread_id.map(str::to_owned),
        read: false,
        created_at: time::now_millis(),
    };
    orchestration::insert_message(connection, &row).map_err(store_error)?;
    Ok(row)
}

// ---------------------------------------------------------------------------
// send
// ---------------------------------------------------------------------------

pub async fn send(context: HandlerContext, params: Map<String, Value>) -> Result<Value, RpcError> {
    let from = caller(&params)?.ok_or_else(|| {
        params::invalid(
            "from",
            "is required: pass the calling terminal handle (`--from`)",
        )
    })?;
    let kind = params::optional_str(&params, "type")?
        .filter(|kind| !kind.is_empty())
        .unwrap_or_else(|| "status".to_owned());
    let to = params::optional_str(&params, "to")?;
    let subject = params::optional_str(&params, "subject")?;
    let body = params::optional_str(&params, "body")?;
    let payload = payload_text(&params);
    let priority =
        params::optional_str(&params, "priority")?.unwrap_or_else(|| "normal".to_owned());
    let explicit_run = params::optional_str(&params, "run")?;
    let thread_id = params::optional_str(&params, "threadId")?;
    let sender_pane = params::optional_str(&params, "senderPaneKey")?;

    if kind == "worker_done" {
        return settle_worker_done(
            &context,
            WorkerReport {
                from: &from,
                sender_pane: sender_pane.as_deref(),
                to: to.as_deref(),
                subject: subject.as_deref(),
                body: body.as_deref(),
                payload: payload.as_deref(),
                priority: &priority,
                thread_id: thread_id.as_deref(),
                explicit_run: explicit_run.as_deref(),
            },
        )
        .await;
    }

    let run = resolve_send_run(&context, &from, to.as_deref(), explicit_run.as_deref())?;
    if let Some(target) = to.as_deref().filter(|to| to.starts_with('@')) {
        return send_group(
            &context,
            &GroupMessage {
                from: &from,
                run: &run,
                group: target,
                kind: &kind,
                subject: subject.as_deref(),
                body: body.as_deref(),
                payload: payload.as_deref(),
                priority: &priority,
                thread_id: thread_id.as_deref(),
            },
        )
        .await;
    }

    let dispatch = match to.as_deref() {
        Some(to) if to.starts_with("dispatch:") => {
            let id = &to["dispatch:".len()..];
            let row = lookup_dispatch(&context, id)?.ok_or_else(|| {
                RpcError::new(
                    "dispatch_not_found",
                    format!("Dispatch {id} was not found."),
                )
            })?;
            if !dispatch_is_active(&row.status) {
                // Stock refuses rather than accepting mail nobody will read.
                return Err(RpcError::new(
                    "dispatch_inactive",
                    format!(
                        "Dispatch {id} is {}; its worker will never read that mailbox. \
                         Send to run:{} instead, or start a new Dispatch for follow-up work.",
                        row.status, row.run_id
                    ),
                ));
            }
            Some(row)
        }
        Some(to) if to.starts_with("run:") => None,
        Some(to) => dispatch_for_terminal(&context, to)?,
        None => dispatch_for_terminal(&context, &from)?,
    };

    let recipient = match to.as_deref() {
        Some(to) if to.starts_with("dispatch:") => dispatch.as_ref().and_then(|row| {
            row.assignee_handle
                .clone()
                .or_else(|| row.terminal_handle.clone())
        }),
        Some(to) if to.starts_with("run:") => None,
        Some(to) => Some(to.to_owned()),
        None => dispatch
            .as_ref()
            .and_then(|row| row.creator_handle.clone())
            .or_else(|| run.as_ref().and_then(|run| run.bound_handle.clone())),
    };
    let run_id = dispatch
        .as_ref()
        .map(|row| row.run_id.clone())
        .or_else(|| run.as_ref().map(|run| run.id.clone()));
    send_direct(
        &context,
        Outgoing {
            from: &from,
            recipient: recipient.as_deref(),
            run_id: run_id.as_deref(),
            kind: &kind,
            subject: subject.as_deref(),
            body: body.as_deref(),
            payload: payload.as_deref(),
            priority: &priority,
            thread_id: thread_id.as_deref(),
        },
    )
    .await
}

/// A Dispatch whose worker can still read its mailbox.
fn dispatch_is_active(status: &str) -> bool {
    matches!(status, "starting" | "running" | "dispatched")
}

/// One direct (non-group) message, after its target has been resolved.
struct Outgoing<'a> {
    from: &'a str,
    recipient: Option<&'a str>,
    run_id: Option<&'a str>,
    kind: &'a str,
    subject: Option<&'a str>,
    body: Option<&'a str>,
    payload: Option<&'a str>,
    priority: &'a str,
    thread_id: Option<&'a str>,
}

async fn send_direct(context: &HandlerContext, message: Outgoing<'_>) -> Result<Value, RpcError> {
    let row = {
        let store = open_store(context)?;
        let connection = store.connection();
        let row = insert_message(
            connection,
            NewMessage {
                run_id: message.run_id,
                from: message.from,
                to: message.recipient,
                kind: message.kind,
                subject: message.subject,
                body: message.body,
                payload: message.payload,
                priority: message.priority,
                thread_id: message.thread_id,
            },
        )?;
        if let Some(recipient) = message.recipient {
            let delivery = new_id(crate::ids::delivery_id())?;
            orchestration::insert_delivery(
                connection,
                &delivery,
                &row.id,
                message.run_id,
                Some(recipient),
                time::now_millis(),
            )
            .map_err(store_error)?;
        }
        row
    };

    wake::signal_new_mail(context);
    if let Some(recipient) = message.recipient {
        let _ = wake::deliver_wake(context, recipient, 1).await;
    }
    Ok(json!({
        "message": { "id": row.id, "run_id": row.run_id, "from_handle": row.from_handle },
        "warnings": [],
    }))
}

/// The Run a send belongs to: an explicit `run`, the sender's Dispatch, the
/// recipient's Dispatch, or the Run currently bound to the sender.
fn resolve_send_run(
    context: &HandlerContext,
    from: &str,
    to: Option<&str>,
    explicit_run: Option<&str>,
) -> Result<Option<RunRow>, RpcError> {
    let store = open_store(context)?;
    let connection = store.connection();
    if let Some(id) = explicit_run {
        return orchestration::find_run(connection, id)
            .map_err(store_error)?
            .map(Some)
            .ok_or_else(|| {
                RpcError::new(
                    codes::INVALID_ARGUMENT,
                    format!("no Run {id:?}; run `orca orchestration run-list`"),
                )
            });
    }
    if let Some(dispatch) =
        orchestration::dispatch_for_terminal(connection, from).map_err(store_error)?
    {
        return orchestration::find_run(connection, &dispatch.run_id).map_err(store_error);
    }
    if let Some(to) = to {
        if let Some(dispatch) =
            orchestration::dispatch_for_terminal(connection, to).map_err(store_error)?
        {
            return orchestration::find_run(connection, &dispatch.run_id).map_err(store_error);
        }
    }
    orchestration::current_run(connection, Some(from)).map_err(store_error)
}

fn lookup_dispatch(context: &HandlerContext, id: &str) -> Result<Option<DispatchRow>, RpcError> {
    let store = open_store(context)?;
    orchestration::find_dispatch(store.connection(), id).map_err(store_error)
}

fn dispatch_for_terminal(
    context: &HandlerContext,
    handle: &str,
) -> Result<Option<DispatchRow>, RpcError> {
    let store = open_store(context)?;
    orchestration::dispatch_for_terminal(store.connection(), handle).map_err(store_error)
}

/// A group send, as the handler passes it around.
struct GroupMessage<'a> {
    from: &'a str,
    run: &'a Option<RunRow>,
    group: &'a str,
    kind: &'a str,
    subject: Option<&'a str>,
    body: Option<&'a str>,
    payload: Option<&'a str>,
    priority: &'a str,
    thread_id: Option<&'a str>,
}

/// Fan a message out to the Run's parties.
async fn send_group(
    context: &HandlerContext,
    message: &GroupMessage<'_>,
) -> Result<Value, RpcError> {
    let GroupMessage {
        from,
        run,
        group,
        kind,
        subject,
        body,
        payload,
        priority,
        thread_id,
    } = *message;
    let run = run.as_ref().ok_or_else(|| {
        RpcError::new(
            "run_required",
            "Group sends need a Run. Create one with `orca orchestration run-create`.",
        )
    })?;
    let recipients = {
        let store = open_store(context)?;
        let connection = store.connection();
        group_recipients(connection, run, group, from)?
    };
    if recipients.is_empty() {
        return Ok(json!({ "messages": [], "recipients": 0, "warnings": [] }));
    }
    let mut ids = Vec::with_capacity(recipients.len());
    {
        let store = open_store(context)?;
        let connection = store.connection();
        for recipient in &recipients {
            let row = insert_message(
                connection,
                NewMessage {
                    run_id: Some(&run.id),
                    from,
                    to: recipient.as_deref(),
                    kind,
                    subject,
                    body,
                    payload,
                    priority,
                    thread_id,
                },
            )?;
            if let Some(recipient) = recipient.as_deref() {
                let delivery = new_id(crate::ids::delivery_id())?;
                orchestration::insert_delivery(
                    connection,
                    &delivery,
                    &row.id,
                    Some(&run.id),
                    Some(recipient),
                    time::now_millis(),
                )
                .map_err(store_error)?;
            }
            ids.push(row.id);
        }
    }
    wake::signal_new_mail(context);
    for recipient in &recipients {
        if let Some(recipient) = recipient.as_deref() {
            wake::deliver_wake(context, recipient, 1).await?;
        }
    }
    Ok(json!({
        "messages": ids.iter().map(|id| json!({ "id": id })).collect::<Vec<_>>(),
        "recipients": recipients.len(),
    }))
}

fn group_recipients(
    connection: &orca_store::rusqlite::Connection,
    run: &RunRow,
    group: &str,
    from: &str,
) -> Result<Vec<Option<String>>, RpcError> {
    let dispatches =
        orchestration::list_dispatches(connection, Some(&run.id)).map_err(store_error)?;
    let is_live = |row: &DispatchRow| {
        matches!(
            row.status.as_str(),
            "starting" | "running" | "dispatched" | "active"
        )
    };
    let handles: Vec<String> = match group {
        "@all" => {
            let mut handles: Vec<String> = dispatches
                .iter()
                .filter(|row| is_live(row))
                .filter_map(|row| {
                    row.assignee_handle
                        .clone()
                        .or_else(|| row.terminal_handle.clone())
                })
                .collect();
            handles.extend(run.bound_handle.clone());
            handles
        }
        "@workers" | "@idle" => dispatches
            .iter()
            .filter(|row| is_live(row))
            .filter_map(|row| {
                row.assignee_handle
                    .clone()
                    .or_else(|| row.terminal_handle.clone())
            })
            .collect(),
        "@coordinators" => run.bound_handle.iter().cloned().collect(),
        other => {
            return Err(RpcError::new(
                codes::INVALID_ARGUMENT,
                format!(
                    "Unknown group address {other:?}; use @all, @workers, @idle or @coordinators"
                ),
            ))
        }
    };
    let mut seen = std::collections::HashSet::new();
    let mut recipients = Vec::new();
    for handle in handles {
        if handle == from || !seen.insert(handle.clone()) {
            continue;
        }
        recipients.push(Some(handle));
    }
    if recipients.is_empty() {
        // The Run home still receives a group send even when no worker is live.
        recipients.push(None);
    }
    Ok(recipients)
}

// ---------------------------------------------------------------------------
// worker_done
// ---------------------------------------------------------------------------

/// The incoming worker report, before any store lookup.
struct WorkerReport<'a> {
    from: &'a str,
    sender_pane: Option<&'a str>,
    to: Option<&'a str>,
    subject: Option<&'a str>,
    body: Option<&'a str>,
    payload: Option<&'a str>,
    priority: &'a str,
    thread_id: Option<&'a str>,
    explicit_run: Option<&'a str>,
}

/// A validated `worker_done` payload, stock's `CQS` checks.
#[derive(Debug)]
struct ReportPayload {
    task_id: String,
    dispatch_id: String,
    outcome: String,
    files_modified: Vec<String>,
    report_path: Option<String>,
}

fn parse_report(payload: Option<&str>) -> Result<ReportPayload, (&'static str, String)> {
    let Some(text) = payload else {
        return Err((
            "invalid_payload",
            "worker_done requires a JSON object payload.".to_owned(),
        ));
    };
    let value: Value = serde_json::from_str(text).map_err(|_| {
        (
            "invalid_payload",
            "worker_done requires a JSON object payload.".to_owned(),
        )
    })?;
    if !value.is_object() {
        return Err((
            "invalid_payload",
            "worker_done requires a JSON object payload.".to_owned(),
        ));
    }
    let task_id = value
        .get("taskId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| ("missing_task_id", "worker_done requires taskId.".to_owned()))?
        .to_owned();
    let dispatch_id = value
        .get("dispatchId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            (
                "missing_dispatch_id",
                "worker_done requires dispatchId.".to_owned(),
            )
        })?
        .to_owned();
    let outcome = value
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if outcome != "succeeded" && outcome != "failed" {
        return Err((
            "invalid_outcome",
            "worker_done requires outcome=succeeded or outcome=failed.".to_owned(),
        ));
    }
    let files_modified = value
        .get("filesModified")
        .and_then(Value::as_array)
        .filter(|files| files.iter().all(Value::is_string))
        .map(|files| {
            files
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let report_path = value
        .get("reportPath")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(ReportPayload {
        task_id,
        dispatch_id,
        outcome,
        files_modified,
        report_path,
    })
}

/// The stable leaf id of a `tab:<uuid>` pane key, stock's `Ie`.
fn pane_leaf(key: &str) -> Option<&str> {
    let (tab, leaf) = key.split_once(':')?;
    if tab.is_empty() || leaf.is_empty() || leaf.contains(':') || !is_uuid(leaf) {
        return None;
    }
    Some(leaf)
}

fn is_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (index, byte) in bytes.iter().enumerate() {
        let ok = match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            14 => matches!(byte, b'1'..=b'5'),
            19 => matches!(byte, b'8' | b'9' | b'a' | b'b'),
            _ => byte.is_ascii_hexdigit(),
        };
        if !ok {
            return false;
        }
    }
    true
}

/// Stock's `PQS`: two pane keys name the same pane when they are equal or when
/// both carry the same stable leaf id under different tab prefixes.
///
/// Comparisons are constant-time: a pane key is the secret half of the report
/// binding, so a mismatch must not leak how many leading bytes were right.
fn pane_keys_match(expected: &str, sender: &str) -> bool {
    if bool::from(expected.as_bytes().ct_eq(sender.as_bytes())) {
        return true;
    }
    match (pane_leaf(expected), pane_leaf(sender)) {
        (Some(expected), Some(sender)) => bool::from(expected.as_bytes().ct_eq(sender.as_bytes())),
        _ => false,
    }
}

fn rejected(code: &str, reason: String) -> Value {
    json!({
        "lifecycle": { "action": "rejected", "code": code, "reason": reason },
        "warnings": [],
    })
}

/// The verdict on a worker report before anything is written.
enum ReportCheck {
    /// The report is refused; the value is the lifecycle rejection.
    Rejected(Value),
    /// The same settlement already happened; no writes are needed.
    Duplicate(Value),
    /// The report is valid and may be recorded.
    Proceed {
        dispatch: Box<DispatchRow>,
        payload: ReportPayload,
    },
}

/// Validate a report in the order stock's `worker_done` settle does: payload,
/// task, dispatch, task/dispatch pairing, sender binding, duplicate, dispatch
/// activity, a competing live dispatch and finally staleness.
fn check_report(
    connection: &orca_store::rusqlite::Connection,
    report: &WorkerReport<'_>,
    payload: ReportPayload,
) -> Result<ReportCheck, RpcError> {
    let outcome = payload.outcome.as_str();
    let expected = if outcome == "succeeded" {
        "completed"
    } else {
        "failed"
    };

    let Some(task) = orchestration::find_task(connection, &payload.task_id).map_err(store_error)?
    else {
        return Ok(ReportCheck::Rejected(rejected(
            "unknown_task",
            format!("worker_done references unknown task {}.", payload.task_id),
        )));
    };
    let Some(dispatch) =
        orchestration::find_dispatch(connection, &payload.dispatch_id).map_err(store_error)?
    else {
        return Ok(ReportCheck::Rejected(rejected(
            "unknown_dispatch",
            format!(
                "worker_done references unknown dispatch {}.",
                payload.dispatch_id
            ),
        )));
    };
    if dispatch.task_id != payload.task_id {
        return Ok(ReportCheck::Rejected(rejected(
            "task_dispatch_mismatch",
            format!(
                "worker_done dispatch {} belongs to {}, not {}.",
                payload.dispatch_id, dispatch.task_id, payload.task_id
            ),
        )));
    }

    // Bind the sender the way stock `L6n` does: the report must carry a
    // non-empty sender pane key that matches the key recorded with the
    // Dispatch at start. There is deliberately no fallback to `from`: the
    // handle is public in `worker-list`, so a lookup based on it would let
    // anyone forge a report, and the assignee terminal row may be gone by the
    // time a late report arrives.
    //
    // A Dispatch created before migration 0007 has no stored pane key at all.
    // That is not a mismatched sender: no report can prove it, so say so and
    // point the coordinator at the way out instead of blaming the reporter.
    let Some(assignee_pane) = dispatch.assignee_pane_key.as_deref() else {
        return Ok(ReportCheck::Rejected(rejected(
            "sender_not_assignee",
            format!(
                "dispatch {} predates pane-key binding; settle or stop it from the coordinator",
                dispatch.id
            ),
        )));
    };
    let sender_pane = report.sender_pane.filter(|pane| !pane.is_empty());
    if !sender_pane.is_some_and(|sender| pane_keys_match(assignee_pane, sender)) {
        // Never echo the assignee's pane key: it is the secret half of the
        // binding, and the reason travels back to the caller.
        let reason = format!(
            "dispatch {} expected handle {} with a matching sender pane key; received handle {}, pane {}",
            dispatch.id,
            dispatch.assignee_handle.as_deref().unwrap_or("<unknown>"),
            report.from,
            if sender_pane.is_some() {
                "<mismatched>"
            } else {
                "<missing>"
            },
        );
        return Ok(ReportCheck::Rejected(rejected(
            "sender_not_assignee",
            reason,
        )));
    }

    // A report that arrives after the same settlement is a no-op, not an
    // error: the CLI verifies a duplicate as a valid lifecycle. A released
    // Dispatch whose Task already holds this outcome is the same settlement.
    let already_settled = (dispatch.status == expected && task.status == expected)
        || (dispatch.status == "released"
            && task.status == expected
            && dispatch.outcome.as_deref() == Some(outcome));
    if already_settled {
        // Return the stored report message, not only the lifecycle: the stock
        // send formatter reads `message.id` and throws if the receipt has
        // neither `message`, `relay` nor `messages`. The dispatch id is a
        // stable fallback for a row whose message was pruned with its run.
        let message = orchestration::latest_worker_done_message(connection, &dispatch.id)
            .map_err(store_error)?
            .map(|message| message_json(&message))
            .unwrap_or_else(|| json!({ "id": dispatch.id }));
        return Ok(ReportCheck::Duplicate(json!({
            "message": message,
            "lifecycle": {
                "action": "settled",
                "outcome": outcome,
                "duplicate": true,
            },
            "warnings": [],
        })));
    }
    if !dispatch_is_active(&dispatch.status) {
        return Ok(ReportCheck::Rejected(rejected(
            "inactive_dispatch",
            format!(
                "inactive dispatch {}: it or task {} is already settled.",
                dispatch.id, dispatch.task_id
            ),
        )));
    }
    if let Some(other) =
        orchestration::other_active_dispatch(connection, &dispatch.task_id, &dispatch.id)
            .map_err(store_error)?
    {
        return Ok(ReportCheck::Rejected(rejected(
            "inactive_dispatch",
            format!(
                "Task {} still has active supervised Dispatch {}; stop or settle it before completing {}.",
                dispatch.task_id, other.id, dispatch.id
            ),
        )));
    }
    if let Some(current) = orchestration::current_active_dispatch(connection, &dispatch.task_id)
        .map_err(store_error)?
    {
        if current.id != dispatch.id {
            return Ok(ReportCheck::Rejected(rejected(
                "stale_dispatch",
                format!(
                    "Dispatch {} is not the current dispatch for task {}.",
                    dispatch.id, dispatch.task_id
                ),
            )));
        }
    }

    Ok(ReportCheck::Proceed {
        dispatch: Box::new(dispatch),
        payload,
    })
}

/// Record a validated report: the message, the Task and the Dispatch, in one
/// transaction. Returns the message id, its Run and its recipient.
fn write_report(
    connection: &orca_store::rusqlite::Connection,
    report: &WorkerReport<'_>,
    payload: &ReportPayload,
    dispatch: &DispatchRow,
) -> Result<(String, String, Option<String>), RpcError> {
    let outcome = payload.outcome.as_str();
    let expected = if outcome == "succeeded" {
        "completed"
    } else {
        "failed"
    };
    let recipient = report
        .to
        .map(str::to_owned)
        .or_else(|| dispatch.creator_handle.clone());
    let run_id = report
        .explicit_run
        .map(str::to_owned)
        .unwrap_or_else(|| dispatch.run_id.clone());
    let now = time::now_millis();
    let row = insert_message(
        connection,
        NewMessage {
            run_id: Some(&run_id),
            from: report.from,
            to: recipient.as_deref(),
            kind: "worker_done",
            subject: report.subject,
            body: report.body,
            payload: report.payload,
            priority: report.priority,
            thread_id: report.thread_id,
        },
    )?;
    let task_result = json!({
        "provenance": "worker_report",
        "outcome": outcome,
        "messageId": row.id,
        "reportedBy": report.from,
        "subject": report.subject,
        "body": report.body,
        "completedBy": report.from,
        "filesModified": payload.files_modified,
        "reportPath": payload.report_path,
        "completedAt": now,
        "dispatchId": dispatch.id,
        "taskId": dispatch.task_id,
    })
    .to_string();
    orchestration::set_task_status(
        connection,
        &dispatch.task_id,
        expected,
        Some(&task_result),
        now,
    )
    .map_err(store_error)?;
    orchestration::set_dispatch_status(
        connection,
        &dispatch.id,
        expected,
        Some(outcome),
        None,
        now,
    )
    .map_err(store_error)?;
    Ok((row.id, run_id, recipient))
}

async fn settle_worker_done(
    context: &HandlerContext,
    report: WorkerReport<'_>,
) -> Result<Value, RpcError> {
    let payload = match parse_report(report.payload) {
        Ok(payload) => payload,
        Err((code, reason)) => return Ok(rejected(code, reason)),
    };
    let outcome = payload.outcome.clone();
    let (message_id, run_id, recipient) = {
        let store = open_store(context)?;
        let connection = store.connection();
        match check_report(connection, &report, payload)? {
            ReportCheck::Rejected(value) | ReportCheck::Duplicate(value) => return Ok(value),
            ReportCheck::Proceed { dispatch, payload } => {
                let settled = write_report(connection, &report, &payload, &dispatch)?;
                // Stock arms auto-release at settlement, not at start; a kept
                // open worker never gets a deadline.
                if !dispatch.keep_open {
                    let delay_ms = context.orchestration.auto_release().as_millis() as i64;
                    let now = crate::time::now_millis();
                    orchestration::set_dispatch_auto_release_at(
                        connection,
                        &dispatch.id,
                        Some(now.saturating_add(delay_ms)),
                        now,
                    )
                    .map_err(store_error)?;
                }
                settled
            }
        }
    };

    wake::signal_new_mail(context);
    if let Some(recipient) = recipient.as_deref() {
        let _ = wake::deliver_wake(context, recipient, 1).await;
    }
    Ok(json!({
        "message": {
            "id": message_id,
            "run_id": run_id,
            "from_handle": report.from,
        },
        "lifecycle": { "action": "settled", "outcome": outcome, "duplicate": false },
        "warnings": [],
    }))
}

// ---------------------------------------------------------------------------
// check
// ---------------------------------------------------------------------------

pub async fn check(context: HandlerContext, params: Map<String, Value>) -> Result<Value, RpcError> {
    if let Some(ack) = params.get("compatibilityAck").and_then(Value::as_str) {
        return compatibility_ack(&context, ack);
    }
    if params.contains_key("compatibilityQuestionAck") {
        return Ok(json!({ "messages": [], "deliveries": [] }));
    }

    let terminal_selector = params::optional_str(&params, "terminal")?
        .or(caller(&params)?)
        .ok_or_else(|| {
            params::invalid(
                "terminal",
                "is required: pass the terminal handle whose mailbox to read",
            )
        })?;
    let peek = params::bool_or(&params, "peek", false)?;
    let all = params::bool_or(&params, "all", false)?;
    let unread = params::bool_or(&params, "unread", false)?;
    let wait = params::bool_or(&params, "wait", false)?;
    let inject = params::bool_or(&params, "inject", false)?;
    let types = parse_types(params::optional_str(&params, "types")?);
    let run = params::optional_str(&params, "run")?;
    let explicit_ack = params::optional_str(&params, "ack")?;
    let limit = params::optional_u64(&params, "limit")?
        .unwrap_or(100)
        .clamp(1, 500);
    let timeout = match params::optional_u64(&params, "timeoutMs")? {
        Some(ms) => Duration::from_millis(ms).clamp(Duration::from_millis(100), MAX_WAIT),
        None => DEFAULT_WAIT,
    };

    if let Some(ack) = explicit_ack.as_deref() {
        acknowledge(&context, ack)?;
    }

    // `--run` or a `run:` selector reads that Run home's mailbox; otherwise the
    // terminal reads its own mailbox, which already includes Run-home mail when
    // the Run is bound to it.
    let run_home = if let Some(run_id) = run.as_deref() {
        Some(load_run(&context, run_id)?)
    } else if let Some(id) = terminal_selector.strip_prefix("run:") {
        Some(load_run(&context, id)?)
    } else {
        None
    };
    let recipient = run_home
        .as_ref()
        .and_then(|run| run.bound_handle.clone())
        .unwrap_or_else(|| terminal_selector.clone());

    let deadline = tokio::time::Instant::now() + timeout;
    // Subscribe before the first read: if mail lands while the query runs, the
    // generation still differs and the wait below returns at once.
    let mut wake = context.orchestration.subscribe();
    let mut timed_out = false;
    let messages = loop {
        let rows = read_mailbox(&context, &recipient, peek || all, unread, &types, limit)?;
        if !rows.is_empty() || !wait {
            break rows;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            timed_out = true;
            break Vec::new();
        }
        tokio::select! {
            _ = wake.changed() => {}
            () = tokio::time::sleep_until(deadline) => {}
        }
    };

    if !peek && !messages.is_empty() {
        let ids: Vec<String> = messages.iter().map(|row| row.id.clone()).collect();
        let store = open_store(&context)?;
        orchestration::mark_messages_read(store.connection(), &ids).map_err(store_error)?;
    }

    let messages_json: Vec<Value> = messages.iter().map(message_json).collect();
    if inject && !messages_json.is_empty() {
        let text = messages
            .iter()
            .map(message_json)
            .map(|message| message.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let _ = terminal::write_to_handle(&context, &recipient, text.as_bytes()).await;
    }

    let mut result = json!({
        "messages": messages_json,
        "deliveries": [],
    });
    if timed_out {
        result["timedOut"] = json!(true);
        result["timeoutMs"] = json!(timeout.as_millis() as u64);
    }
    Ok(result)
}

fn parse_types(types: Option<String>) -> Vec<String> {
    types
        .map(|text| {
            text.split(',')
                .map(str::trim)
                .filter(|kind| !kind.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn read_mailbox(
    context: &HandlerContext,
    recipient: &str,
    include_read: bool,
    unread_only: bool,
    types: &[String],
    limit: u64,
) -> Result<Vec<MessageRow>, RpcError> {
    let store = open_store(context)?;
    let rows = orchestration::terminal_mailbox(
        store.connection(),
        recipient,
        include_read,
        unread_only,
        limit,
    )
    .map_err(store_error)?;
    Ok(rows
        .into_iter()
        .filter(|row| types.is_empty() || types.iter().any(|kind| kind == &row.kind))
        .collect())
}

fn load_run(context: &HandlerContext, id: &str) -> Result<RunRow, RpcError> {
    let store = open_store(context)?;
    orchestration::find_run(store.connection(), id)
        .map_err(store_error)?
        .ok_or_else(|| {
            RpcError::new(
                codes::INVALID_ARGUMENT,
                format!("no Run {id:?}; run `orca orchestration run-list`"),
            )
        })
}

fn acknowledge(context: &HandlerContext, ack: &str) -> Result<(), RpcError> {
    let ids: Vec<String> = ack
        .split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let store = open_store(context)?;
    orchestration::mark_messages_read(store.connection(), &ids).map_err(store_error)
}

fn compatibility_ack(context: &HandlerContext, ack: &str) -> Result<Value, RpcError> {
    let value: Value = serde_json::from_str(ack)
        .map_err(|_| params::invalid("compatibilityAck", "must be JSON"))?;
    if let Some(ids) = value.get("messageIds").and_then(Value::as_array) {
        let ids: Vec<String> = ids
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        let store = open_store(context)?;
        orchestration::mark_messages_read(store.connection(), &ids).map_err(store_error)?;
    }
    Ok(json!({ "messages": [], "deliveries": [] }))
}

// ---------------------------------------------------------------------------
// reply / inbox / ask / approvalAnswer
// ---------------------------------------------------------------------------

pub async fn reply(context: HandlerContext, params: Map<String, Value>) -> Result<Value, RpcError> {
    let id = params::required_str(&params, "id")?;
    let body = params::required_str(&params, "body")?;
    let from = caller(&params)?;
    let row = {
        let store = open_store(&context)?;
        let connection = store.connection();
        let original = orchestration::find_message(connection, &id)
            .map_err(store_error)?
            .ok_or_else(|| {
                RpcError::new(
                    codes::INVALID_ARGUMENT,
                    format!("no message {id:?}; run `orca orchestration check`"),
                )
            })?;
        let from = from.unwrap_or_else(|| original.to_handle.clone().unwrap_or_default());
        let thread = original
            .thread_id
            .clone()
            .unwrap_or_else(|| original.id.clone());
        let reply = insert_message(
            connection,
            NewMessage {
                run_id: original.run_id.as_deref(),
                from: &from,
                to: Some(&original.from_handle),
                kind: "reply",
                subject: original.subject.as_deref(),
                body: Some(&body),
                payload: None,
                priority: &original.priority,
                thread_id: Some(&thread),
            },
        )?;
        // A question is answered by its first reply.
        orchestration::mark_messages_read(connection, std::slice::from_ref(&original.id))
            .map_err(store_error)?;
        reply
    };
    wake::signal_new_mail(&context);
    wake::deliver_wake(&context, &row.to_handle.clone().unwrap_or_default(), 1).await?;
    Ok(json!({
        "message": { "id": row.id, "run_id": row.run_id, "thread_id": row.thread_id },
        "warnings": [],
    }))
}

pub async fn inbox(context: HandlerContext, params: Map<String, Value>) -> Result<Value, RpcError> {
    let selector = params::optional_str(&params, "terminal")?
        .or(caller(&params)?)
        .ok_or_else(|| params::invalid("terminal", "is required"))?;
    let limit = params::optional_u64(&params, "limit")?
        .unwrap_or(100)
        .clamp(1, 500);
    let run = match params::optional_str(&params, "run")? {
        Some(id) => Some(load_run(&context, &id)?),
        None => None,
    };
    let recipient = run
        .as_ref()
        .and_then(|run| run.bound_handle.clone())
        .unwrap_or(selector);
    let store = open_store(&context)?;
    let rows = orchestration::terminal_mailbox(store.connection(), &recipient, true, false, limit)
        .map_err(store_error)?;
    Ok(json!({
        "messages": rows.iter().map(message_json).collect::<Vec<_>>(),
        "count": rows.len(),
        "runId": run.as_ref().map(|run| run.id.clone()),
    }))
}

pub async fn ask(context: HandlerContext, params: Map<String, Value>) -> Result<Value, RpcError> {
    let from = caller(&params)?.ok_or_else(|| params::invalid("from", "is required"))?;
    let question = params::optional_str(&params, "question")?;
    let resume = params::optional_str(&params, "resume")?;
    match (question, resume) {
        (Some(question), None) => ask_new(&context, &from, &params, &question).await,
        (None, Some(id)) => ask_resume(&context, &id),
        (Some(_), Some(_)) => Err(params::invalid(
            "question",
            "choose exactly one of --question or --resume",
        )),
        (None, None) => Err(params::invalid(
            "question",
            "choose exactly one of --question or --resume",
        )),
    }
}

async fn ask_new(
    context: &HandlerContext,
    from: &str,
    params: &Map<String, Value>,
    question: &str,
) -> Result<Value, RpcError> {
    let dispatch = dispatch_for_terminal(context, from)?;
    let run = match params::optional_str(params, "run")? {
        Some(id) => Some(load_run(context, &id)?),
        None => match dispatch.as_ref() {
            Some(dispatch) => Some(load_run(context, &dispatch.run_id)?),
            None => resolve_run(context, params).ok(),
        },
    };
    let recipient = params::optional_str(params, "to")?.or_else(|| {
        dispatch
            .as_ref()
            .and_then(|row| row.creator_handle.clone())
            .or_else(|| run.as_ref().and_then(|run| run.bound_handle.clone()))
    });
    let payload = json!({
        "question": question,
        "options": params.get("options").cloned().unwrap_or(Value::Null),
    })
    .to_string();
    let row = {
        let store = open_store(context)?;
        let connection = store.connection();
        let row = insert_message(
            connection,
            NewMessage {
                run_id: run.as_ref().map(|run| run.id.as_str()),
                from,
                to: recipient.as_deref(),
                kind: "question",
                subject: Some("Question"),
                body: Some(question),
                payload: Some(&payload),
                priority: "high",
                thread_id: None,
            },
        )?;
        orchestration::set_message_thread(connection, &row.id, &row.id).map_err(store_error)?;
        row
    };
    wake::signal_new_mail(context);
    if let Some(recipient) = recipient.as_deref() {
        wake::deliver_wake(context, recipient, 1).await?;
    }
    Ok(json!({
        "pending": true,
        "messageId": row.id,
        "threadId": row.id,
        "answer": Value::Null,
        "told": from,
    }))
}

fn ask_resume(context: &HandlerContext, message_id: &str) -> Result<Value, RpcError> {
    let store = open_store(context)?;
    let connection = store.connection();
    let question = orchestration::find_message(connection, message_id)
        .map_err(store_error)?
        .ok_or_else(|| {
            RpcError::new(
                codes::INVALID_ARGUMENT,
                format!("no question {message_id:?} to resume"),
            )
        })?;
    if question.kind != "question" {
        return Err(params::invalid(
            "resume",
            "names a message that is not a question",
        ));
    }
    let thread = orchestration::thread_messages(connection, message_id).map_err(store_error)?;
    let answer = thread
        .iter()
        .find(|row| row.kind == "reply")
        .and_then(|row| row.body.clone());
    match answer {
        Some(answer) => Ok(json!({
            "pending": false,
            "messageId": question.id,
            "threadId": question.thread_id.unwrap_or_else(|| question.id.clone()),
            "answer": answer,
        })),
        None => Ok(json!({
            "pending": true,
            "messageId": question.id,
            "threadId": question.thread_id.unwrap_or_else(|| question.id.clone()),
            "answer": Value::Null,
        })),
    }
}

pub async fn approval_answer(
    context: HandlerContext,
    params: Map<String, Value>,
) -> Result<Value, RpcError> {
    let dispatch_id = params::required_str(&params, "dispatch")?;
    let prompt = params::optional_str(&params, "prompt")?.unwrap_or_default();
    let decision = params::required_str(&params, "decision")?;
    let reason = params::optional_str(&params, "reason")?;
    let from = caller(&params)?;
    let dispatch = lookup_dispatch(&context, &dispatch_id)?.ok_or_else(|| {
        RpcError::new(
            codes::INVALID_ARGUMENT,
            format!("no Dispatch {dispatch_id:?}; run `orca orchestration worker-list`"),
        )
    })?;
    let worker = dispatch
        .assignee_handle
        .clone()
        .or(dispatch.terminal_handle.clone());
    let payload = json!({
        "prompt": prompt,
        "decision": decision,
        "reason": reason,
    })
    .to_string();
    let row = {
        let store = open_store(&context)?;
        insert_message(
            store.connection(),
            NewMessage {
                run_id: Some(&dispatch.run_id),
                from: from.as_deref().unwrap_or("coordinator"),
                to: worker.as_deref(),
                kind: "approval",
                subject: Some(if decision == "allow" {
                    "Approved"
                } else {
                    "Denied"
                }),
                body: reason.as_deref(),
                payload: Some(&payload),
                priority: "high",
                thread_id: None,
            },
        )?
    };
    wake::signal_new_mail(&context);
    if let Some(worker) = worker.as_deref() {
        wake::deliver_wake(&context, worker, 1).await?;
    }
    Ok(json!({
        "approvalId": row.id,
        "option": decision,
        "reasonMessageId": row.id,
        "warnings": [],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_keys_name_the_same_pane_across_tabs_only_with_a_uuid_leaf() {
        let leaf = "6f1c2b7e-3a41-4c8e-9f2d-0a1b2c3d4e5f";
        assert!(pane_keys_match(
            &format!("tab_1:{leaf}"),
            &format!("tab_1:{leaf}")
        ));
        assert!(pane_keys_match(
            &format!("tab_1:{leaf}"),
            &format!("tab_2:{leaf}")
        ));
        // A key that is not `tab:<uuid>` only matches itself, like stock's `Ie`.
        assert!(!pane_keys_match("pane-1", "pane-2"));
        assert!(pane_keys_match("pane-1", "pane-1"));
        assert!(!pane_keys_match(
            &format!("tab_1:{leaf}"),
            "tab_1:not-a-uuid"
        ));
    }

    #[test]
    fn a_report_is_validated_in_stock_order() {
        assert_eq!(parse_report(None).unwrap_err().0, "invalid_payload");
        assert_eq!(
            parse_report(Some("not json")).unwrap_err().0,
            "invalid_payload"
        );
        assert_eq!(parse_report(Some("[]")).unwrap_err().0, "invalid_payload");
        assert_eq!(
            parse_report(Some(r#"{"dispatchId":"d","outcome":"succeeded"}"#))
                .unwrap_err()
                .0,
            "missing_task_id"
        );
        assert_eq!(
            parse_report(Some(r#"{"taskId":"t","outcome":"succeeded"}"#))
                .unwrap_err()
                .0,
            "missing_dispatch_id"
        );
        assert_eq!(
            parse_report(Some(r#"{"taskId":"t","dispatchId":"d","outcome":"done"}"#))
                .unwrap_err()
                .0,
            "invalid_outcome"
        );
        let report = parse_report(Some(
            r#"{"taskId":"t","dispatchId":"d","outcome":"failed","filesModified":["a",7]}"#,
        ))
        .expect("valid report");
        assert_eq!(report.task_id, "t");
        assert_eq!(report.outcome, "failed");
        // A mixed list is dropped whole, as stock does with `every(isString)`.
        assert!(report.files_modified.is_empty());
    }
}
