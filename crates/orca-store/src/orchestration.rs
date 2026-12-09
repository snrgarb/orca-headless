//! Orchestration rows: runs, tasks, messages, dispatches, gates and deliveries.
//!
//! This is the minimal subset of orcad's `orchestration.db` that the stock CLI
//! needs for dispatch → worker_done → check → release. Federation, peer mail
//! and bot tables are deliberately absent.

use rusqlite::{params, Connection, OptionalExtension};

/// One Run: the container a Task and its workers belong to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRow {
    pub id: String,
    pub objective: String,
    pub status: String,
    pub bound_handle: Option<String>,
    pub current: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

/// The statuses a Task can hold (the CLI validates the same list).
pub const TASK_STATUSES: &[&str] = &[
    "pending",
    "ready",
    "dispatched",
    "completed",
    "failed",
    "blocked",
];

/// How long a settled idempotency receipt is kept for a replay.
pub const REQUEST_TTL_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRow {
    pub id: String,
    pub run_id: String,
    pub spec: String,
    pub display_name: Option<String>,
    pub task_title: Option<String>,
    pub status: String,
    /// JSON array of prerequisite task ids, `[]` when there are none.
    pub deps: String,
    pub parent_id: Option<String>,
    pub dispatch_id: Option<String>,
    pub assignee_handle: Option<String>,
    pub result: Option<String>,
    pub created_by_handle: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageRow {
    pub id: String,
    pub run_id: Option<String>,
    pub from_handle: String,
    pub to_handle: Option<String>,
    pub kind: String,
    pub subject: Option<String>,
    pub body: Option<String>,
    pub payload: Option<String>,
    pub priority: String,
    pub thread_id: Option<String>,
    pub read: bool,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchRow {
    pub id: String,
    pub run_id: String,
    pub task_id: String,
    pub status: String,
    pub assignee_handle: Option<String>,
    pub creator_handle: Option<String>,
    pub worktree_id: Option<String>,
    pub agent: Option<String>,
    pub terminal_handle: Option<String>,
    pub agent_session_id: Option<String>,
    pub keep_open: bool,
    pub outcome: Option<String>,
    pub error: Option<String>,
    /// When the monitor may close this settled worker's terminal (milliseconds).
    pub auto_release_at: Option<i64>,
    /// The assignee terminal's pane key at dispatch time, the secret half of
    /// the `worker_done` sender binding. `None` on rows from before migration 7.
    pub assignee_pane_key: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateRow {
    pub id: String,
    pub run_id: String,
    pub task_id: String,
    pub question: String,
    pub options: Option<String>,
    pub status: String,
    pub resolution: Option<String>,
    pub created_by: Option<String>,
    pub resolved_by: Option<String>,
    pub created_at: i64,
    pub resolved_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestRow {
    pub request_id: String,
    pub method: String,
    pub state: String,
    pub result: Option<String>,
    pub error: Option<String>,
    pub dispatch_id: Option<String>,
    /// Hash of the canonical params, so a replay with different input is caught.
    pub params_hash: Option<String>,
}

// ---------------------------------------------------------------------------
// Runs
// ---------------------------------------------------------------------------

pub fn insert_run(connection: &Connection, run: &RunRow) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO orchestration_runs
             (id, objective, status, bound_handle, current, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            run.id,
            run.objective,
            run.status,
            run.bound_handle,
            run.current,
            run.created_at,
            run.updated_at,
        ],
    )?;
    Ok(())
}

pub fn find_run(connection: &Connection, id: &str) -> rusqlite::Result<Option<RunRow>> {
    connection
        .query_row(
            "SELECT id, objective, status, bound_handle, current, created_at, updated_at
             FROM orchestration_runs WHERE id = ?1",
            [id],
            read_run,
        )
        .optional()
}

pub fn current_run(
    connection: &Connection,
    caller: Option<&str>,
) -> rusqlite::Result<Option<RunRow>> {
    if let Some(caller) = caller {
        let bound = connection
            .query_row(
                "SELECT id, objective, status, bound_handle, current, created_at, updated_at
                 FROM orchestration_runs WHERE bound_handle = ?1 AND status = 'active'
                 ORDER BY updated_at DESC LIMIT 1",
                [caller],
                read_run,
            )
            .optional()?;
        if bound.is_some() {
            return Ok(bound);
        }
    }
    connection
        .query_row(
            "SELECT id, objective, status, bound_handle, current, created_at, updated_at
             FROM orchestration_runs WHERE current = 1 AND status = 'active'
             ORDER BY updated_at DESC LIMIT 1",
            [],
            read_run,
        )
        .optional()
}

pub fn list_runs(
    connection: &Connection,
    limit: u64,
    cursor: Option<i64>,
) -> rusqlite::Result<Vec<RunRow>> {
    let cursor = cursor.unwrap_or(i64::MAX);
    let mut statement = connection.prepare(
        "SELECT id, objective, status, bound_handle, current, created_at, updated_at
         FROM orchestration_runs WHERE created_at < ?1
         ORDER BY created_at DESC, id DESC LIMIT ?2",
    )?;
    let rows = statement.query_map(params![cursor, limit as i64], read_run)?;
    rows.collect()
}

pub fn mark_current(connection: &Connection, id: &str, now: i64) -> rusqlite::Result<()> {
    connection.execute("UPDATE orchestration_runs SET current = 0", [])?;
    connection.execute(
        "UPDATE orchestration_runs SET current = 1, updated_at = ?2 WHERE id = ?1",
        params![id, now],
    )?;
    Ok(())
}

pub fn bind_run(
    connection: &Connection,
    id: &str,
    handle: Option<&str>,
    now: i64,
) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE orchestration_runs SET bound_handle = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, handle, now],
    )?;
    Ok(())
}

pub fn stop_run(connection: &Connection, id: &str, now: i64) -> rusqlite::Result<bool> {
    let changed = connection.execute(
        "UPDATE orchestration_runs SET status = 'stopped', current = 0, updated_at = ?2
         WHERE id = ?1 AND status != 'stopped'",
        params![id, now],
    )?;
    Ok(changed > 0)
}

pub fn delete_runs(connection: &Connection) -> rusqlite::Result<usize> {
    connection.execute("DELETE FROM orchestration_runs", [])
}

fn read_run(row: &rusqlite::Row<'_>) -> rusqlite::Result<RunRow> {
    Ok(RunRow {
        id: row.get(0)?,
        objective: row.get(1)?,
        status: row.get(2)?,
        bound_handle: row.get(3)?,
        current: row.get(4)?,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
    })
}

// ---------------------------------------------------------------------------
// Tasks
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn insert_task(connection: &Connection, task: &TaskRow) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO orchestration_tasks
             (id, run_id, spec, display_name, task_title, status, deps, parent_id,
              dispatch_id, assignee_handle, result, created_by_handle, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            task.id,
            task.run_id,
            task.spec,
            task.display_name,
            task.task_title,
            task.status,
            task.deps,
            task.parent_id,
            task.dispatch_id,
            task.assignee_handle,
            task.result,
            task.created_by_handle,
            task.created_at,
            task.updated_at,
        ],
    )?;
    Ok(())
}

pub fn find_task(connection: &Connection, id: &str) -> rusqlite::Result<Option<TaskRow>> {
    connection
        .query_row(
            "SELECT id, run_id, spec, display_name, task_title, status, deps, parent_id,
                    dispatch_id, assignee_handle, result, created_by_handle, created_at, updated_at
             FROM orchestration_tasks WHERE id = ?1",
            [id],
            read_task,
        )
        .optional()
}

pub fn list_tasks(
    connection: &Connection,
    run: Option<&str>,
    status: Option<&str>,
) -> rusqlite::Result<Vec<TaskRow>> {
    let mut statement = connection.prepare(
        "SELECT id, run_id, spec, display_name, task_title, status, deps, parent_id,
                dispatch_id, assignee_handle, result, created_by_handle, created_at, updated_at
         FROM orchestration_tasks
         WHERE (?1 IS NULL OR run_id = ?1) AND (?2 IS NULL OR status = ?2)
         ORDER BY created_at ASC, id ASC",
    )?;
    let rows = statement.query_map(params![run, status], read_task)?;
    rows.collect()
}

pub fn set_task_status(
    connection: &Connection,
    id: &str,
    status: &str,
    result: Option<&str>,
    now: i64,
) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE orchestration_tasks SET status = ?2, result = COALESCE(?3, result), updated_at = ?4
         WHERE id = ?1",
        params![id, status, result, now],
    )?;
    Ok(())
}

pub fn assign_task(
    connection: &Connection,
    id: &str,
    dispatch_id: &str,
    handle: &str,
    now: i64,
) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE orchestration_tasks
         SET status = 'dispatched', dispatch_id = ?2, assignee_handle = ?3, updated_at = ?4
         WHERE id = ?1",
        params![id, dispatch_id, handle, now],
    )?;
    Ok(())
}

pub fn delete_tasks(connection: &Connection) -> rusqlite::Result<usize> {
    connection.execute("DELETE FROM orchestration_tasks", [])
}

fn read_task(row: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRow> {
    Ok(TaskRow {
        id: row.get(0)?,
        run_id: row.get(1)?,
        spec: row.get(2)?,
        display_name: row.get(3)?,
        task_title: row.get(4)?,
        status: row.get(5)?,
        deps: row.get(6)?,
        parent_id: row.get(7)?,
        dispatch_id: row.get(8)?,
        assignee_handle: row.get(9)?,
        result: row.get(10)?,
        created_by_handle: row.get(11)?,
        created_at: row.get(12)?,
        updated_at: row.get(13)?,
    })
}

// ---------------------------------------------------------------------------
// Dispatches
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn insert_dispatch(connection: &Connection, dispatch: &DispatchRow) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO orchestration_dispatches
             (id, run_id, task_id, status, assignee_handle, creator_handle, worktree_id,
              agent, terminal_handle, agent_session_id, keep_open, outcome, error,
              auto_release_at, assignee_pane_key, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
        params![
            dispatch.id,
            dispatch.run_id,
            dispatch.task_id,
            dispatch.status,
            dispatch.assignee_handle,
            dispatch.creator_handle,
            dispatch.worktree_id,
            dispatch.agent,
            dispatch.terminal_handle,
            dispatch.agent_session_id,
            dispatch.keep_open,
            dispatch.outcome,
            dispatch.error,
            dispatch.auto_release_at,
            dispatch.assignee_pane_key,
            dispatch.created_at,
            dispatch.updated_at,
        ],
    )?;
    Ok(())
}

pub fn find_dispatch(connection: &Connection, id: &str) -> rusqlite::Result<Option<DispatchRow>> {
    connection
        .query_row(
            "SELECT id, run_id, task_id, status, assignee_handle, creator_handle, worktree_id,
                    agent, terminal_handle, agent_session_id, keep_open, outcome, error,
                    auto_release_at, assignee_pane_key, created_at, updated_at
             FROM orchestration_dispatches WHERE id = ?1",
            [id],
            read_dispatch,
        )
        .optional()
}

pub fn dispatch_for_task(
    connection: &Connection,
    task_id: &str,
) -> rusqlite::Result<Option<DispatchRow>> {
    connection
        .query_row(
            "SELECT id, run_id, task_id, status, assignee_handle, creator_handle, worktree_id,
                    agent, terminal_handle, agent_session_id, keep_open, outcome, error,
                    auto_release_at, assignee_pane_key, created_at, updated_at
             FROM orchestration_dispatches WHERE task_id = ?1
             ORDER BY created_at DESC LIMIT 1",
            [task_id],
            read_dispatch,
        )
        .optional()
}

/// The newest Dispatch for a Task that can still receive a worker report.
///
/// Stock's `pnt` picks the latest `pending`/`dispatched` dispatch, which is how
/// a late report from a superseded worker is recognised as stale.
pub fn current_active_dispatch(
    connection: &Connection,
    task_id: &str,
) -> rusqlite::Result<Option<DispatchRow>> {
    connection
        .query_row(
            "SELECT id, run_id, task_id, status, assignee_handle, creator_handle, worktree_id,
                    agent, terminal_handle, agent_session_id, keep_open, outcome, error,
                    auto_release_at, assignee_pane_key, created_at, updated_at
             FROM orchestration_dispatches
             WHERE task_id = ?1 AND status IN ('starting', 'running', 'dispatched')
             ORDER BY created_at DESC, id DESC LIMIT 1",
            [task_id],
            read_dispatch,
        )
        .optional()
}

/// Another live Dispatch on the same Task, stock's `jUs` guard.
pub fn other_active_dispatch(
    connection: &Connection,
    task_id: &str,
    exclude_id: &str,
) -> rusqlite::Result<Option<DispatchRow>> {
    connection
        .query_row(
            "SELECT id, run_id, task_id, status, assignee_handle, creator_handle, worktree_id,
                    agent, terminal_handle, agent_session_id, keep_open, outcome, error,
                    auto_release_at, assignee_pane_key, created_at, updated_at
             FROM orchestration_dispatches
             WHERE task_id = ?1 AND id != ?2
               AND status IN ('starting', 'running', 'dispatched')
             ORDER BY created_at DESC, id DESC LIMIT 1",
            params![task_id, exclude_id],
            read_dispatch,
        )
        .optional()
}

pub fn dispatch_for_terminal(
    connection: &Connection,
    handle: &str,
) -> rusqlite::Result<Option<DispatchRow>> {
    connection
        .query_row(
            "SELECT id, run_id, task_id, status, assignee_handle, creator_handle, worktree_id,
                    agent, terminal_handle, agent_session_id, keep_open, outcome, error,
                    auto_release_at, assignee_pane_key, created_at, updated_at
             FROM orchestration_dispatches WHERE terminal_handle = ?1 OR assignee_handle = ?1
             ORDER BY created_at DESC LIMIT 1",
            [handle],
            read_dispatch,
        )
        .optional()
}

pub fn list_dispatches(
    connection: &Connection,
    run: Option<&str>,
) -> rusqlite::Result<Vec<DispatchRow>> {
    let mut statement = connection.prepare(
        "SELECT id, run_id, task_id, status, assignee_handle, creator_handle, worktree_id,
                agent, terminal_handle, agent_session_id, keep_open, outcome, error,
                auto_release_at, assignee_pane_key, created_at, updated_at
         FROM orchestration_dispatches WHERE (?1 IS NULL OR run_id = ?1)
         ORDER BY created_at ASC, id ASC",
    )?;
    let rows = statement.query_map(params![run], read_dispatch)?;
    rows.collect()
}

pub fn active_dispatches(connection: &Connection) -> rusqlite::Result<Vec<DispatchRow>> {
    let mut statement = connection.prepare(
        "SELECT id, run_id, task_id, status, assignee_handle, creator_handle, worktree_id,
                agent, terminal_handle, agent_session_id, keep_open, outcome, error,
                auto_release_at, assignee_pane_key, created_at, updated_at
         FROM orchestration_dispatches
         WHERE status IN ('starting', 'running', 'dispatched')
         ORDER BY created_at ASC, id ASC",
    )?;
    let rows = statement.query_map([], read_dispatch)?;
    rows.collect()
}

pub fn set_dispatch_status(
    connection: &Connection,
    id: &str,
    status: &str,
    outcome: Option<&str>,
    error: Option<&str>,
    now: i64,
) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE orchestration_dispatches
         SET status = ?2, outcome = COALESCE(?3, outcome), error = COALESCE(?4, error),
             auto_release_at = CASE WHEN ?2 = 'released' THEN NULL ELSE auto_release_at END,
             updated_at = ?5
         WHERE id = ?1",
        params![id, status, outcome, error, now],
    )?;
    Ok(())
}

pub fn set_dispatch_terminal(
    connection: &Connection,
    id: &str,
    handle: &str,
    session_id: Option<&str>,
    now: i64,
) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE orchestration_dispatches
         SET terminal_handle = ?2, assignee_handle = ?2, agent_session_id = COALESCE(?3, agent_session_id),
             status = 'running', updated_at = ?4
         WHERE id = ?1",
        params![id, handle, session_id, now],
    )?;
    Ok(())
}

pub fn set_dispatch_keep_open(
    connection: &Connection,
    id: &str,
    keep_open: bool,
    now: i64,
) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE orchestration_dispatches SET keep_open = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, keep_open, now],
    )?;
    Ok(())
}

/// Arm or cancel the monitor's auto-release deadline for a settled worker.
///
/// Stock arms `auto_release_at = settle + 2 min` unless the worker is retained
/// or kept open; `worker-retain` clears it again. A missing row is not an error.
pub fn set_dispatch_auto_release_at(
    connection: &Connection,
    id: &str,
    at: Option<i64>,
    now: i64,
) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE orchestration_dispatches
         SET auto_release_at = ?2, updated_at = ?3
         WHERE id = ?1",
        params![id, at, now],
    )?;
    Ok(())
}

/// Settled, unkept Dispatches whose auto-release deadline has passed.
pub fn due_auto_releases(connection: &Connection, now: i64) -> rusqlite::Result<Vec<String>> {
    let mut statement = connection.prepare(
        "SELECT id FROM orchestration_dispatches
         WHERE auto_release_at IS NOT NULL AND auto_release_at <= ?1
           AND keep_open = 0
           AND status IN ('completed', 'failed')
           AND terminal_handle IS NOT NULL
         ORDER BY auto_release_at ASC, id ASC",
    )?;
    let rows = statement.query_map([now], |row| row.get(0))?;
    rows.collect()
}

pub fn delete_dispatches(connection: &Connection) -> rusqlite::Result<usize> {
    connection.execute("DELETE FROM orchestration_dispatches", [])
}

fn read_dispatch(row: &rusqlite::Row<'_>) -> rusqlite::Result<DispatchRow> {
    Ok(DispatchRow {
        id: row.get(0)?,
        run_id: row.get(1)?,
        task_id: row.get(2)?,
        status: row.get(3)?,
        assignee_handle: row.get(4)?,
        creator_handle: row.get(5)?,
        worktree_id: row.get(6)?,
        agent: row.get(7)?,
        terminal_handle: row.get(8)?,
        agent_session_id: row.get(9)?,
        keep_open: row.get(10)?,
        outcome: row.get(11)?,
        error: row.get(12)?,
        auto_release_at: row.get(13)?,
        assignee_pane_key: row.get(14)?,
        created_at: row.get(15)?,
        updated_at: row.get(16)?,
    })
}

// ---------------------------------------------------------------------------
// Messages and deliveries
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn insert_message(connection: &Connection, message: &MessageRow) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO orchestration_messages
             (id, run_id, from_handle, to_handle, kind, subject, body, payload, priority,
              thread_id, read, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            message.id,
            message.run_id,
            message.from_handle,
            message.to_handle,
            message.kind,
            message.subject,
            message.body,
            message.payload,
            message.priority,
            message.thread_id,
            message.read,
            message.created_at,
        ],
    )?;
    Ok(())
}

pub fn find_message(connection: &Connection, id: &str) -> rusqlite::Result<Option<MessageRow>> {
    connection
        .query_row(
            "SELECT id, run_id, from_handle, to_handle, kind, subject, body, payload,
                    priority, thread_id, read, created_at
             FROM orchestration_messages WHERE id = ?1",
            [id],
            read_message,
        )
        .optional()
}

/// Messages addressed to one recipient, oldest first.
///
/// `include_read` is used by `--all`; `peek` callers read without marking.
pub fn recipient_messages(
    connection: &Connection,
    recipient: &str,
    include_read: bool,
    only_unread: bool,
    limit: u64,
) -> rusqlite::Result<Vec<MessageRow>> {
    let mut statement = connection.prepare(
        "SELECT id, run_id, from_handle, to_handle, kind, subject, body, payload,
                priority, thread_id, read, created_at
         FROM orchestration_messages
         WHERE to_handle = ?1
           AND (?2 = 1 OR read = 0)
           AND (?3 = 0 OR read = 0)
         ORDER BY created_at ASC, id ASC LIMIT ?4",
    )?;
    let rows = statement.query_map(
        params![recipient, include_read, only_unread, limit as i64],
        read_message,
    )?;
    rows.collect()
}

/// Messages a terminal should see: its own mailbox plus mail addressed to the
/// Run home it is bound to. Run-home mail is stored with no recipient so a
/// coordinator can be replaced without losing the queue.
pub fn terminal_mailbox(
    connection: &Connection,
    recipient: &str,
    include_read: bool,
    only_unread: bool,
    limit: u64,
) -> rusqlite::Result<Vec<MessageRow>> {
    let mut statement = connection.prepare(
        "SELECT id, run_id, from_handle, to_handle, kind, subject, body, payload,
                priority, thread_id, read, created_at
         FROM orchestration_messages
         WHERE (to_handle = ?1
                OR (to_handle IS NULL AND run_id IN
                    (SELECT id FROM orchestration_runs WHERE bound_handle = ?1)))
           AND (?2 = 1 OR read = 0)
           AND (?3 = 0 OR read = 0)
         ORDER BY created_at ASC, id ASC LIMIT ?4",
    )?;
    let rows = statement.query_map(
        params![recipient, include_read, only_unread, limit as i64],
        read_message,
    )?;
    rows.collect()
}

/// Every message in one thread, oldest first. A thread starts at the question
/// itself, so the question's own id is a valid thread id.
pub fn thread_messages(
    connection: &Connection,
    message_id: &str,
) -> rusqlite::Result<Vec<MessageRow>> {
    let mut statement = connection.prepare(
        "SELECT id, run_id, from_handle, to_handle, kind, subject, body, payload,
                priority, thread_id, read, created_at
         FROM orchestration_messages
         WHERE id = ?1 OR thread_id = ?1
         ORDER BY created_at ASC, id ASC",
    )?;
    let rows = statement.query_map([message_id], read_message)?;
    rows.collect()
}

pub fn set_message_thread(
    connection: &Connection,
    id: &str,
    thread_id: &str,
) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE orchestration_messages SET thread_id = ?2 WHERE id = ?1",
        params![id, thread_id],
    )?;
    Ok(())
}

pub fn mark_messages_read(connection: &Connection, ids: &[String]) -> rusqlite::Result<()> {
    for id in ids {
        connection.execute(
            "UPDATE orchestration_messages SET read = 1 WHERE id = ?1",
            [id],
        )?;
        connection.execute(
            "UPDATE orchestration_deliveries SET state = 'acked', acked_at = ?2
             WHERE message_id = ?1 AND acked_at IS NULL",
            params![id, crate::orchestration::now_millis()],
        )?;
    }
    Ok(())
}

pub fn messages_for_run(
    connection: &Connection,
    run: &str,
    limit: u64,
) -> rusqlite::Result<Vec<MessageRow>> {
    let mut statement = connection.prepare(
        "SELECT id, run_id, from_handle, to_handle, kind, subject, body, payload,
                priority, thread_id, read, created_at
         FROM orchestration_messages WHERE run_id = ?1
         ORDER BY created_at DESC, id DESC LIMIT ?2",
    )?;
    let rows = statement.query_map(params![run, limit as i64], read_message)?;
    rows.collect()
}

pub fn has_message_of_type(
    connection: &Connection,
    dispatch_id: &str,
    kind: &str,
) -> rusqlite::Result<bool> {
    let payload_like = format!("%\"dispatchId\":\"{dispatch_id}\"%");
    let count: i64 = connection.query_row(
        "SELECT COUNT(*) FROM orchestration_messages
         WHERE kind = ?1 AND (payload LIKE ?2 OR body LIKE ?2)",
        params![kind, payload_like],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// The stored report message for a Dispatch, newest first.
///
/// A duplicate `worker_done` answers with the original message, as stock does,
/// so the CLI formatter can print a `messageId` instead of crashing on a
/// receipt that has neither `message`, `relay` nor `messages`.
pub fn latest_worker_done_message(
    connection: &Connection,
    dispatch_id: &str,
) -> rusqlite::Result<Option<MessageRow>> {
    let payload_like = format!("%\"dispatchId\":\"{dispatch_id}\"%");
    connection
        .query_row(
            "SELECT id, run_id, from_handle, to_handle, kind, subject, body, payload,
                    priority, thread_id, read, created_at
             FROM orchestration_messages
             WHERE kind = 'worker_done' AND (payload LIKE ?1 OR body LIKE ?1)
             ORDER BY created_at DESC, id DESC LIMIT 1",
            [payload_like],
            read_message,
        )
        .optional()
}

pub fn delete_messages(connection: &Connection) -> rusqlite::Result<usize> {
    connection.execute("DELETE FROM orchestration_deliveries", [])?;
    connection.execute("DELETE FROM orchestration_messages", [])
}

/// True when a worker has a question that nobody has answered yet.
///
/// An idle agent waiting on an open `ask` is not a worker that gave up; stock
/// never escalates a dispatch while its question is unanswered.
pub fn has_pending_question(connection: &Connection, from_handle: &str) -> rusqlite::Result<bool> {
    let count: i64 = connection.query_row(
        "SELECT COUNT(*) FROM orchestration_messages question
         WHERE question.kind = 'question' AND question.from_handle = ?1
           AND NOT EXISTS (
               SELECT 1 FROM orchestration_messages reply
               WHERE reply.thread_id = question.id AND reply.kind = 'reply'
           )",
        [from_handle],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

pub fn insert_delivery(
    connection: &Connection,
    id: &str,
    message_id: &str,
    run_id: Option<&str>,
    terminal: Option<&str>,
    now: i64,
) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO orchestration_deliveries
             (id, message_id, run_id, terminal_handle, state, created_at)
         VALUES (?1, ?2, ?3, ?4, 'ready', ?5)",
        params![id, message_id, run_id, terminal, now],
    )?;
    Ok(())
}

fn read_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<MessageRow> {
    Ok(MessageRow {
        id: row.get(0)?,
        run_id: row.get(1)?,
        from_handle: row.get(2)?,
        to_handle: row.get(3)?,
        kind: row.get(4)?,
        subject: row.get(5)?,
        body: row.get(6)?,
        payload: row.get(7)?,
        priority: row.get(8)?,
        thread_id: row.get(9)?,
        read: row.get(10)?,
        created_at: row.get(11)?,
    })
}

// ---------------------------------------------------------------------------
// Decision gates
// ---------------------------------------------------------------------------

pub fn insert_gate(connection: &Connection, gate: &GateRow) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO orchestration_gates
             (id, run_id, task_id, question, options, status, resolution, created_by,
              resolved_by, created_at, resolved_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            gate.id,
            gate.run_id,
            gate.task_id,
            gate.question,
            gate.options,
            gate.status,
            gate.resolution,
            gate.created_by,
            gate.resolved_by,
            gate.created_at,
            gate.resolved_at,
        ],
    )?;
    Ok(())
}

pub fn find_gate(connection: &Connection, id: &str) -> rusqlite::Result<Option<GateRow>> {
    connection
        .query_row(
            "SELECT id, run_id, task_id, question, options, status, resolution, created_by,
                    resolved_by, created_at, resolved_at
             FROM orchestration_gates WHERE id = ?1",
            [id],
            read_gate,
        )
        .optional()
}

pub fn list_gates(
    connection: &Connection,
    run: Option<&str>,
    task: Option<&str>,
    status: Option<&str>,
) -> rusqlite::Result<Vec<GateRow>> {
    let mut statement = connection.prepare(
        "SELECT id, run_id, task_id, question, options, status, resolution, created_by,
                resolved_by, created_at, resolved_at
         FROM orchestration_gates
         WHERE (?1 IS NULL OR run_id = ?1) AND (?2 IS NULL OR task_id = ?2)
           AND (?3 IS NULL OR status = ?3)
         ORDER BY created_at ASC, id ASC",
    )?;
    let rows = statement.query_map(params![run, task, status], read_gate)?;
    rows.collect()
}

pub fn resolve_gate(
    connection: &Connection,
    id: &str,
    resolution: &str,
    resolved_by: Option<&str>,
    now: i64,
) -> rusqlite::Result<bool> {
    let changed = connection.execute(
        "UPDATE orchestration_gates
         SET status = 'resolved', resolution = ?2, resolved_by = ?3, resolved_at = ?4
         WHERE id = ?1 AND status = 'open'",
        params![id, resolution, resolved_by, now],
    )?;
    Ok(changed > 0)
}

pub fn delete_gates(connection: &Connection) -> rusqlite::Result<usize> {
    connection.execute("DELETE FROM orchestration_gates", [])
}

fn read_gate(row: &rusqlite::Row<'_>) -> rusqlite::Result<GateRow> {
    Ok(GateRow {
        id: row.get(0)?,
        run_id: row.get(1)?,
        task_id: row.get(2)?,
        question: row.get(3)?,
        options: row.get(4)?,
        status: row.get(5)?,
        resolution: row.get(6)?,
        created_by: row.get(7)?,
        resolved_by: row.get(8)?,
        created_at: row.get(9)?,
        resolved_at: row.get(10)?,
    })
}

// ---------------------------------------------------------------------------
// Idempotency requests
// ---------------------------------------------------------------------------

pub fn find_request(
    connection: &Connection,
    request_id: &str,
) -> rusqlite::Result<Option<RequestRow>> {
    connection
        .query_row(
            "SELECT request_id, method, state, result, error, dispatch_id, params_hash
             FROM orchestration_requests WHERE request_id = ?1",
            [request_id],
            |row| {
                Ok(RequestRow {
                    request_id: row.get(0)?,
                    method: row.get(1)?,
                    state: row.get(2)?,
                    result: row.get(3)?,
                    error: row.get(4)?,
                    dispatch_id: row.get(5)?,
                    params_hash: row.get(6)?,
                })
            },
        )
        .optional()
}

pub fn begin_request(
    connection: &Connection,
    request_id: &str,
    method: &str,
    params_hash: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    prune_requests(connection, now.saturating_sub(REQUEST_TTL_MS))?;
    let changed = connection.execute(
        "INSERT OR IGNORE INTO orchestration_requests
             (request_id, method, state, params_hash, created_at, updated_at)
         VALUES (?1, ?2, 'pending', ?3, ?4, ?4)",
        params![request_id, method, params_hash, now],
    )?;
    Ok(changed > 0)
}

/// Drop settled receipts older than `older_than_ms` milliseconds.
///
/// A pending receipt is never pruned: another caller may still be applying it,
/// and dropping it would let the same request id run twice.
pub fn prune_requests(connection: &Connection, older_than_ms: i64) -> rusqlite::Result<usize> {
    connection.execute(
        "DELETE FROM orchestration_requests
         WHERE state IN ('completed', 'failed') AND updated_at < ?1",
        [older_than_ms],
    )
}

pub fn finish_request(
    connection: &Connection,
    request_id: &str,
    result: Option<&str>,
    error: Option<&str>,
    dispatch_id: Option<&str>,
    now: i64,
) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE orchestration_requests
         SET state = ?2, result = COALESCE(?3, result), error = COALESCE(?4, error),
             dispatch_id = COALESCE(?5, dispatch_id), updated_at = ?6
         WHERE request_id = ?1",
        params![
            request_id,
            if error.is_some() {
                "failed"
            } else {
                "completed"
            },
            result,
            error,
            dispatch_id,
            now,
        ],
    )?;
    Ok(())
}

pub fn delete_request(connection: &Connection, request_id: &str) -> rusqlite::Result<()> {
    connection.execute(
        "DELETE FROM orchestration_requests WHERE request_id = ?1",
        [request_id],
    )?;
    Ok(())
}

/// Milliseconds since the Unix epoch, used for row timestamps.
pub(crate) fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Store::open_in(dir.path()).expect("open store");
        (dir, store)
    }

    #[test]
    fn a_settled_receipt_keeps_its_result_when_finished_again() {
        let (_dir, store) = store();
        let connection = store.connection();
        assert!(begin_request(connection, "req-1", "orchestration.runCreate", "h", 1).unwrap());
        finish_request(
            connection,
            "req-1",
            Some(r#"{"runId":"run_1"}"#),
            None,
            Some("dispatch_1"),
            2,
        )
        .unwrap();
        // The dispatch-id pass after the handler must not erase the result.
        finish_request(connection, "req-1", None, None, None, 3).unwrap();
        let row = find_request(connection, "req-1").unwrap().expect("stored");
        assert_eq!(row.state, "completed");
        assert_eq!(row.result.as_deref(), Some(r#"{"runId":"run_1"}"#));
        assert_eq!(row.dispatch_id.as_deref(), Some("dispatch_1"));
    }

    #[test]
    fn pruning_drops_old_settled_receipts_but_never_a_pending_one() {
        let (_dir, store) = store();
        let connection = store.connection();
        assert!(begin_request(connection, "done", "orchestration.taskCreate", "h", 1).unwrap());
        finish_request(connection, "done", Some("{}"), None, None, 1).unwrap();
        assert!(begin_request(connection, "pending", "orchestration.taskCreate", "h", 1).unwrap());

        let removed = prune_requests(connection, 1 + REQUEST_TTL_MS + 1).unwrap();
        assert_eq!(removed, 1, "only the settled receipt is old enough");
        assert!(find_request(connection, "done").unwrap().is_none());
        assert!(find_request(connection, "pending").unwrap().is_some());
    }

    #[test]
    fn a_request_id_is_claimed_once() {
        let (_dir, store) = store();
        let connection = store.connection();
        assert!(begin_request(connection, "req-1", "orchestration.send", "h", 1).unwrap());
        assert!(!begin_request(connection, "req-1", "orchestration.send", "h", 2).unwrap());
    }
}
