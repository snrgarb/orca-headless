//! Resolution of the selector forms the stock CLI sends.
//!
//! The CLI passes `id:`, `name:`, `path:`, `branch:`, `identity:` and, for the
//! caller's own directory, `active`/`current` (with `cwd` alongside). A bare
//! value is tried as an id, then a name, then a branch or path.

use std::path::{Path, PathBuf};

use orca_proto::{codes, RpcError};
use orca_store::repos::{self, RepoRow};
use orca_store::rusqlite::{self, Connection};
use orca_store::worktrees::{self, WorktreeRow};

/// Resolve a repo selector to a stored repo.
pub fn repo(connection: &Connection, selector: &str) -> Result<RepoRow, RpcError> {
    let selector = selector.trim();
    if selector.is_empty() {
        return Err(not_found("repo", selector));
    }
    if let Some((prefix, value)) = selector.split_once(':') {
        if !value.is_empty() {
            match prefix {
                "id" => return find_repo(selector, repos::find_by_id(connection, value)),
                "name" => return find_repo(selector, repos::find_by_name(connection, value)),
                "path" => {
                    let path = canonical(value).display().to_string();
                    return find_repo(selector, repos::find_by_path(connection, &path));
                }
                _ => return Err(not_found("repo", selector)),
            }
        }
    }
    // Bare: id, then name, then path.
    if let Some(row) = repos::find_by_id(connection, selector).map_err(store_error)? {
        return Ok(row);
    }
    if let Some(row) = repos::find_by_name(connection, selector).map_err(store_error)? {
        return Ok(row);
    }
    let path = canonical(selector).display().to_string();
    find_repo(selector, repos::find_by_path(connection, &path))
}

fn find_repo(
    selector: &str,
    found: rusqlite::Result<Option<RepoRow>>,
) -> Result<RepoRow, RpcError> {
    found
        .map_err(store_error)?
        .ok_or_else(|| not_found("repo", selector))
}

/// Resolve a worktree selector. `cwd` is used only for `active`/`current`.
pub fn worktree(
    connection: &Connection,
    selector: &str,
    cwd: Option<&str>,
) -> Result<WorktreeRow, RpcError> {
    let selector = selector.trim();
    if selector.is_empty() {
        return Err(not_found("worktree", selector));
    }
    if selector == "active" || selector == "current" {
        let cwd = cwd.ok_or_else(|| not_found("worktree", selector))?;
        return current(connection, cwd);
    }
    if let Some((prefix, value)) = selector.split_once(':') {
        if !value.is_empty() {
            match prefix {
                "id" => {
                    return find_worktree(
                        selector,
                        worktrees::find_by_id(connection, value).map_err(store_error)?,
                    )
                }
                "name" => {
                    return find_worktree(
                        selector,
                        worktrees::find_by_name_any(connection, value).map_err(store_error)?,
                    )
                }
                "path" => {
                    let path = canonical(value).display().to_string();
                    return find_worktree(
                        selector,
                        worktrees::find_by_path(connection, &path).map_err(store_error)?,
                    );
                }
                "branch" => {
                    return find_worktree(
                        selector,
                        worktrees::find_by_branch_any(connection, value).map_err(store_error)?,
                    )
                }
                "identity" => {
                    return find_worktree(
                        selector,
                        worktrees::find_by_identity(connection, value).map_err(store_error)?,
                    )
                }
                _ => return Err(not_found("worktree", selector)),
            }
        }
    }
    // Bare: id, then name, then branch, then path.
    if let Some(row) = worktrees::find_by_id(connection, selector).map_err(store_error)? {
        return Ok(row);
    }
    if let Some(row) = worktrees::find_by_name_any(connection, selector).map_err(store_error)? {
        return Ok(row);
    }
    if let Some(row) = worktrees::find_by_branch_any(connection, selector).map_err(store_error)? {
        return Ok(row);
    }
    let path = canonical(selector).display().to_string();
    find_worktree(
        selector,
        worktrees::find_by_path(connection, &path).map_err(store_error)?,
    )
}

fn find_worktree(selector: &str, found: Option<WorktreeRow>) -> Result<WorktreeRow, RpcError> {
    found.ok_or_else(|| not_found("worktree", selector))
}

/// The worktree whose path contains `cwd`; the longest path wins, so a nested
/// checkout beats its repository root.
fn current(connection: &Connection, cwd: &str) -> Result<WorktreeRow, RpcError> {
    let cwd = canonical(cwd);
    let rows = worktrees::list(connection, None).map_err(store_error)?;
    rows.into_iter()
        .filter(|row| cwd.starts_with(Path::new(&row.path)))
        .max_by_key(|row| row.path.len())
        .ok_or_else(|| not_found("worktree", &format!("current ({})", cwd.display())))
}

fn not_found(kind: &str, selector: &str) -> RpcError {
    RpcError::new(
        codes::SELECTOR_NOT_FOUND,
        format!("No {kind} matched selector {selector:?}"),
    )
}

/// Map a store failure onto the runtime's internal error.
pub fn store_error(error: rusqlite::Error) -> RpcError {
    RpcError::new(
        codes::INTERNAL_ERROR,
        format!("store query failed: {error}"),
    )
}

fn canonical(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use orca_store::repos::NewRepo;
    use orca_store::worktrees::NewWorktree;
    use orca_store::Store;

    fn seed() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Store::open_in(dir.path()).expect("open store");
        let root = dir.path().to_string_lossy().into_owned();
        repos::insert(
            store.connection(),
            &NewRepo {
                id: "repo-1",
                name: "proj",
                path: &root,
                kind: "git",
                base_ref: Some("main"),
                created_at: 1,
            },
        )
        .expect("insert repo");
        worktrees::insert(
            store.connection(),
            &NewWorktree {
                id: "wt-root",
                repo_id: "repo-1",
                name: "main",
                display_name: Some("main"),
                path: &root,
                branch: "main",
                identity_key: "wt-root",
                parent_worktree_id: None,
                created_at: 2,
            },
        )
        .expect("insert worktree");
        let nested = dir.path().join("nested");
        std::fs::create_dir(&nested).expect("mkdir");
        let nested_path = nested.to_string_lossy().into_owned();
        worktrees::insert(
            store.connection(),
            &NewWorktree {
                id: "wt-nested",
                repo_id: "repo-1",
                name: "nested",
                display_name: Some("nested"),
                path: &nested_path,
                branch: "feat/nested",
                identity_key: "wt-key",
                parent_worktree_id: Some("wt-root"),
                created_at: 3,
            },
        )
        .expect("insert worktree");
        (dir, store)
    }

    #[test]
    fn every_repo_selector_form_resolves() {
        let (dir, store) = seed();
        let connection = store.connection();
        let root = dir.path().to_string_lossy().into_owned();
        for selector in [
            "repo-1".to_string(),
            "id:repo-1".to_string(),
            "name:proj".to_string(),
            format!("path:{root}"),
            root.clone(),
        ] {
            assert_eq!(
                repo(connection, &selector).expect("resolve").id,
                "repo-1",
                "{selector}"
            );
        }
        assert_eq!(
            repo(connection, "id:missing").expect_err("missing").code,
            codes::SELECTOR_NOT_FOUND
        );
    }

    #[test]
    fn every_worktree_selector_form_resolves() {
        let (dir, store) = seed();
        let connection = store.connection();
        let nested = dir.path().join("nested").to_string_lossy().into_owned();
        for selector in [
            "wt-root".to_string(),
            "id:wt-root".to_string(),
            "name:main".to_string(),
            "branch:main".to_string(),
            "identity:wt-root".to_string(),
        ] {
            assert_eq!(
                worktree(connection, &selector, None).expect("resolve").id,
                "wt-root",
                "{selector}"
            );
        }
        assert_eq!(
            worktree(connection, &format!("path:{nested}"), None)
                .expect("resolve")
                .id,
            "wt-nested"
        );
        assert_eq!(
            worktree(connection, "current", Some(&nested))
                .expect("resolve")
                .id,
            "wt-nested",
            "the deepest containing worktree wins"
        );
        assert_eq!(
            worktree(
                connection,
                "current",
                Some(dir.path().to_str().expect("utf8"))
            )
            .expect("resolve")
            .id,
            "wt-root"
        );
        assert_eq!(
            worktree(connection, "id:missing", None)
                .expect_err("missing")
                .code,
            codes::SELECTOR_NOT_FOUND
        );
    }
}
