//! SQLite storage for the orca-rs runtime.
//!
//! OR-02 only needs the schema skeleton: a database file, a versioned migration
//! runner and one initial migration. Later tickets add the repos, worktrees,
//! agents and orchestration tables as new numbered migrations.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use rusqlite::Connection;

/// Name of the database file inside the runtime's data directory.
pub const DB_FILE_NAME: &str = "orca-store.sqlite3";

/// One forward migration, identified by the `PRAGMA user_version` it installs.
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    pub version: i64,
    pub name: &'static str,
    pub sql: &'static str,
}

/// Every migration, oldest first. Versions must be contiguous and ascending.
pub const MIGRATIONS: &[Migration] = &[Migration {
    version: 1,
    name: "0001_initial",
    sql: "CREATE TABLE runtime_meta (
              key   TEXT PRIMARY KEY,
              value TEXT NOT NULL
          ) STRICT;",
}];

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
/// own transaction.
pub fn migrate(connection: &mut Connection) -> rusqlite::Result<()> {
    for migration in MIGRATIONS {
        let current: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if migration.version <= current {
            continue;
        }
        let transaction = connection.transaction()?;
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
        assert_eq!(store.schema_version()?, 1);
        assert!(store.path().is_file());

        // A second open is a no-op, not a re-run.
        drop(store);
        let reopened = Store::open_in(dir.path())?;
        assert_eq!(reopened.schema_version()?, 1);

        let table: String = reopened.connection().query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'runtime_meta'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(table, "runtime_meta");
        Ok(())
    }

    #[test]
    fn migration_versions_are_contiguous() {
        for (index, migration) in MIGRATIONS.iter().enumerate() {
            assert_eq!(migration.version, index as i64 + 1);
        }
    }
}
