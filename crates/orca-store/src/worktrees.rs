//! Rows and queries for the `worktrees` table.

use rusqlite::{params, Connection, OptionalExtension, Row};

/// One checkout: the repository's root working tree or a linked worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeRow {
    pub id: String,
    pub repo_id: String,
    pub name: String,
    pub display_name: Option<String>,
    pub path: String,
    pub branch: String,
    pub identity_key: String,
    pub parent_worktree_id: Option<String>,
    pub active: bool,
}

/// The fields required to insert a worktree.
#[derive(Debug, Clone)]
pub struct NewWorktree<'a> {
    pub id: &'a str,
    pub repo_id: &'a str,
    pub name: &'a str,
    pub display_name: Option<&'a str>,
    pub path: &'a str,
    pub branch: &'a str,
    pub identity_key: &'a str,
    pub parent_worktree_id: Option<&'a str>,
    pub created_at: i64,
}

const COLUMNS: &str = "id, repo_id, name, display_name, path, branch, identity_key, \
     parent_worktree_id, active";

fn from_row(row: &Row<'_>) -> rusqlite::Result<WorktreeRow> {
    Ok(WorktreeRow {
        id: row.get(0)?,
        repo_id: row.get(1)?,
        name: row.get(2)?,
        display_name: row.get(3)?,
        path: row.get(4)?,
        branch: row.get(5)?,
        identity_key: row.get(6)?,
        parent_worktree_id: row.get(7)?,
        active: row.get::<_, i64>(8)? != 0,
    })
}

pub fn insert(connection: &Connection, new: &NewWorktree<'_>) -> rusqlite::Result<WorktreeRow> {
    connection.execute(
        "INSERT INTO worktrees (
             id, repo_id, name, display_name, path, branch, identity_key,
             parent_worktree_id, active, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9)",
        params![
            new.id,
            new.repo_id,
            new.name,
            new.display_name,
            new.path,
            new.branch,
            new.identity_key,
            new.parent_worktree_id,
            new.created_at
        ],
    )?;
    find_by_id(connection, new.id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)
}

pub fn list(connection: &Connection, repo_id: Option<&str>) -> rusqlite::Result<Vec<WorktreeRow>> {
    let sql =
        format!("SELECT {COLUMNS} FROM worktrees WHERE (?1 IS NULL OR repo_id = ?1) ORDER BY path");
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map([repo_id], from_row)?;
    rows.collect()
}

pub fn find_by_id(connection: &Connection, id: &str) -> rusqlite::Result<Option<WorktreeRow>> {
    let sql = format!("SELECT {COLUMNS} FROM worktrees WHERE id = ?1");
    connection.query_row(&sql, [id], from_row).optional()
}

pub fn find_by_name(
    connection: &Connection,
    repo_id: &str,
    name: &str,
) -> rusqlite::Result<Option<WorktreeRow>> {
    let sql = format!("SELECT {COLUMNS} FROM worktrees WHERE repo_id = ?1 AND name = ?2");
    connection
        .query_row(&sql, params![repo_id, name], from_row)
        .optional()
}

/// Every worktree called `name` or displayed as it, optionally limited to one
/// repo. More than one row is possible across repos, so the caller decides
/// whether that is unique or ambiguous; rows are never silently truncated.
pub fn find_named(
    connection: &Connection,
    repo_id: Option<&str>,
    name: &str,
) -> rusqlite::Result<Vec<WorktreeRow>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM worktrees
         WHERE (?1 IS NULL OR repo_id = ?1) AND (name = ?2 OR display_name = ?2)
         ORDER BY path"
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(params![repo_id, name], from_row)?;
    rows.collect()
}

pub fn find_by_branch(
    connection: &Connection,
    repo_id: &str,
    branch: &str,
) -> rusqlite::Result<Option<WorktreeRow>> {
    let sql = format!("SELECT {COLUMNS} FROM worktrees WHERE repo_id = ?1 AND branch = ?2");
    connection
        .query_row(&sql, params![repo_id, branch], from_row)
        .optional()
}

/// Every worktree on `branch`, optionally limited to one repo. More than one
/// row is possible across repos; the caller decides whether that is ambiguous.
pub fn find_on_branch(
    connection: &Connection,
    repo_id: Option<&str>,
    branch: &str,
) -> rusqlite::Result<Vec<WorktreeRow>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM worktrees
         WHERE (?1 IS NULL OR repo_id = ?1) AND branch = ?2
         ORDER BY path"
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(params![repo_id, branch], from_row)?;
    rows.collect()
}

pub fn find_by_path(connection: &Connection, path: &str) -> rusqlite::Result<Option<WorktreeRow>> {
    let sql = format!("SELECT {COLUMNS} FROM worktrees WHERE path = ?1 LIMIT 1");
    connection.query_row(&sql, [path], from_row).optional()
}

pub fn find_by_identity(
    connection: &Connection,
    identity_key: &str,
) -> rusqlite::Result<Option<WorktreeRow>> {
    let sql = format!("SELECT {COLUMNS} FROM worktrees WHERE identity_key = ?1 LIMIT 1");
    connection
        .query_row(&sql, [identity_key], from_row)
        .optional()
}

pub fn child_ids(connection: &Connection, parent_id: &str) -> rusqlite::Result<Vec<String>> {
    let mut statement =
        connection.prepare("SELECT id FROM worktrees WHERE parent_worktree_id = ?1 ORDER BY id")?;
    let rows = statement.query_map([parent_id], |row| row.get(0))?;
    rows.collect()
}

pub fn set_display_name(
    connection: &Connection,
    id: &str,
    display_name: &str,
) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE worktrees SET display_name = ?2 WHERE id = ?1",
        params![id, display_name],
    )?;
    Ok(())
}

pub fn set_parent(
    connection: &Connection,
    id: &str,
    parent_id: Option<&str>,
) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE worktrees SET parent_worktree_id = ?2 WHERE id = ?1",
        params![id, parent_id],
    )?;
    Ok(())
}

pub fn set_active(connection: &Connection, id: &str) -> rusqlite::Result<()> {
    connection.execute("UPDATE worktrees SET active = (id = ?1)", params![id])?;
    Ok(())
}

pub fn delete(connection: &Connection, id: &str) -> rusqlite::Result<()> {
    connection.execute("DELETE FROM worktrees WHERE id = ?1", [id])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repos::{self, NewRepo};
    use crate::Store;

    fn open() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Store::open_in(dir.path()).expect("open store");
        repos::insert(
            store.connection(),
            &NewRepo {
                id: "r1",
                name: "proj",
                path: "/tmp/proj",
                kind: "git",
                base_ref: Some("main"),
                created_at: 1,
            },
        )
        .expect("insert repo");
        (dir, store)
    }

    fn new_worktree<'a>(id: &'a str, name: &'a str, path: &'a str) -> NewWorktree<'a> {
        NewWorktree {
            id,
            repo_id: "r1",
            name,
            display_name: Some(name),
            path,
            branch: name,
            identity_key: id,
            parent_worktree_id: None,
            created_at: 2,
        }
    }

    #[test]
    fn insert_list_and_find() {
        let (_dir, store) = open();
        let connection = store.connection();
        insert(connection, &new_worktree("w1", "main", "/tmp/proj")).expect("insert");
        insert(connection, &new_worktree("w2", "feat", "/tmp/wt")).expect("insert");

        assert_eq!(list(connection, None).expect("list").len(), 2);
        assert_eq!(list(connection, Some("r1")).expect("list").len(), 2);
        assert_eq!(list(connection, Some("r2")).expect("list").len(), 0);
        assert_eq!(
            find_by_name(connection, "r1", "feat")
                .expect("find")
                .map(|row| row.id),
            Some("w2".into())
        );
        assert_eq!(
            find_by_branch(connection, "r1", "main")
                .expect("find")
                .map(|row| row.id),
            Some("w1".into())
        );
        assert_eq!(
            find_by_path(connection, "/tmp/wt")
                .expect("find")
                .map(|row| row.id),
            Some("w2".into())
        );
    }

    #[test]
    fn cross_repo_name_and_branch_lookups_return_every_match() {
        let (_dir, store) = open();
        let connection = store.connection();
        repos::insert(
            connection,
            &NewRepo {
                id: "r2",
                name: "other",
                path: "/tmp/other",
                kind: "git",
                base_ref: Some("main"),
                created_at: 1,
            },
        )
        .expect("insert repo");
        insert(connection, &new_worktree("w1", "feat", "/tmp/one")).expect("insert");
        let mut second = new_worktree("w2", "feat", "/tmp/two");
        second.repo_id = "r2";
        insert(connection, &second).expect("insert");

        assert_eq!(
            find_named(connection, None, "feat").expect("named").len(),
            2,
            "two repos may each have a worktree called feat"
        );
        assert_eq!(
            find_named(connection, Some("r2"), "feat")
                .expect("named")
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            vec!["w2"]
        );
        assert_eq!(
            find_on_branch(connection, None, "feat")
                .expect("branch")
                .len(),
            2
        );
        assert_eq!(
            find_on_branch(connection, Some("r1"), "feat")
                .expect("branch")
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            vec!["w1"]
        );
    }

    #[test]
    fn lineage_children_and_parent_clearing() {
        let (_dir, store) = open();
        let connection = store.connection();
        insert(connection, &new_worktree("w1", "main", "/tmp/proj")).expect("insert");
        let mut child = new_worktree("w2", "feat", "/tmp/wt");
        child.parent_worktree_id = Some("w1");
        insert(connection, &child).expect("insert");

        assert_eq!(child_ids(connection, "w1").expect("children"), vec!["w2"]);
        delete(connection, "w1").expect("delete parent");
        assert_eq!(
            find_by_id(connection, "w2")
                .expect("find")
                .and_then(|row| row.parent_worktree_id),
            None,
            "deleting a parent clears the child's lineage"
        );
    }

    #[test]
    fn mutations_round_trip() {
        let (_dir, store) = open();
        let connection = store.connection();
        insert(connection, &new_worktree("w1", "main", "/tmp/proj")).expect("insert");

        set_display_name(connection, "w1", "Main checkout").expect("display");
        set_active(connection, "w1").expect("active");
        let row = find_by_id(connection, "w1").expect("find").expect("row");
        assert_eq!(row.display_name.as_deref(), Some("Main checkout"));
        assert!(row.active);
    }
}
