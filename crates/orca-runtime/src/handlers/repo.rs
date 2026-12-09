//! The `repo.*` method family.

use std::path::{Path, PathBuf};

use orca_proto::{codes, RpcError};
use orca_store::repos::{self, NewRepo, RepoRow};
use orca_store::worktrees::{self, NewWorktree};
use serde_json::{json, Map, Value};

use crate::handlers::{git, new_id, open_store, params, register_async, selectors};
use crate::registry::{HandlerContext, Registry};
use crate::{ids, time};

/// Register every `repo.*` method.
pub fn register(registry: &mut Registry, context: &HandlerContext) {
    register_async(registry, "repo.list", context, list);
    register_async(registry, "repo.add", context, add);
    register_async(registry, "repo.show", context, show);
    register_async(registry, "repo.update", context, update);
    register_async(registry, "repo.setHidden", context, set_hidden);
    register_async(registry, "repo.setBaseRef", context, set_base_ref);
    register_async(registry, "repo.searchRefs", context, search_refs);
}

/// How many refs `repo.searchRefs` returns unless the caller asks for fewer.
const DEFAULT_REF_LIMIT: u64 = 50;

async fn list(_context: HandlerContext, _params: Option<Value>) -> Result<Value, RpcError> {
    let store = open_store(&_context)?;
    let rows = repos::list(store.connection()).map_err(selectors::store_error)?;
    Ok(json!({
        "repos": rows.iter().map(repo_json).collect::<Vec<_>>(),
    }))
}

async fn add(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let raw_path = params::required_str(&params, "path")?;
    let path = canonical_directory(&raw_path)?;
    let kind = params::optional_str(&params, "kind")?.unwrap_or_else(|| "git".to_owned());
    if kind != "git" && kind != "folder" {
        return Err(params::invalid("kind", "must be \"git\" or \"folder\""));
    }

    let store = open_store(&context)?;
    let path_text = path.display().to_string();
    if let Some(existing) =
        repos::find_by_path(store.connection(), &path_text).map_err(selectors::store_error)?
    {
        return Ok(json!({"repo": repo_json(&existing)}));
    }

    let base_ref = if kind == "git" {
        let root = git::repo_root(&path).await?;
        if root.as_deref() != Some(path.as_path()) {
            return Err(RpcError::new(
                codes::INVALID_ARGUMENT,
                format!("Not a valid git repository: {path_text}"),
            ));
        }
        Some(git::default_branch(&path).await?)
    } else {
        None
    };

    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| params::invalid("path", "must name a directory"))?;
    let id = new_id(ids::repo_id())?;
    let now = time::now_millis();

    let inserted = repos::insert(
        store.connection(),
        &NewRepo {
            id: &id,
            name: &name,
            path: &path_text,
            kind: &kind,
            base_ref: base_ref.as_deref(),
            created_at: now,
        },
    )
    .map_err(selectors::store_error)?;

    // Every repository has a root working tree row so `current` resolves from
    // inside it and a worktree list shows the checkout the user already has.
    let root_branch = base_ref.clone().unwrap_or_else(|| "main".to_owned());
    let root_id = worktree_id(&inserted.id, &path);
    let root = NewWorktree {
        id: &root_id,
        repo_id: &inserted.id,
        name: &root_branch,
        display_name: Some(&root_branch),
        path: &path_text,
        branch: &root_branch,
        identity_key: &root_id,
        parent_worktree_id: None,
        created_at: now,
    };
    // A folder project has no Git root to add, but still needs the row.
    if worktrees::find_by_id(store.connection(), &root_id)
        .map_err(selectors::store_error)?
        .is_none()
    {
        worktrees::insert(store.connection(), &root).map_err(selectors::store_error)?;
    }

    Ok(json!({"repo": repo_json(&inserted)}))
}

async fn show(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let selector = params::required_str(&params, "repo")?;
    let store = open_store(&context)?;
    let repo = selectors::repo(store.connection(), &selector)?;
    Ok(json!({"repo": repo_json(&repo)}))
}

async fn update(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let selector = params::required_str(&params, "repo")?;
    let updates = params::optional_object(&params, "updates")?;
    let visibility = params::nullable_str(&updates, "externalWorktreeVisibility")?;
    let browser_profile = params::nullable_str(&updates, "browserProfileId")?;

    let store = open_store(&context)?;
    let repo = selectors::repo(store.connection(), &selector)?;
    if let Some(value) = visibility {
        if let Some(value) = value.as_deref() {
            if value != "show" && value != "hide" {
                return Err(params::invalid(
                    "externalWorktreeVisibility",
                    "must be \"show\", \"hide\" or null",
                ));
            }
        }
        repos::set_external_worktree_visibility(store.connection(), &repo.id, value.as_deref())
            .map_err(selectors::store_error)?;
    }
    if let Some(value) = browser_profile {
        repos::set_browser_profile(store.connection(), &repo.id, value.as_deref())
            .map_err(selectors::store_error)?;
    }
    let updated = repos::find_by_id(store.connection(), &repo.id)
        .map_err(selectors::store_error)?
        .ok_or_else(|| selector_gone(&repo.id))?;
    Ok(json!({"repo": repo_json(&updated)}))
}

async fn set_hidden(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let selector = params::required_str(&params, "repo")?;
    let hidden = params::required_bool(&params, "hidden")?;
    let store = open_store(&context)?;
    let repo = selectors::repo(store.connection(), &selector)?;
    let hidden_at = hidden.then(time::now_millis);
    repos::set_hidden(store.connection(), &repo.id, hidden_at).map_err(selectors::store_error)?;
    let updated = repos::find_by_id(store.connection(), &repo.id)
        .map_err(selectors::store_error)?
        .ok_or_else(|| selector_gone(&repo.id))?;
    Ok(json!({"repo": repo_json(&updated)}))
}

async fn set_base_ref(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let selector = params::required_str(&params, "repo")?;
    let base_ref = params::required_str(&params, "ref")?;
    super::worktree::validate_ref("ref", &base_ref)?;
    let store = open_store(&context)?;
    let repo = selectors::repo(store.connection(), &selector)?;
    repos::set_base_ref(store.connection(), &repo.id, &base_ref).map_err(selectors::store_error)?;
    Ok(json!({}))
}

async fn search_refs(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params::object(params)?;
    let selector = params::required_str(&params, "repo")?;
    let query = params::optional_str(&params, "query")?.unwrap_or_default();
    let limit = params::optional_u64(&params, "limit")?.unwrap_or(DEFAULT_REF_LIMIT);

    let store = open_store(&context)?;
    let repo = selectors::repo(store.connection(), &selector)?;
    if repo.kind != "git" {
        return Err(RpcError::new(
            codes::INVALID_ARGUMENT,
            format!("repo {} is not a Git repository", repo.name),
        ));
    }
    let refs = git::refs(Path::new(&repo.path)).await?;
    let needle = query.to_lowercase();
    let matched: Vec<String> = refs
        .into_iter()
        .filter(|name| {
            needle.is_empty()
                || name.to_lowercase().contains(&needle)
                || short_ref(name).to_lowercase().contains(&needle)
        })
        .collect();
    let truncated = matched.len() as u64 > limit;
    let refs: Vec<String> = matched.into_iter().take(limit as usize).collect();
    let mut result = Map::new();
    result.insert("refs".into(), json!(refs));
    result.insert("truncated".into(), json!(truncated));
    Ok(Value::Object(result))
}

/// The wire shape the CLI reads: `{id, kind, name, path}` plus optional
/// settings, with `displayName` for its human-readable listing.
fn repo_json(repo: &RepoRow) -> Value {
    json!({
        "id": repo.id,
        "kind": repo.kind,
        "name": repo.name,
        "displayName": repo.name,
        "path": repo.path,
        "baseRef": repo.base_ref,
        "hiddenAt": repo.hidden_at,
        "externalWorktreeVisibility": repo.external_worktree_visibility,
        "browserProfileId": repo.browser_profile_id,
    })
}

/// `<repo-id>::<path>`: the full worktree id shape the CLI documents.
fn worktree_id(repo_id: &str, path: &Path) -> String {
    format!("{repo_id}::{}", path.display())
}

fn canonical_directory(raw: &str) -> Result<PathBuf, RpcError> {
    let path = PathBuf::from(raw);
    let canonical = std::fs::canonicalize(&path).map_err(|error| {
        RpcError::new(
            codes::INVALID_ARGUMENT,
            format!("path {raw:?} could not be resolved: {error}"),
        )
    })?;
    if !canonical.is_dir() {
        return Err(RpcError::new(
            codes::INVALID_ARGUMENT,
            format!("path {raw:?} is not a directory"),
        ));
    }
    Ok(canonical)
}

fn short_ref(name: &str) -> &str {
    name.strip_prefix("refs/heads/")
        .or_else(|| name.strip_prefix("refs/remotes/"))
        .or_else(|| name.strip_prefix("refs/tags/"))
        .unwrap_or(name)
}

fn selector_gone(id: &str) -> RpcError {
    RpcError::new(
        codes::INTERNAL_ERROR,
        format!("repo {id} disappeared during the request"),
    )
}
