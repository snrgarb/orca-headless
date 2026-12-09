//! SQLite storage for the orca-rs runtime.
//!
//! OR-02 only needs the schema skeleton: a database file, a versioned migration
//! runner and one initial migration. Later tickets add the repos, worktrees,
//! agents and orchestration tables as new numbered migrations.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::Connection;

// The `Connection` a handler opens belongs to this crate's API, so callers
// should name the same `rusqlite` version without adding it themselves.
pub use rusqlite;

pub mod agents;
pub mod repos;
pub mod terminals;
pub mod worktrees;

/// Name of the database file inside the runtime's data directory.
pub const DB_FILE_NAME: &str = "orca-store.sqlite3";

/// How long a connection waits for another writer before failing.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// One forward migration, identified by the `PRAGMA user_version` it installs.
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    pub version: i64,
    pub name: &'static str,
    pub sql: &'static str,
}

/// Every migration, oldest first. Versions must be contiguous and ascending.
pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "0001_initial",
        sql: "CREATE TABLE runtime_meta (
                  key   TEXT PRIMARY KEY,
                  value TEXT NOT NULL
              ) STRICT;",
    },
    Migration {
        version: 2,
        name: "0002_repos_and_worktrees",
        sql: "CREATE TABLE repos (
                  id                           TEXT PRIMARY KEY,
                  name                         TEXT NOT NULL,
                  path                         TEXT NOT NULL UNIQUE,
                  kind                         TEXT NOT NULL,
                  base_ref                     TEXT,
                  hidden_at                    INTEGER,
                  external_worktree_visibility TEXT,
                  browser_profile_id           TEXT,
                  created_at                   INTEGER NOT NULL
              ) STRICT;

              CREATE TABLE worktrees (
                  id                 TEXT PRIMARY KEY,
                  repo_id            TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
                  name               TEXT NOT NULL,
                  display_name       TEXT,
                  path               TEXT NOT NULL,
                  branch             TEXT NOT NULL,
                  identity_key       TEXT NOT NULL,
                  parent_worktree_id TEXT REFERENCES worktrees(id) ON DELETE SET NULL,
                  active             INTEGER NOT NULL DEFAULT 0,
                  created_at         INTEGER NOT NULL,
                  UNIQUE (repo_id, name),
                  UNIQUE (repo_id, path),
                  UNIQUE (repo_id, branch)
              ) STRICT;

              CREATE INDEX worktrees_repo ON worktrees(repo_id);
              CREATE INDEX worktrees_parent ON worktrees(parent_worktree_id);",
    },
    Migration {
        version: 3,
        name: "0003_terminals",
        sql: "CREATE TABLE terminals (
                  handle      TEXT PRIMARY KEY,
                  worktree_id TEXT REFERENCES worktrees(id) ON DELETE SET NULL,
                  pane_key    TEXT NOT NULL,
                  title       TEXT,
                  pane_title  TEXT,
                  pty_id      TEXT,
                  child_pid   INTEGER,
                  status      TEXT NOT NULL,
                  exit_code   INTEGER,
                  exit_signal INTEGER,
                  created_at  INTEGER NOT NULL,
                  updated_at  INTEGER NOT NULL
              ) STRICT;

              CREATE INDEX terminals_worktree ON terminals(worktree_id);",
    },
    Migration {
        version: 4,
        name: "0004_agent_sessions",
        sql: "CREATE TABLE agent_sessions (
                  id                      TEXT PRIMARY KEY,
                  terminal_handle         TEXT NOT NULL UNIQUE
                                          REFERENCES terminals(handle) ON DELETE CASCADE,
                  worktree_id             TEXT NOT NULL
                                          REFERENCES worktrees(id) ON DELETE CASCADE,
                  agent                   TEXT NOT NULL,
                  kind                    TEXT NOT NULL DEFAULT 'terminal',
                  name                    TEXT,
                  status                  TEXT NOT NULL,
                  launch_token            TEXT NOT NULL UNIQUE,
                  provider_session_id     TEXT,
                  transcript_path         TEXT,
                  operation_id            TEXT UNIQUE,
                  last_assistant_message  TEXT,
                  created_at              INTEGER NOT NULL,
                  updated_at              INTEGER NOT NULL
              ) STRICT;

              CREATE INDEX agent_sessions_worktree ON agent_sessions(worktree_id);
              CREATE INDEX agent_sessions_status ON agent_sessions(status);

              CREATE TABLE agent_events (
                  id         INTEGER PRIMARY KEY AUTOINCREMENT,
                  session_id TEXT NOT NULL
                             REFERENCES agent_sessions(id) ON DELETE CASCADE,
                  event      TEXT NOT NULL,
                  role       TEXT,
                  text       TEXT,
                  payload    TEXT NOT NULL,
                  created_at INTEGER NOT NULL
              ) STRICT;

              CREATE INDEX agent_events_session ON agent_events(session_id, id);",
    },
];

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// An open store. The connection is kept so later tickets can reuse it.
pub struct Store {
    connection: Connection,
    path: PathBuf,
}

impl Store {
    /// Open (creating if needed) the database inside `data_dir` and bring its
    /// schema up to date.
    pub fn open_in(data_dir: &Path) -> Result<Self, StoreError> {
        let path = data_dir.join(DB_FILE_NAME);
        let mut connection = Connection::open(&path)?;
        // The data dir is already private, but keep the database's own mode
        // explicit as well.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        // Handlers open their own short-lived connection per request; give a
        // concurrent writer a chance to finish instead of failing with BUSY.
        connection.busy_timeout(BUSY_TIMEOUT)?;
        connection.pragma_update(None, "foreign_keys", true)?;
        migrate(&mut connection)?;
        Ok(Self { connection, path })
    }

    /// The schema version currently installed.
    pub fn schema_version(&self) -> rusqlite::Result<i64> {
        self.connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The underlying connection, for method families added by later tickets.
    pub fn connection(&self) -> &Connection {
        &self.connection
    }
}

/// Apply every migration newer than the database's `user_version`, each in its
/// own immediate transaction.
///
/// The version is read inside the transaction so two processes opening a fresh
/// store at the same time cannot both apply the same migration.
pub fn migrate(connection: &mut Connection) -> rusqlite::Result<()> {
    for migration in MIGRATIONS {
        let transaction =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: i64 =
            transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if migration.version <= current {
            continue;
        }
        transaction.execute_batch(migration.sql)?;
        transaction.pragma_update(None, "user_version", migration.version)?;
        transaction.commit()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_applies_the_initial_migration_once() -> Result<(), StoreError> {
        let dir = tempfile::tempdir()?;
        let store = Store::open_in(dir.path())?;
        assert_eq!(store.schema_version()?, 4);
        assert!(store.path().is_file());

        // A second open is a no-op, not a re-run.
        drop(store);
        let reopened = Store::open_in(dir.path())?;
        assert_eq!(reopened.schema_version()?, 4);

        for table in [
            "runtime_meta",
            "repos",
            "worktrees",
            "terminals",
            "agent_sessions",
            "agent_events",
        ] {
            let name: String = reopened.connection().query_row(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [table],
                |row| row.get(0),
            )?;
            assert_eq!(name, table);
        }
        Ok(())
    }

    #[test]
    fn migration_versions_are_contiguous() {
        for (index, migration) in MIGRATIONS.iter().enumerate() {
            assert_eq!(migration.version, index as i64 + 1);
        }
    }

    #[test]
    fn concurrent_first_opens_apply_the_migration_once() {
        let dir = tempfile::tempdir().expect("temp dir");
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let path = dir.path().to_path_buf();
                std::thread::spawn(move || {
                    Store::open_in(&path).map(|store| store.schema_version())
                })
            })
            .collect();
        for handle in handles {
            let version = handle.join().expect("thread joined").expect("open store");
            assert_eq!(version.expect("schema version"), 4);
        }
    }
}
