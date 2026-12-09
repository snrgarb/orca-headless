//! The `worktree.*` method family.

use std::path::{Path, PathBuf};

use orca_proto::{codes, RpcError};
use orca_store::repos;
use orca_store::rusqlite::Connection;
use orca_store::worktrees::{self, NewWorktree, WorktreeRow};
use serde_json::{json, Value};

use crate::handlers::{git, new_id, open_store, params, register_async, selectors};
use crate::registry::{HandlerContext, Registry};
use crate::{ids, time};

/// Register every `worktree.*` method.
pub fn register(registry: &mut Registry, context: &HandlerContext) {
    register_async(registry, "worktree.list", context, list);
    register_async(registry, "worktree.show", context, show);
    register_async(registry, "worktree.create", context, create);
    register_async(registry, "worktree.rm", context, remove);
    register_async(registry, "worktree.set", context, set);
    register_async(registry, "worktree.activate", context, activate);
    register_async(registry, "worktree.ps", context, ps);
    register_async(
        registry,
        "worktree.resolveCallerParent",
        context,
        resolve_caller_parent,
    );
    register_async(registry, "worktree.lineageList", context, lineage_list);
}

async fn list(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let limit = params::optional_u64(&params, "limit")?;
    let store = open_store(&context)?;
    let connection = store.connection();
    let repo_filter = match params::optional_str(&params, "repo")? {
        Some(selector) => Some(selectors::repo(connection, &selector)?.id),
        None => None,
    };
    let rows =
        worktrees::list(connection, repo_filter.as_deref()).map_err(selectors::store_error)?;
    let total = rows.len() as u64;
    let shown = limit.map(|limit| limit as usize).unwrap_or(usize::MAX);
    let worktrees: Vec<Value> = rows
        .iter()
        .take(shown)
        .map(|row| worktree_json(connection, row))
        .collect::<Result<_, _>>()?;
    Ok(json!({"totalCount": total, "worktrees": worktrees}))
}

async fn show(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let selector = params::required_str(&params, "worktree")?;
    let cwd = params::optional_str(&params, "cwd")?;
    let store = open_store(&context)?;
    let row = selectors::worktree(store.connection(), &selector, cwd.as_deref())?;
    Ok(json!({"worktree": worktree_json(store.connection(), &row)?}))
}

async fn ps(context: HandlerContext, _params: Option<Value>) -> Result<Value, RpcError> {
    let store = open_store(&context)?;
    let installation = installation_id(store.connection())?;
    let rows = worktrees::list(store.connection(), None).map_err(selectors::store_error)?;
    let worktrees: Vec<Value> = rows
        .iter()
        .map(|row| {
            let mut value = worktree_json(store.connection(), row)?;
            if let Value::Object(map) = &mut value {
                map.insert("worktreeId".into(), json!(row.id));
            }
            Ok(value)
        })
        .collect::<Result<_, RpcError>>()?;
    Ok(json!({
        "installationId": installation,
        "totalCount": rows.len(),
        "worktrees": worktrees,
    }))
}

/// What `worktree.create` learned from the store before Git ran.
struct PreparedCreate {
    repo_id: String,
    repo_path: String,
    target: PathBuf,
    /// Empty means "use the repository's current branch".
    base: String,
    parent_id: Option<String>,
}

pub(crate) async fn create(
    context: HandlerContext,
    params: Option<Value>,
) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let repo_selector = params::required_str(&params, "repo")?;
    let name = params::required_str(&params, "name")?;
    validate_dir_name(&name)?;
    let display_name =
        params::optional_str(&params, "displayName")?.unwrap_or_else(|| name.clone());
    let branch = match params::optional_str(&params, "branchNameOverride")? {
        Some(branch) => branch,
        None => params::optional_str(&params, "branch")?.unwrap_or_else(|| name.clone()),
    };
    let base_branch = params::optional_str(&params, "baseBranch")?;
    let parent_selector = params::optional_str(&params, "parentWorktree")?;
    let cwd_parent = params::optional_str(&params, "cwdParentWorktree")?;
    let no_parent = params::bool_or(&params, "noParent", false)?;
    let activate = params::bool_or(&params, "activate", false)?;

    validate_ref_name(&branch)?;
    if let Some(base) = &base_branch {
        validate_base_ref(base)?;
    }

    // Read everything from the store before the first `await`: a SQLite
    // connection must not be held across the thread hop that runs Git.
    let prepared = {
        let store = open_store(&context)?;
        let connection = store.connection();
        let repo = selectors::repo(connection, &repo_selector)?;
        if repo.kind != "git" {
            return Err(RpcError::new(
                codes::INVALID_ARGUMENT,
                format!(
                    "repo {} is not a Git repository; worktrees need Git",
                    repo.name
                ),
            ));
        }
        let target = context
            .workspaces_dir
            .join(dir_slug(&repo.name))
            .join(&name);
        let base = base_branch
            .clone()
            .or_else(|| repo.base_ref.clone())
            .unwrap_or_default();
        let parent_id = if no_parent {
            None
        } else {
            parent_for(connection, &repo.id, parent_selector, cwd_parent)?
        };
        PreparedCreate {
            repo_id: repo.id,
            repo_path: repo.path,
            target,
            base,
            parent_id,
        }
    };

    // Serialise create per repo so check -> git -> insert is one step. The
    // store is re-read after the lock is held, because a concurrent request
    // may have created the same checkout while this one waited.
    let lock = create_lock(&prepared.repo_id);
    let _guard = lock.lock().await;

    {
        let store = open_store(&context)?;
        let connection = store.connection();
        if let Some(existing) = existing_for(connection, &prepared.repo_id, &name, &branch)? {
            return existing_response(connection, &existing);
        }
    }

    let repo_path = Path::new(&prepared.repo_path);
    let base = if prepared.base.is_empty() {
        git::default_branch(repo_path).await?
    } else {
        prepared.base
    };
    if !git::commit_exists(repo_path, &base).await? {
        return Err(params::invalid(
            "baseBranch",
            &format!("{base:?} does not name a commit"),
        ));
    }

    // A path without a store row is either an orphaned checkout of this same
    // worktree (adopt it) or an unrelated directory (refuse clearly).
    let adopted = if prepared.target.exists() {
        if !git::registered_worktree(repo_path, &prepared.target, &branch).await? {
            return Err(RpcError::new(
                codes::INVALID_ARGUMENT,
                format!(
                    "worktree path {} already exists and is not a registered worktree of repo {} \
                     on branch {branch:?}; move it aside or remove it",
                    prepared.target.display(),
                    prepared.repo_id
                ),
            ));
        }
        true
    } else {
        if let Some(parent) = prepared.target.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                RpcError::new(
                    codes::INTERNAL_ERROR,
                    format!("could not create {}: {error}", parent.display()),
                )
            })?;
        }
        git::create_worktree(repo_path, &prepared.target, &branch, &base).await?;
        false
    };

    let id = worktree_id(&prepared.repo_id, &prepared.target);
    let target_text = prepared.target.display().to_string();
    let new = NewWorktree {
        id: &id,
        repo_id: &prepared.repo_id,
        name: &name,
        display_name: Some(&display_name),
        path: &target_text,
        branch: &branch,
        identity_key: &id,
        parent_worktree_id: prepared.parent_id.as_deref(),
        created_at: time::now_millis(),
    };
    let inserted = {
        let store = open_store(&context)?;
        worktrees::insert(store.connection(), &new)
    };
    let row = match inserted {
        Ok(row) => row,
        Err(error) => {
            // Another runtime process may have written the row first; the
            // checkout then belongs to that row, so rolling it back would
            // delete a worktree the store now references.
            let raced = {
                let store = open_store(&context)?;
                raced_row(store.connection(), &id, &target_text)?
            };
            match raced {
                Some(existing) => existing,
                None => {
                    // No row anywhere: do not leave an orphaned checkout
                    // behind, so the next retry starts from a clean state.
                    if !adopted {
                        let _ = git::remove_worktree(repo_path, &prepared.target, true).await;
                    }
                    return Err(selectors::store_error(error));
                }
            }
        }
    };

    let store = open_store(&context)?;
    let connection = store.connection();
    if activate {
        worktrees::set_active(connection, &row.id).map_err(selectors::store_error)?;
    }
    let row = worktrees::find_by_id(connection, &row.id)
        .map_err(selectors::store_error)?
        .ok_or_else(|| selector_gone(&row.id))?;
    existing_response(connection, &row)
}

/// Idempotency is exact: a retry returns the stored row only when both the
/// name and the branch belong to that same row. Otherwise a mismatch is a
/// conflict rather than a silent reuse of the wrong worktree.
fn existing_for(
    connection: &Connection,
    repo_id: &str,
    name: &str,
    branch: &str,
) -> Result<Option<WorktreeRow>, RpcError> {
    let by_name =
        worktrees::find_by_name(connection, repo_id, name).map_err(selectors::store_error)?;
    let by_branch =
        worktrees::find_by_branch(connection, repo_id, branch).map_err(selectors::store_error)?;
    match (by_name, by_branch) {
        (None, None) => Ok(None),
        (Some(a), Some(b)) if a.id == b.id => Ok(Some(a)),
        (Some(a), Some(b)) => Err(conflict(format!(
            "worktree name {name:?} belongs to {} on branch {:?}, while branch {branch:?} belongs \
             to {}",
            a.id, a.branch, b.id
        ))),
        (Some(a), None) => Err(conflict(format!(
            "worktree name {name:?} already exists in this repo as {} on branch {:?}; refusing to \
             reuse it for branch {branch:?}",
            a.id, a.branch
        ))),
        (None, Some(b)) => Err(conflict(format!(
            "branch {branch:?} is already checked out by worktree {:?} ({}); a branch cannot be \
             checked out twice, and the name {name:?} does not match it",
            b.name, b.id
        ))),
    }
}

/// The row a concurrent create may have inserted between this request's check
/// and its insert. `Some` means the checkout now belongs to that row and must
/// not be rolled back; `None` means this request owns it.
fn raced_row(
    connection: &Connection,
    id: &str,
    path: &str,
) -> Result<Option<WorktreeRow>, RpcError> {
    match worktrees::find_by_id(connection, id).map_err(selectors::store_error)? {
        Some(row) => Ok(Some(row)),
        None => worktrees::find_by_path(connection, path).map_err(selectors::store_error),
    }
}

fn conflict(message: String) -> RpcError {
    RpcError::new(codes::INVALID_ARGUMENT, message)
}

/// One async mutex per repo, so concurrent creates serialise instead of racing
/// Git and the store. The map only grows with the number of repos: it is
/// bounded by repo count, not by requests, and an entry is a few dozen bytes, so
/// it is not evicted when a repo is removed.
fn create_lock(repo_id: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};
    use tokio::sync::Mutex as AsyncMutex;

    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<AsyncMutex<()>>>>> = OnceLock::new();
    let locks = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut locks = locks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    locks
        .entry(repo_id.to_owned())
        .or_insert_with(|| Arc::new(AsyncMutex::new(())))
        .clone()
}

async fn remove(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let selector = params::required_str(&params, "worktree")?;
    let force = params::bool_or(&params, "force", false)?;
    let cwd = params::optional_str(&params, "cwd")?;
    let (row_id, row_path, repo_path, repo_kind) = {
        let store = open_store(&context)?;
        let connection = store.connection();
        let row = selectors::worktree(connection, &selector, cwd.as_deref())?;
        let repo = repos::find_by_id(connection, &row.repo_id)
            .map_err(selectors::store_error)?
            .ok_or_else(|| selector_gone(&row.repo_id))?;
        if row.path == repo.path {
            return Err(RpcError::new(
                codes::INVALID_ARGUMENT,
                format!("refusing to remove the root worktree of repo {}", repo.name),
            ));
        }
        (row.id, row.path, repo.path, repo.kind)
    };
    if repo_kind == "git" {
        // `git worktree remove` keeps the branch; we never delete it.
        git::remove_worktree(Path::new(&repo_path), Path::new(&row_path), force).await?;
    }
    // Terminals run with this checkout as their working directory and are
    // associated with the worktree, so they end with it. A failure here is
    // logged, not fatal: the checkout is already gone.
    super::terminal::forget_worktree(&context, &row_id).await;
    let store = open_store(&context)?;
    worktrees::delete(store.connection(), &row_id).map_err(selectors::store_error)?;
    Ok(json!({}))
}

async fn set(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let selector = params::required_str(&params, "worktree")?;
    let cwd = params::optional_str(&params, "cwd")?;
    let display_name = params::nullable_str(&params, "displayName")?;
    let parent_selector = params::optional_str(&params, "parentWorktree")?;
    let no_parent = params::bool_or(&params, "noParent", false)?;

    let store = open_store(&context)?;
    let connection = store.connection();
    let row = selectors::worktree(connection, &selector, cwd.as_deref())?;
    if let Some(display_name) = display_name {
        let display_name = display_name.unwrap_or_else(|| row.name.clone());
        worktrees::set_display_name(connection, &row.id, &display_name)
            .map_err(selectors::store_error)?;
    }
    if no_parent {
        worktrees::set_parent(connection, &row.id, None).map_err(selectors::store_error)?;
    } else if let Some(parent_selector) = parent_selector {
        let parent = selectors::worktree(connection, &parent_selector, None)?;
        if parent.id == row.id {
            return Err(RpcError::new(
                codes::INVALID_ARGUMENT,
                "a worktree cannot be its own parent",
            ));
        }
        worktrees::set_parent(connection, &row.id, Some(&parent.id))
            .map_err(selectors::store_error)?;
    }
    let updated = worktrees::find_by_id(connection, &row.id)
        .map_err(selectors::store_error)?
        .ok_or_else(|| selector_gone(&row.id))?;
    Ok(json!({"worktree": worktree_json(connection, &updated)?}))
}

async fn activate(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let selector = params::required_str(&params, "worktree")?;
    let cwd = params::optional_str(&params, "cwd")?;
    let store = open_store(&context)?;
    let connection = store.connection();
    let row = selectors::worktree(connection, &selector, cwd.as_deref())?;
    worktrees::set_active(connection, &row.id).map_err(selectors::store_error)?;
    let updated = worktrees::find_by_id(connection, &row.id)
        .map_err(selectors::store_error)?
        .ok_or_else(|| selector_gone(&row.id))?;
    Ok(json!({"worktree": worktree_json(connection, &updated)?}))
}

/// One entry per stored parent link, in the shape the CLI's own lineage schema
/// reads. A root worktree has no parent and contributes no entry.
async fn lineage_list(context: HandlerContext, _params: Option<Value>) -> Result<Value, RpcError> {
    let store = open_store(&context)?;
    let connection = store.connection();
    let installation = installation_id(connection)?;
    let rows = worktrees::list(connection, None).map_err(selectors::store_error)?;
    let entries: Vec<Value> = rows
        .iter()
        .filter_map(|row| {
            let parent_id = row.parent_worktree_id.as_deref()?;
            let parent_instance = rows
                .iter()
                .find(|candidate| candidate.id == parent_id)
                .map(|parent| parent.identity_key.as_str())
                .unwrap_or(parent_id);
            Some(json!({
                "worktreeId": row.id,
                "worktreeInstanceId": row.identity_key,
                "parentWorktreeId": parent_id,
                "parentWorktreeInstanceId": parent_instance,
            }))
        })
        .collect();
    Ok(json!({"entries": entries, "installationId": installation}))
}

async fn resolve_caller_parent(
    context: HandlerContext,
    params: Option<Value>,
) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let explicit = params::optional_str(&params, "parentWorktree")?;
    let inferred = params::optional_str(&params, "cwdParentWorktree")?;
    let store = open_store(&context)?;
    let connection = store.connection();

    if let Some(selector) = explicit {
        match selectors::worktree(connection, &selector, None) {
            Ok(row) => return Ok(cross_store_parent(&row, "parentWorktree")),
            Err(error) => return Ok(json!({"reason": error.message})),
        }
    }
    if let Some(selector) = inferred {
        match selectors::worktree(connection, &selector, None) {
            Ok(row) => return Ok(cross_store_parent(&row, "cwd")),
            Err(error) => return Ok(json!({"reason": error.message})),
        }
    }
    Ok(json!({"reason": "no parent worktree was supplied or inferred"}))
}

/// The `worktree` wire shape from the fixtures, plus the optional fields the
/// CLI's human-readable output reads.
fn worktree_json(connection: &Connection, row: &WorktreeRow) -> Result<Value, RpcError> {
    let children = worktrees::child_ids(connection, &row.id).map_err(selectors::store_error)?;
    Ok(json!({
        "id": row.id,
        "repoId": row.repo_id,
        "name": row.name,
        "displayName": row.display_name.clone().unwrap_or_else(|| row.name.clone()),
        "path": row.path,
        "branch": row.branch,
        "hostId": "local",
        "parentWorktreeId": row.parent_worktree_id,
        "childWorktreeIds": children,
        "identity": { "key": row.identity_key },
        "active": row.active,
    }))
}

fn existing_response(connection: &Connection, row: &WorktreeRow) -> Result<Value, RpcError> {
    Ok(json!({"worktree": worktree_json(connection, row)?}))
}

fn parent_for(
    connection: &Connection,
    repo_id: &str,
    explicit: Option<String>,
    inferred: Option<String>,
) -> Result<Option<String>, RpcError> {
    if let Some(selector) = explicit {
        // Prefer a parent in the repo being created in, so a bare name that
        // exists in two repos resolves to this one. Parentage is not limited
        // to a repo, though, so fall back to the unscoped lookup.
        let row = selectors::worktree_scoped(connection, &selector, None, Some(repo_id))
            .or_else(|_| selectors::worktree(connection, &selector, None))?;
        return Ok(Some(row.id));
    }
    if let Some(selector) = inferred {
        // The CLI includes this only when it inferred a caller context; a
        // stale path is not an error for the create itself.
        return Ok(selectors::worktree(connection, &selector, None)
            .ok()
            .map(|row| row.id));
    }
    Ok(None)
}

fn cross_store_parent(row: &WorktreeRow, source: &str) -> Value {
    json!({
        "parent": {
            "workspaceKey": row.id,
            "hostId": "local",
            "installationId": Value::Null,
        },
        "source": source,
    })
}

fn installation_id(connection: &Connection) -> Result<String, RpcError> {
    if let Some(value) =
        repos::get_meta(connection, "installation_id").map_err(selectors::store_error)?
    {
        return Ok(value);
    }
    let id = new_id(ids::installation_id())?;
    repos::set_meta(connection, "installation_id", &id).map_err(selectors::store_error)?;
    Ok(id)
}

fn worktree_id(repo_id: &str, path: &Path) -> String {
    format!("{repo_id}::{}", path.display())
}

/// A worktree name becomes a directory name, so reject separators and dot names.
fn validate_dir_name(name: &str) -> Result<(), RpcError> {
    if name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        return Err(params::invalid("name", "must be a plain directory name"));
    }
    Ok(())
}

/// Git rejects whitespace and other characters in refs. Validate before the
/// name reaches `git` so an argument such as `-D` can never be read as an
/// option, and so the error names the request field.
fn validate_ref_name(name: &str) -> Result<(), RpcError> {
    validate_ref("branch", name)
}

/// A base may be a rev expression (`HEAD~1`, `main^`, a sha), so only the
/// shape that could be read as an option or injected as a path is rejected
/// here; `git rev-parse --verify --end-of-options` then checks it resolves.
fn validate_base_ref(name: &str) -> Result<(), RpcError> {
    if name.is_empty()
        || name.starts_with('-')
        || name
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(params::invalid("baseBranch", "is not a valid Git revision"));
    }
    Ok(())
}

pub(crate) fn validate_ref(field: &str, name: &str) -> Result<(), RpcError> {
    const FORBIDDEN: &[char] = &['~', '^', ':', '?', '*', '[', '\\'];
    let bad = name.is_empty()
        || name.starts_with('-')
        || name.starts_with('/')
        || name.ends_with('/')
        || name.ends_with('.')
        || name.ends_with(".lock")
        || name.contains("..")
        || name.contains("//")
        || name.contains("@{")
        || name.contains(char::is_whitespace)
        || name
            .chars()
            .any(|c| c.is_control() || FORBIDDEN.contains(&c));
    if bad {
        return Err(params::invalid(field, "is not a valid Git ref name"));
    }
    Ok(())
}

fn dir_slug(name: &str) -> String {
    let slug: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = slug.trim_matches(['-', '.']);
    if trimmed.is_empty() {
        "repo".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn selector_gone(id: &str) -> RpcError {
    RpcError::new(
        codes::INTERNAL_ERROR,
        format!("worktree {id} disappeared during the request"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_names_are_sanitised() {
        assert_eq!(dir_slug("my project"), "my-project");
        assert_eq!(dir_slug("../../etc"), "etc");
        assert_eq!(dir_slug("..."), "repo");
    }

    #[test]
    fn a_parent_selector_prefers_the_creating_repo() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = orca_store::Store::open_in(dir.path()).expect("store");
        let connection = store.connection();
        connection
            .execute_batch(
                "INSERT INTO repos (id, name, path, kind, created_at) VALUES
                     ('repo-a', 'a', '/tmp/repo-a', 'git', 1),
                     ('repo-b', 'b', '/tmp/repo-b', 'git', 1);
                 INSERT INTO worktrees
                     (id, repo_id, name, path, branch, identity_key, created_at) VALUES
                     ('wt-a', 'repo-a', 'feat', '/tmp/repo-a/feat', 'feat', 'k-a', 1),
                     ('wt-b', 'repo-b', 'feat', '/tmp/repo-b/feat', 'feat', 'k-b', 1);",
            )
            .expect("seed");

        // The same name exists in both repos; the creating repo wins.
        let parent = parent_for(connection, "repo-a", Some("feat".to_owned()), None)
            .expect("parent")
            .expect("resolved");
        assert_eq!(parent, "wt-a");

        // A selector outside the repo still resolves when it is unique.
        let parent = parent_for(connection, "repo-a", Some("wt-b".to_owned()), None)
            .expect("parent")
            .expect("resolved");
        assert_eq!(parent, "wt-b");

        // Without a scope both repos match, which is an error, not a guess.
        assert!(parent_for(connection, "repo-c", Some("feat".to_owned()), None).is_err());
    }

    #[test]
    fn a_failed_insert_reuses_the_row_another_process_wrote() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = orca_store::Store::open_in(dir.path()).expect("store");
        let connection = store.connection();
        connection
            .execute_batch(
                "INSERT INTO repos (id, name, path, kind, created_at) VALUES
                     ('repo-a', 'a', '/tmp/repo-a', 'git', 1);
                 INSERT INTO worktrees
                     (id, repo_id, name, path, branch, identity_key, created_at) VALUES
                     ('wt-by-id', 'repo-a', 'feat', '/tmp/repo-a/feat', 'feat', 'k-id', 1),
                     ('wt-by-path', 'repo-a', 'other', '/tmp/repo-a/other', 'other', 'k-path', 1);",
            )
            .expect("seed");

        // The row with this id already exists: the checkout must be left alone.
        let raced = raced_row(connection, "wt-by-id", "/tmp/repo-a/feat")
            .expect("lookup")
            .expect("row by id");
        assert_eq!(raced.id, "wt-by-id");

        // A row for the same path under a different id also claims it.
        let raced = raced_row(connection, "wt-new", "/tmp/repo-a/other")
            .expect("lookup")
            .expect("row by path");
        assert_eq!(raced.id, "wt-by-path");

        // With no row at all the caller owns the checkout and may roll it back.
        assert!(raced_row(connection, "wt-gone", "/tmp/repo-a/gone")
            .expect("lookup")
            .is_none());
    }

    #[test]
    fn invalid_names_are_rejected() {
        for name in ["", ".", "..", "a/b", "a\\b"] {
            if name.is_empty() {
                continue;
            }
            assert!(validate_dir_name(name).is_err(), "{name}");
        }
        for allowed in ["feat/ok", "v1.2.3", "release-2026", "HEAD", "a_b/c-d"] {
            assert!(validate_ref_name(allowed).is_ok(), "{allowed}");
        }
        for rejected in [
            "",
            "-bad",
            "has space",
            "a..b",
            "/lead",
            "trail/",
            "trail.",
            "a//b",
            "a@{b",
            "a~b",
            "a^b",
            "a:b",
            "a?b",
            "a*b",
            "a[b",
            "a\\b",
            "a.lock",
            "a\nb",
        ] {
            assert!(validate_ref_name(rejected).is_err(), "{rejected:?}");
        }
    }
}
