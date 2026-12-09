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
    worktree_scoped(connection, selector, cwd, None)
}

/// Resolve a worktree selector inside one repo, for callers that know their
/// repo. The scope makes a `name:`/`branch:` selector unique when two repos
/// happen to share it.
pub fn worktree_scoped(
    connection: &Connection,
    selector: &str,
    cwd: Option<&str>,
    repo_scope: Option<&str>,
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
                    let rows = worktrees::find_named(connection, repo_scope, value)
                        .map_err(store_error)?;
                    return resolve_named(selector, value, rows);
                }
                "path" => {
                    let path = canonical(value).display().to_string();
                    return find_worktree(
                        selector,
                        worktrees::find_by_path(connection, &path).map_err(store_error)?,
                    );
                }
                "branch" => {
                    let rows = worktrees::find_on_branch(connection, repo_scope, value)
                        .map_err(store_error)?;
                    return resolve_branch(selector, rows);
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
    let named = worktrees::find_named(connection, repo_scope, selector).map_err(store_error)?;
    if !named.is_empty() {
        return resolve_named(selector, selector, named);
    }
    let on_branch =
        worktrees::find_on_branch(connection, repo_scope, selector).map_err(store_error)?;
    if !on_branch.is_empty() {
        return resolve_branch(selector, on_branch);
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

/// Pick the row a `name:` value names. Exact `name` matches win over display
/// names; more than one match on the winning tier is ambiguous, never arbitrary.
fn resolve_named(
    selector: &str,
    value: &str,
    rows: Vec<WorktreeRow>,
) -> Result<WorktreeRow, RpcError> {
    let exact: Vec<WorktreeRow> = rows
        .iter()
        .filter(|row| row.name == value)
        .cloned()
        .collect();
    let candidates = if exact.is_empty() { rows } else { exact };
    resolve_one(selector, candidates)
}

fn resolve_branch(selector: &str, rows: Vec<WorktreeRow>) -> Result<WorktreeRow, RpcError> {
    resolve_one(selector, rows)
}

fn resolve_one(selector: &str, rows: Vec<WorktreeRow>) -> Result<WorktreeRow, RpcError> {
    let mut rows = rows;
    match rows.len() {
        0 => Err(not_found("worktree", selector)),
        1 => rows.pop().ok_or_else(|| not_found("worktree", selector)),
        _ => Err(ambiguous(selector, &rows)),
    }
}

fn ambiguous(selector: &str, rows: &[WorktreeRow]) -> RpcError {
    let candidates: Vec<String> = rows
        .iter()
        .map(|row| format!("{} ({})", row.id, row.path))
        .collect();
    RpcError::new(
        codes::INVALID_ARGUMENT,
        format!(
            "Worktree selector {selector:?} is ambiguous; it matches {} worktrees: {}. Use \
             id:, identity: or a repo scope.",
            rows.len(),
            candidates.join(", ")
        ),
    )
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
    fn current_and_active_need_a_cwd() {
        let (dir, store) = seed();
        let connection = store.connection();
        for selector in ["current", "active"] {
            assert_eq!(
                worktree(connection, selector, None)
                    .expect_err("no cwd")
                    .code,
                codes::SELECTOR_NOT_FOUND,
                "{selector}"
            );
            assert_eq!(
                worktree(
                    connection,
                    selector,
                    Some(dir.path().to_str().expect("utf8"))
                )
                .expect("resolve")
                .id,
                "wt-root",
                "{selector}"
            );
        }
    }

    #[test]
    fn a_name_shared_by_two_repos_is_ambiguous_unless_scoped() {
        let (dir, store) = seed();
        let connection = store.connection();
        let other_root = dir.path().join("other");
        std::fs::create_dir(&other_root).expect("mkdir");
        let other_text = other_root.to_string_lossy().into_owned();
        repos::insert(
            connection,
            &NewRepo {
                id: "repo-2",
                name: "other",
                path: &other_text,
                kind: "git",
                base_ref: Some("main"),
                created_at: 1,
            },
        )
        .expect("insert repo");
        worktrees::insert(
            connection,
            &NewWorktree {
                id: "wt-other-root",
                repo_id: "repo-2",
                name: "main",
                display_name: Some("main"),
                path: &other_text,
                branch: "feat",
                identity_key: "wt-other-root",
                parent_worktree_id: None,
                created_at: 2,
            },
        )
        .expect("insert worktree");
        let one = dir.path().join("one");
        let two = dir.path().join("two");
        let one_text = one.to_string_lossy().into_owned();
        let two_text = two.to_string_lossy().into_owned();
        worktrees::insert(
            connection,
            &NewWorktree {
                id: "wt-feat-one",
                repo_id: "repo-1",
                name: "feat",
                display_name: Some("feat"),
                path: &one_text,
                branch: "feat",
                identity_key: "wt-feat-one",
                parent_worktree_id: None,
                created_at: 3,
            },
        )
        .expect("insert worktree");
        worktrees::insert(
            connection,
            &NewWorktree {
                id: "wt-feat-two",
                repo_id: "repo-2",
                name: "feat",
                display_name: Some("feat"),
                path: &two_text,
                branch: "feat-two",
                identity_key: "wt-feat-two",
                parent_worktree_id: None,
                created_at: 4,
            },
        )
        .expect("insert worktree");

        for (selector, expected) in [
            ("name:feat", ["wt-feat-one", "wt-feat-two"]),
            ("branch:feat", ["wt-feat-one", "wt-other-root"]),
        ] {
            let error = worktree(connection, selector, None).expect_err("ambiguous");
            assert_eq!(error.code, codes::INVALID_ARGUMENT, "{selector}");
            for id in expected {
                assert!(
                    error.message.contains(id),
                    "the error for {selector} lists {id}: {}",
                    error.message
                );
            }
        }
        assert_eq!(
            worktree_scoped(connection, "name:feat", None, Some("repo-2"))
                .expect("scoped")
                .id,
            "wt-feat-two"
        );
        assert_eq!(
            worktree_scoped(connection, "branch:feat", None, Some("repo-2"))
                .expect("scoped")
                .id,
            "wt-other-root"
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
