//! Rows and queries for the `repos` table.
//!
//! The store keeps plain data; the runtime turns rows into the JSON shapes the
//! stock CLI reads.

use rusqlite::{params, Connection, OptionalExtension, Row};

/// One project (a Git repository or a plain folder).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRow {
    pub id: String,
    pub name: String,
    pub path: String,
    pub kind: String,
    pub base_ref: Option<String>,
    pub hidden_at: Option<i64>,
    pub external_worktree_visibility: Option<String>,
    pub browser_profile_id: Option<String>,
}

/// The fields required to insert a repo.
#[derive(Debug, Clone)]
pub struct NewRepo<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub path: &'a str,
    pub kind: &'a str,
    pub base_ref: Option<&'a str>,
    pub created_at: i64,
}

const COLUMNS: &str = "id, name, path, kind, base_ref, hidden_at, \
     external_worktree_visibility, browser_profile_id";

fn from_row(row: &Row<'_>) -> rusqlite::Result<RepoRow> {
    Ok(RepoRow {
        id: row.get(0)?,
        name: row.get(1)?,
        path: row.get(2)?,
        kind: row.get(3)?,
        base_ref: row.get(4)?,
        hidden_at: row.get(5)?,
        external_worktree_visibility: row.get(6)?,
        browser_profile_id: row.get(7)?,
    })
}

pub fn insert(connection: &Connection, new: &NewRepo<'_>) -> rusqlite::Result<RepoRow> {
    connection.execute(
        "INSERT INTO repos (
             id, name, path, kind, base_ref, hidden_at,
             external_worktree_visibility, browser_profile_id, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL, NULL, ?6)",
        params![
            new.id,
            new.name,
            new.path,
            new.kind,
            new.base_ref,
            new.created_at
        ],
    )?;
    find_by_id(connection, new.id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)
}

pub fn list(connection: &Connection) -> rusqlite::Result<Vec<RepoRow>> {
    let sql = format!("SELECT {COLUMNS} FROM repos ORDER BY name, id");
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map([], from_row)?;
    rows.collect()
}

pub fn find_by_id(connection: &Connection, id: &str) -> rusqlite::Result<Option<RepoRow>> {
    let sql = format!("SELECT {COLUMNS} FROM repos WHERE id = ?1");
    connection.query_row(&sql, [id], from_row).optional()
}

pub fn find_by_name(connection: &Connection, name: &str) -> rusqlite::Result<Option<RepoRow>> {
    let sql = format!("SELECT {COLUMNS} FROM repos WHERE name = ?1 ORDER BY created_at LIMIT 1");
    connection.query_row(&sql, [name], from_row).optional()
}

pub fn find_by_path(connection: &Connection, path: &str) -> rusqlite::Result<Option<RepoRow>> {
    let sql = format!("SELECT {COLUMNS} FROM repos WHERE path = ?1");
    connection.query_row(&sql, [path], from_row).optional()
}

pub fn set_hidden(
    connection: &Connection,
    id: &str,
    hidden_at: Option<i64>,
) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE repos SET hidden_at = ?2 WHERE id = ?1",
        params![id, hidden_at],
    )?;
    Ok(())
}

pub fn set_base_ref(connection: &Connection, id: &str, base_ref: &str) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE repos SET base_ref = ?2 WHERE id = ?1",
        params![id, base_ref],
    )?;
    Ok(())
}

pub fn set_external_worktree_visibility(
    connection: &Connection,
    id: &str,
    value: Option<&str>,
) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE repos SET external_worktree_visibility = ?2 WHERE id = ?1",
        params![id, value],
    )?;
    Ok(())
}

pub fn set_browser_profile(
    connection: &Connection,
    id: &str,
    value: Option<&str>,
) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE repos SET browser_profile_id = ?2 WHERE id = ?1",
        params![id, value],
    )?;
    Ok(())
}

/// Read a value from the runtime's generic key/value table.
pub fn get_meta(connection: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    connection
        .query_row(
            "SELECT value FROM runtime_meta WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()
}

/// Write a value into the runtime's generic key/value table.
pub fn set_meta(connection: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO runtime_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;

    fn open() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Store::open_in(dir.path()).expect("open store");
        (dir, store)
    }

    fn new_repo<'a>(id: &'a str, path: &'a str) -> NewRepo<'a> {
        NewRepo {
            id,
            name: "proj",
            path,
            kind: "git",
            base_ref: Some("main"),
            created_at: 1,
        }
    }

    #[test]
    fn insert_list_and_find() {
        let (_dir, store) = open();
        let connection = store.connection();
        let repo = insert(connection, &new_repo("r1", "/tmp/proj")).expect("insert");

        assert_eq!(list(connection).expect("list").len(), 1);
        assert_eq!(
            find_by_id(connection, "r1").expect("find").as_ref(),
            Some(&repo)
        );
        assert_eq!(
            find_by_path(connection, "/tmp/proj")
                .expect("find")
                .map(|repo| repo.id),
            Some("r1".into())
        );
        assert!(find_by_id(connection, "missing").expect("find").is_none());
    }

    #[test]
    fn hidden_and_settings_round_trip() {
        let (_dir, store) = open();
        let connection = store.connection();
        insert(connection, &new_repo("r1", "/tmp/proj")).expect("insert");

        set_hidden(connection, "r1", Some(42)).expect("hide");
        let repo = find_by_id(connection, "r1").expect("find").expect("row");
        assert_eq!(repo.hidden_at, Some(42));

        set_base_ref(connection, "r1", "develop").expect("base ref");
        set_external_worktree_visibility(connection, "r1", Some("show")).expect("visibility");
        set_browser_profile(connection, "r1", Some("p1")).expect("profile");
        let repo = find_by_id(connection, "r1").expect("find").expect("row");
        assert_eq!(repo.base_ref.as_deref(), Some("develop"));
        assert_eq!(repo.external_worktree_visibility.as_deref(), Some("show"));
        assert_eq!(repo.browser_profile_id.as_deref(), Some("p1"));
    }

    #[test]
    fn meta_round_trips_and_overwrites() {
        let (_dir, store) = open();
        let connection = store.connection();
        assert_eq!(get_meta(connection, "installation_id").expect("get"), None);
        set_meta(connection, "installation_id", "inst-1").expect("set");
        set_meta(connection, "installation_id", "inst-2").expect("overwrite");
        assert_eq!(
            get_meta(connection, "installation_id").expect("get"),
            Some("inst-2".into())
        );
    }
}
