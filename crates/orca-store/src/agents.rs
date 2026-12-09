//! Rows and queries for agent sessions and their hook events.
//!
//! An agent session is the durable half of an agent terminal: the orca session
//! id the CLI lists, the terminal that hosts it, the agent kind, and the status
//! the runtime derives from hook events. The PTY itself lives in `orca-ptyd`;
//! this row is what lets a restarted runtime find the same session again.

use rusqlite::{params, Connection, OptionalExtension, Row};

/// A session as the runtime stores it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSessionRow {
    pub id: String,
    pub terminal_handle: String,
    pub worktree_id: String,
    /// `claude`, `codex` or `opencode`.
    pub agent: String,
    /// Always `terminal` in Phase 1; chat is OR-11.
    pub kind: String,
    pub name: Option<String>,
    /// `starting`, `working`, `waiting`, `idle`, `done` or `exited`.
    pub status: String,
    /// The per-session hook token. Never leaves the runtime except in the
    /// agent's own environment.
    pub launch_token: String,
    pub provider_session_id: Option<String>,
    pub transcript_path: Option<String>,
    /// The `--retry-launch` id, for `agent.launchReplay`.
    pub operation_id: Option<String>,
    pub last_assistant_message: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// The fields required to insert a session.
#[derive(Debug, Clone)]
pub struct NewAgentSession<'a> {
    pub id: &'a str,
    pub terminal_handle: &'a str,
    pub worktree_id: &'a str,
    pub agent: &'a str,
    pub name: Option<&'a str>,
    pub status: &'a str,
    pub launch_token: &'a str,
    pub operation_id: Option<&'a str>,
    pub created_at: i64,
}

/// One recorded hook event, and any message text it carried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentEventRow {
    pub event: String,
    pub role: Option<String>,
    pub text: Option<String>,
    pub payload: String,
    pub created_at: i64,
}

const COLUMNS: &str = "id, terminal_handle, worktree_id, agent, kind, name, status, launch_token, \
     provider_session_id, transcript_path, operation_id, last_assistant_message, created_at, updated_at";

fn from_row(row: &Row<'_>) -> rusqlite::Result<AgentSessionRow> {
    Ok(AgentSessionRow {
        id: row.get(0)?,
        terminal_handle: row.get(1)?,
        worktree_id: row.get(2)?,
        agent: row.get(3)?,
        kind: row.get(4)?,
        name: row.get(5)?,
        status: row.get(6)?,
        launch_token: row.get(7)?,
        provider_session_id: row.get(8)?,
        transcript_path: row.get(9)?,
        operation_id: row.get(10)?,
        last_assistant_message: row.get(11)?,
        created_at: row.get(12)?,
        updated_at: row.get(13)?,
    })
}

pub fn insert(
    connection: &Connection,
    new: &NewAgentSession<'_>,
) -> rusqlite::Result<AgentSessionRow> {
    connection.execute(
        "INSERT INTO agent_sessions (
             id, terminal_handle, worktree_id, agent, kind, name, status,
             launch_token, provider_session_id, transcript_path, operation_id,
             last_assistant_message, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, 'terminal', ?5, ?6, ?7, NULL, NULL, ?8, NULL, ?9, ?9)",
        params![
            new.id,
            new.terminal_handle,
            new.worktree_id,
            new.agent,
            new.name,
            new.status,
            new.launch_token,
            new.operation_id,
            new.created_at,
        ],
    )?;
    find(connection, new.id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)
}

pub fn find(connection: &Connection, id: &str) -> rusqlite::Result<Option<AgentSessionRow>> {
    let sql = format!("SELECT {COLUMNS} FROM agent_sessions WHERE id = ?1");
    connection.query_row(&sql, [id], from_row).optional()
}

/// The session hosted by a terminal, for `terminal wait --for tui-idle`.
pub fn find_by_terminal(
    connection: &Connection,
    terminal_handle: &str,
) -> rusqlite::Result<Option<AgentSessionRow>> {
    let sql = format!("SELECT {COLUMNS} FROM agent_sessions WHERE terminal_handle = ?1");
    connection
        .query_row(&sql, [terminal_handle], from_row)
        .optional()
}

/// The session a retry names, for `agent.launchReplay`.
pub fn find_by_operation(
    connection: &Connection,
    operation_id: &str,
) -> rusqlite::Result<Option<AgentSessionRow>> {
    let sql = format!("SELECT {COLUMNS} FROM agent_sessions WHERE operation_id = ?1");
    connection
        .query_row(&sql, [operation_id], from_row)
        .optional()
}

/// Every session, oldest first, optionally limited to one worktree and status.
pub fn list(
    connection: &Connection,
    worktree_id: Option<&str>,
    status: Option<&str>,
) -> rusqlite::Result<Vec<AgentSessionRow>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM agent_sessions
         WHERE (?1 IS NULL OR worktree_id = ?1) AND (?2 IS NULL OR status = ?2)
         ORDER BY created_at, id"
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(params![worktree_id, status], from_row)?;
    rows.collect()
}

pub fn set_status(
    connection: &Connection,
    id: &str,
    status: &str,
    updated_at: i64,
) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE agent_sessions SET status = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, status, updated_at],
    )?;
    Ok(())
}

pub fn set_name(
    connection: &Connection,
    id: &str,
    name: Option<&str>,
    updated_at: i64,
) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE agent_sessions SET name = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, name, updated_at],
    )?;
    Ok(())
}

pub fn set_provider(
    connection: &Connection,
    id: &str,
    provider_session_id: &str,
    transcript_path: Option<&str>,
    updated_at: i64,
) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE agent_sessions
         SET provider_session_id = ?2, transcript_path = ?3, updated_at = ?4
         WHERE id = ?1",
        params![id, provider_session_id, transcript_path, updated_at],
    )?;
    Ok(())
}

pub fn set_last_assistant_message(
    connection: &Connection,
    id: &str,
    message: Option<&str>,
    updated_at: i64,
) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE agent_sessions SET last_assistant_message = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, message, updated_at],
    )?;
    Ok(())
}

pub fn append_event(
    connection: &Connection,
    session_id: &str,
    event: &AgentEventRow,
) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO agent_events (session_id, event, role, text, payload, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            session_id,
            event.event,
            event.role,
            event.text,
            event.payload,
            event.created_at
        ],
    )?;
    Ok(())
}

/// Whether any hook event has been recorded for a session. `tui-idle` uses it
/// to tell "no hooks wired yet" from "hooks working".
pub fn has_events(connection: &Connection, session_id: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_events WHERE session_id = ?1)",
        [session_id],
        |row| row.get(0),
    )
}

/// The most recent message-bearing events, oldest first, capped at `limit`.
pub fn recent_messages(
    connection: &Connection,
    session_id: &str,
    limit: usize,
) -> rusqlite::Result<Vec<AgentEventRow>> {
    let mut statement = connection.prepare(
        "SELECT event, role, text, payload, created_at FROM agent_events
         WHERE session_id = ?1 AND role IS NOT NULL AND text IS NOT NULL
         ORDER BY id DESC LIMIT ?2",
    )?;
    let rows = statement.query_map(params![session_id, limit as i64], |row| {
        Ok(AgentEventRow {
            event: row.get(0)?,
            role: row.get(1)?,
            text: row.get(2)?,
            payload: row.get(3)?,
            created_at: row.get(4)?,
        })
    })?;
    let mut messages = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    messages.reverse();
    Ok(messages)
}
