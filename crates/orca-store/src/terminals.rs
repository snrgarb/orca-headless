//! Rows and queries for the `terminals` table.
//!
//! A row is the durable half of a terminal: the stable `handle` the CLI uses,
//! its worktree, its titles, and the `pty_id`/pid of the daemon process that
//! owns the PTY. The PTY itself lives in `orca-ptyd`, so these rows are what
//! lets a restarted runtime reattach to the same child.

use rusqlite::{params, Connection, OptionalExtension, Row};

/// A terminal as the runtime stores it. Live state (scrollback, exit) lives in
/// the PTY daemon; `status`, `exit_code` and `exit_signal` are a cache of the
/// last observation, refreshed whenever a handler looks at the PTY.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalRow {
    pub handle: String,
    /// The owning worktree, or `None` for a terminal created without one.
    pub worktree_id: Option<String>,
    /// A stable per-terminal pane identity, injected as `ORCA_PANE_KEY`.
    pub pane_key: String,
    pub title: Option<String>,
    pub pane_title: Option<String>,
    /// The `orca-ptyd` PTY id, once the PTY exists.
    pub pty_id: Option<String>,
    /// The PTY child process id, once the PTY exists.
    pub child_pid: Option<u32>,
    /// `running` or `exited`.
    pub status: String,
    pub exit_code: Option<i32>,
    pub exit_signal: Option<i32>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// The fields required to insert a terminal.
#[derive(Debug, Clone)]
pub struct NewTerminal<'a> {
    pub handle: &'a str,
    pub worktree_id: Option<&'a str>,
    pub pane_key: &'a str,
    pub title: Option<&'a str>,
    pub created_at: i64,
}

const COLUMNS: &str = "handle, worktree_id, pane_key, title, pane_title, pty_id, child_pid, \
     status, exit_code, exit_signal, created_at, updated_at";

fn from_row(row: &Row<'_>) -> rusqlite::Result<TerminalRow> {
    Ok(TerminalRow {
        handle: row.get(0)?,
        worktree_id: row.get(1)?,
        pane_key: row.get(2)?,
        title: row.get(3)?,
        pane_title: row.get(4)?,
        pty_id: row.get(5)?,
        child_pid: row.get(6)?,
        status: row.get(7)?,
        exit_code: row.get(8)?,
        exit_signal: row.get(9)?,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
    })
}

pub fn insert(connection: &Connection, new: &NewTerminal<'_>) -> rusqlite::Result<TerminalRow> {
    connection.execute(
        "INSERT INTO terminals (
             handle, worktree_id, pane_key, title, pane_title, pty_id, child_pid,
             status, exit_code, exit_signal, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, NULL, NULL, NULL, 'running', NULL, NULL, ?5, ?5)",
        params![
            new.handle,
            new.worktree_id,
            new.pane_key,
            new.title,
            new.created_at
        ],
    )?;
    find(connection, new.handle)?.ok_or(rusqlite::Error::QueryReturnedNoRows)
}

pub fn find(connection: &Connection, handle: &str) -> rusqlite::Result<Option<TerminalRow>> {
    let sql = format!("SELECT {COLUMNS} FROM terminals WHERE handle = ?1");
    connection.query_row(&sql, [handle], from_row).optional()
}

/// The terminal a pane key belongs to, for `terminal.resolvePane`.
pub fn find_by_pane_key(
    connection: &Connection,
    pane_key: &str,
) -> rusqlite::Result<Option<TerminalRow>> {
    let sql = format!("SELECT {COLUMNS} FROM terminals WHERE pane_key = ?1");
    connection.query_row(&sql, [pane_key], from_row).optional()
}

/// Every terminal, oldest first, optionally limited to one worktree.
pub fn list(
    connection: &Connection,
    worktree_id: Option<&str>,
) -> rusqlite::Result<Vec<TerminalRow>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM terminals
         WHERE (?1 IS NULL OR worktree_id = ?1) ORDER BY created_at, handle"
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map([worktree_id], from_row)?;
    rows.collect()
}

/// Record the PTY a terminal was created on.
pub fn set_pty(
    connection: &Connection,
    handle: &str,
    pty_id: &str,
    child_pid: u32,
    updated_at: i64,
) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE terminals SET pty_id = ?2, child_pid = ?3, status = 'running', updated_at = ?4
         WHERE handle = ?1",
        params![handle, pty_id, child_pid, updated_at],
    )?;
    Ok(())
}

/// Cache an observed exit. Passing `None` for both clears them, which is what a
/// reattach to a still-running PTY does.
pub fn set_exit(
    connection: &Connection,
    handle: &str,
    status: &str,
    code: Option<i32>,
    signal: Option<i32>,
    updated_at: i64,
) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE terminals SET status = ?2, exit_code = ?3, exit_signal = ?4, updated_at = ?5
         WHERE handle = ?1",
        params![handle, status, code, signal, updated_at],
    )?;
    Ok(())
}

/// Clear the PTY reference of a terminal whose PTY is gone (daemon restarted).
pub fn forget_pty(connection: &Connection, handle: &str, updated_at: i64) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE terminals SET pty_id = NULL, child_pid = NULL, status = 'exited',
             exit_code = NULL, exit_signal = NULL, updated_at = ?2
         WHERE handle = ?1",
        params![handle, updated_at],
    )?;
    Ok(())
}

/// Forget every PTY reference after a daemon restart: the PTYs are gone, so no
/// row may keep pointing at an id the new daemon does not know.
pub fn forget_all_ptys(connection: &Connection, updated_at: i64) -> rusqlite::Result<usize> {
    connection.execute(
        "UPDATE terminals SET pty_id = NULL, child_pid = NULL, status = 'exited',
             exit_code = NULL, exit_signal = NULL, updated_at = ?1
         WHERE pty_id IS NOT NULL",
        [updated_at],
    )
}

/// Set the tab title; `None` clears it.
pub fn set_title(
    connection: &Connection,
    handle: &str,
    title: Option<&str>,
    updated_at: i64,
) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE terminals SET title = ?2, updated_at = ?3 WHERE handle = ?1",
        params![handle, title, updated_at],
    )?;
    Ok(())
}

/// Set the pane title; `None` clears it.
pub fn set_pane_title(
    connection: &Connection,
    handle: &str,
    title: Option<&str>,
    updated_at: i64,
) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE terminals SET pane_title = ?2, updated_at = ?3 WHERE handle = ?1",
        params![handle, title, updated_at],
    )?;
    Ok(())
}

/// Remove one terminal row; returns whether a row was removed.
pub fn delete(connection: &Connection, handle: &str) -> rusqlite::Result<bool> {
    let removed = connection.execute("DELETE FROM terminals WHERE handle = ?1", [handle])?;
    Ok(removed > 0)
}

/// Remove every terminal row of one worktree, returning their handles.
pub fn delete_in_worktree(
    connection: &Connection,
    worktree_id: &str,
) -> rusqlite::Result<Vec<String>> {
    let handles = {
        let mut statement =
            connection.prepare("SELECT handle FROM terminals WHERE worktree_id = ?1")?;
        let rows = statement.query_map([worktree_id], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<String>>>()?
    };
    connection.execute(
        "DELETE FROM terminals WHERE worktree_id = ?1",
        [worktree_id],
    )?;
    Ok(handles)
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
    fn insert_and_find_round_trip() {
        let (_dir, store) = store();
        let connection = store.connection();
        let row = insert(
            connection,
            &NewTerminal {
                handle: "term_1",
                worktree_id: None,
                pane_key: "pane-1",
                title: Some("hello"),
                created_at: 10,
            },
        )
        .expect("insert");
        assert_eq!(row.status, "running");
        assert_eq!(row.title.as_deref(), Some("hello"));
        assert_eq!(find(connection, "term_1").expect("find"), Some(row.clone()));

        set_pty(connection, "term_1", "p-1", 4242, 11).expect("set pty");
        let row = find(connection, "term_1").expect("find").expect("row");
        assert_eq!(row.pty_id.as_deref(), Some("p-1"));
        assert_eq!(row.child_pid, Some(4242));

        set_exit(connection, "term_1", "exited", Some(0), None, 12).expect("set exit");
        let row = find(connection, "term_1").expect("find").expect("row");
        assert_eq!(row.status, "exited");
        assert_eq!(row.exit_code, Some(0));

        forget_pty(connection, "term_1", 13).expect("forget");
        let row = find(connection, "term_1").expect("find").expect("row");
        assert!(row.pty_id.is_none());
        assert_eq!(row.status, "exited");

        assert!(delete(connection, "term_1").expect("delete"));
        assert!(!delete(connection, "term_1").expect("delete again"));
    }

    #[test]
    fn titles_can_be_set_and_cleared() {
        let (_dir, store) = store();
        let connection = store.connection();
        insert(
            connection,
            &NewTerminal {
                handle: "term_2",
                worktree_id: None,
                pane_key: "pane-2",
                title: None,
                created_at: 1,
            },
        )
        .expect("insert");
        set_title(connection, "term_2", Some("tab"), 2).expect("title");
        set_pane_title(connection, "term_2", Some("pane"), 3).expect("pane title");
        let row = find(connection, "term_2").expect("find").expect("row");
        assert_eq!(row.title.as_deref(), Some("tab"));
        assert_eq!(row.pane_title.as_deref(), Some("pane"));

        set_title(connection, "term_2", None, 4).expect("clear title");
        set_pane_title(connection, "term_2", None, 5).expect("clear pane title");
        let row = find(connection, "term_2").expect("find").expect("row");
        assert!(row.title.is_none());
        assert!(row.pane_title.is_none());
    }

    #[test]
    fn a_removed_worktree_keeps_its_terminals_but_drops_the_link() {
        let (_dir, store) = store();
        let connection = store.connection();
        connection
            .execute(
                "INSERT INTO repos (id, name, path, kind, created_at)
                 VALUES ('repo-1', 'r', '/tmp/repo-1', 'git', 1)",
                [],
            )
            .expect("repo");
        connection
            .execute(
                "INSERT INTO worktrees (id, repo_id, name, path, branch, identity_key, created_at)
                 VALUES ('wt-1', 'repo-1', 'main', '/tmp/wt-1', 'main', 'k', 1)",
                [],
            )
            .expect("worktree");
        insert(
            connection,
            &NewTerminal {
                handle: "term_3",
                worktree_id: Some("wt-1"),
                pane_key: "pane-3",
                title: None,
                created_at: 2,
            },
        )
        .expect("insert");
        connection
            .execute("DELETE FROM worktrees WHERE id = 'wt-1'", [])
            .expect("delete worktree");
        let row = find(connection, "term_3").expect("find").expect("row");
        assert!(row.worktree_id.is_none());
    }

    #[test]
    fn listing_filters_by_worktree() {
        let (_dir, store) = store();
        let connection = store.connection();
        connection
            .execute_batch(
                "INSERT INTO repos (id, name, path, kind, created_at) VALUES
                     ('repo-1', 'r1', '/tmp/repo-1', 'git', 1),
                     ('repo-2', 'r2', '/tmp/repo-2', 'git', 1);
                 INSERT INTO worktrees
                     (id, repo_id, name, path, branch, identity_key, created_at) VALUES
                     ('wt-1', 'repo-1', 'one', '/tmp/repo-1/one', 'one', 'k1', 1),
                     ('wt-2', 'repo-2', 'two', '/tmp/repo-2/two', 'two', 'k2', 1);",
            )
            .expect("seed");
        for (handle, worktree, created) in [
            ("term_a", Some("wt-1"), 1),
            ("term_b", Some("wt-2"), 2),
            ("term_c", None, 3),
        ] {
            insert(
                connection,
                &NewTerminal {
                    handle,
                    worktree_id: worktree,
                    pane_key: handle,
                    title: None,
                    created_at: created,
                },
            )
            .expect("insert");
        }
        let all = list(connection, None).expect("list");
        assert_eq!(all.len(), 3);
        let one = list(connection, Some("wt-1")).expect("list");
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].handle, "term_a");
    }
}
