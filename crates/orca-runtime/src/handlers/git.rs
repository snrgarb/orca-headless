//! Git access through the `git` CLI.
//!
//! Worktrees are Git's own concept, so driving `git worktree` keeps the on-disk
//! result faithful and adds no dependency. Every call runs with a cleared
//! environment, no interactive prompts, no credential helpers, and no shell:
//! arguments are passed as an argv array.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use orca_proto::{codes, RpcError};

/// The outcome of one `git` invocation. A non-zero exit is data, not an error,
/// so callers can interpret it (for example "not a git repository").
#[derive(Debug)]
pub struct GitOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

impl GitOutput {
    /// The message to show a caller: stderr when present, else stdout.
    pub fn message(&self) -> String {
        let stderr = self.stderr.trim();
        if !stderr.is_empty() {
            return stderr.to_owned();
        }
        self.stdout.trim().to_owned()
    }
}

/// Run `git` with the runtime's controlled environment.
pub async fn run(args: Vec<String>) -> Result<GitOutput, RpcError> {
    tokio::task::spawn_blocking(move || spawn_git(&args))
        .await
        .map_err(|error| {
            RpcError::new(
                codes::INTERNAL_ERROR,
                format!("git task failed unexpectedly: {error}"),
            )
        })?
}

fn spawn_git(args: &[String]) -> Result<GitOutput, RpcError> {
    let output = Command::new("git")
        .args([
            "--no-pager",
            "-c",
            "credential.helper=",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .env_clear()
        // `git` is invoked by absolute capability through PATH, never through a
        // shell. The caller's environment (including ORCA_* and credential
        // helpers) must not leak in.
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| {
            RpcError::new(codes::INTERNAL_ERROR, format!("could not run git: {error}"))
        })?;
    Ok(GitOutput {
        success: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// The repository root for `path`, if `path` is itself a Git working tree.
pub async fn repo_root(path: &Path) -> Result<Option<PathBuf>, RpcError> {
    let output = run(vec![
        "-C".into(),
        path.display().to_string(),
        "rev-parse".into(),
        "--show-toplevel".into(),
    ])
    .await?;
    if !output.success {
        return Ok(None);
    }
    let root = output.stdout.trim();
    if root.is_empty() {
        return Ok(None);
    }
    Ok(Some(canonical(root)))
}

/// The branch HEAD names, or `main` when the repository is unborn.
pub async fn default_branch(repo: &Path) -> Result<String, RpcError> {
    let output = run(vec![
        "-C".into(),
        repo.display().to_string(),
        "symbolic-ref".into(),
        "--quiet".into(),
        "--short".into(),
        "HEAD".into(),
    ])
    .await?;
    if output.success {
        let branch = output.stdout.trim();
        if !branch.is_empty() {
            return Ok(branch.to_owned());
        }
    }
    Ok("main".to_owned())
}

/// True when `name` is an existing local branch in `repo`.
///
/// A branch, not just any rev: `HEAD`, a tag or a sha must not be treated as a
/// branch name, or `git worktree add` would check the commit out detached while
/// the store records the rev as the worktree's branch.
///
/// `--` keeps a name such as `--upload-pack=x` from being read as an option, and
/// `refs/heads/` pins the lookup to local branches.
pub async fn ref_exists(repo: &Path, name: &str) -> Result<bool, RpcError> {
    let output = run(vec![
        "-C".into(),
        repo.display().to_string(),
        "show-ref".into(),
        "--verify".into(),
        "--quiet".into(),
        "--".into(),
        format!("refs/heads/{name}"),
    ])
    .await?;
    Ok(output.success)
}

/// True when `rev` (a branch, tag, sha or rev expression) names a commit.
pub async fn commit_exists(repo: &Path, rev: &str) -> Result<bool, RpcError> {
    let output = run(vec![
        "-C".into(),
        repo.display().to_string(),
        "rev-parse".into(),
        "--verify".into(),
        "--quiet".into(),
        "--end-of-options".into(),
        format!("{rev}^{{commit}}"),
    ])
    .await?;
    Ok(output.success)
}

/// Create a linked worktree for `branch` at `path`.
///
/// An existing branch is checked out as-is (never recreated under the
/// directory's name); a new branch is created at `base`.
pub async fn create_worktree(
    repo: &Path,
    path: &Path,
    branch: &str,
    base: &str,
) -> Result<(), RpcError> {
    let branch_exists = ref_exists(repo, branch).await?;
    let mut args = vec![
        "-C".into(),
        repo.display().to_string(),
        "worktree".into(),
        "add".into(),
    ];
    if branch_exists {
        args.push("--".into());
        args.push(path.display().to_string());
        args.push(branch.to_owned());
    } else {
        let base = if base.is_empty() { "HEAD" } else { base };
        args.push("-b".into());
        args.push(branch.to_owned());
        args.push("--".into());
        args.push(path.display().to_string());
        args.push(base.to_owned());
    }
    let output = run(args).await?;
    if output.success {
        return Ok(());
    }
    Err(RpcError::new(
        codes::INVALID_ARGUMENT,
        format!("git worktree add failed: {}", output.message()),
    ))
}

/// Remove the linked worktree at `path`, keeping its branch.
///
/// A missing `path` counts as absent only when the directory really is gone;
/// Git's message alone can mention a missing file for a checkout that is still
/// there. A stale administrative entry is then pruned.
pub async fn remove_worktree(repo: &Path, path: &Path, force: bool) -> Result<(), RpcError> {
    let mut args = vec![
        "-C".into(),
        repo.display().to_string(),
        "worktree".into(),
        "remove".into(),
    ];
    if force {
        args.push("--force".into());
    }
    args.push("--".into());
    args.push(path.display().to_string());
    let output = run(args).await?;
    if output.success {
        return Ok(());
    }
    if !path.exists() {
        prune_worktrees(repo).await?;
        return Ok(());
    }
    Err(RpcError::new(
        codes::INVALID_ARGUMENT,
        format!("git worktree remove failed: {}", output.message()),
    ))
}

/// Drop administrative entries for worktrees whose directories are gone.
pub async fn prune_worktrees(repo: &Path) -> Result<(), RpcError> {
    let output = run(vec![
        "-C".into(),
        repo.display().to_string(),
        "worktree".into(),
        "prune".into(),
    ])
    .await?;
    if output.success {
        return Ok(());
    }
    Err(RpcError::new(
        codes::INTERNAL_ERROR,
        format!("git worktree prune failed: {}", output.message()),
    ))
}

/// One entry of `git worktree list --porcelain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeEntry {
    pub path: PathBuf,
    /// The checked-out branch, or `None` for a detached HEAD.
    pub branch: Option<String>,
}

/// Every worktree Git knows for `repo`, parsed from `--porcelain -z` so paths
/// with spaces or quotes need no special handling.
pub async fn list_worktrees(repo: &Path) -> Result<Vec<WorktreeEntry>, RpcError> {
    let output = run(vec![
        "-C".into(),
        repo.display().to_string(),
        "worktree".into(),
        "list".into(),
        "--porcelain".into(),
        "-z".into(),
    ])
    .await?;
    if !output.success {
        return Err(RpcError::new(
            codes::INTERNAL_ERROR,
            format!("git worktree list failed: {}", output.message()),
        ));
    }
    Ok(parse_worktree_list(&output.stdout))
}

/// Parse the NUL-separated `worktree list --porcelain -z` records.
fn parse_worktree_list(stdout: &str) -> Vec<WorktreeEntry> {
    let mut entries = Vec::new();
    let mut entry: Option<WorktreeEntry> = None;
    for field in stdout.split('\0') {
        if field.is_empty() {
            if let Some(entry) = entry.take() {
                entries.push(entry);
            }
            continue;
        }
        if let Some(path) = field.strip_prefix("worktree ") {
            if let Some(entry) = entry.take() {
                entries.push(entry);
            }
            entry = Some(WorktreeEntry {
                path: PathBuf::from(path),
                branch: None,
            });
        } else if let Some(branch) = field.strip_prefix("branch ") {
            if let Some(entry) = entry.as_mut() {
                entry.branch = Some(
                    branch
                        .strip_prefix("refs/heads/")
                        .unwrap_or(branch)
                        .to_owned(),
                );
            }
        }
    }
    if let Some(entry) = entry {
        entries.push(entry);
    }
    entries
}

/// True when `path` is a registered worktree of `repo` with `branch` checked
/// out. Used to adopt an orphaned checkout whose store row was never written.
pub async fn registered_worktree(repo: &Path, path: &Path, branch: &str) -> Result<bool, RpcError> {
    let wanted = canonical(path);
    Ok(list_worktrees(repo)
        .await?
        .into_iter()
        .any(|entry| canonical(&entry.path) == wanted && entry.branch.as_deref() == Some(branch)))
}

/// Every ref under `refs/heads`, `refs/remotes` and `refs/tags`.
pub async fn refs(repo: &Path) -> Result<Vec<String>, RpcError> {
    let output = run(vec![
        "-C".into(),
        repo.display().to_string(),
        "for-each-ref".into(),
        "--format=%(refname)".into(),
        "refs/heads".into(),
        "refs/remotes".into(),
        "refs/tags".into(),
    ])
    .await?;
    if !output.success {
        return Err(RpcError::new(
            codes::INTERNAL_ERROR,
            format!("git for-each-ref failed: {}", output.message()),
        ));
    }
    Ok(output
        .stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Canonicalise a path, falling back to the given path when it does not exist.
pub fn canonical(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(args: &[&str], cwd: &Path) {
        let status = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} failed");
    }

    #[tokio::test]
    async fn detects_a_repository_and_creates_a_worktree() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).expect("mkdir");
        git(&["init", "-b", "main"], &repo);
        git(&["commit", "--allow-empty", "-m", "init"], &repo);

        assert_eq!(
            repo_root(&repo).await.expect("repo root"),
            Some(canonical(&repo))
        );
        assert_eq!(default_branch(&repo).await.expect("branch"), "main");

        let worktree = dir.path().join("wt");
        create_worktree(&repo, &worktree, "feat/t", "main")
            .await
            .expect("create");
        assert!(worktree.join(".git").is_file());
        assert!(ref_exists(&repo, "feat/t").await.expect("ref"));

        remove_worktree(&repo, &worktree, true)
            .await
            .expect("remove");
        assert!(!worktree.exists());
        assert!(
            ref_exists(&repo, "feat/t").await.expect("ref"),
            "removing a worktree keeps its branch"
        );
    }

    #[tokio::test]
    async fn ref_exists_only_accepts_local_branches() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).expect("mkdir");
        git(&["init", "-b", "main"], &repo);
        git(&["commit", "--allow-empty", "-m", "init"], &repo);
        git(&["branch", "existing"], &repo);
        git(&["tag", "v1"], &repo);
        let head = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .expect("rev-parse")
                .stdout,
        )
        .expect("utf8")
        .trim()
        .to_owned();

        assert!(ref_exists(&repo, "main").await.expect("main"));
        assert!(ref_exists(&repo, "existing").await.expect("existing"));
        // A tag, `HEAD`, a sha or an option must not pass for a branch: the
        // worktree create would check them out detached.
        for not_a_branch in ["v1", "HEAD", head.as_str(), "--upload-pack=x"] {
            assert!(
                !ref_exists(&repo, not_a_branch).await.expect("ref"),
                "{not_a_branch:?} is not a local branch"
            );
        }
    }

    #[tokio::test]
    async fn a_plain_directory_is_not_a_repository() {
        let dir = tempfile::tempdir().expect("temp dir");
        assert_eq!(repo_root(dir.path()).await.expect("repo root"), None);
    }

    #[tokio::test]
    async fn an_existing_branch_is_checked_out_without_creating_a_new_one() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).expect("mkdir");
        git(&["init", "-b", "main"], &repo);
        git(&["commit", "--allow-empty", "-m", "init"], &repo);
        git(&["branch", "existing"], &repo);

        let worktree = dir.path().join("n9");
        create_worktree(&repo, &worktree, "existing", "main")
            .await
            .expect("create");

        let head = run(vec![
            "-C".into(),
            worktree.display().to_string(),
            "rev-parse".into(),
            "--abbrev-ref".into(),
            "HEAD".into(),
        ])
        .await
        .expect("rev-parse");
        assert!(head.success);
        assert_eq!(head.stdout.trim(), "existing");
        let branches = run(vec![
            "-C".into(),
            repo.display().to_string(),
            "for-each-ref".into(),
            "--format=%(refname:short)".into(),
            "refs/heads".into(),
        ])
        .await
        .expect("branches")
        .stdout;
        assert_eq!(
            branches.lines().collect::<Vec<_>>(),
            vec!["existing", "main"]
        );
    }

    #[tokio::test]
    async fn worktree_list_reports_paths_and_branches() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).expect("mkdir");
        git(&["init", "-b", "main"], &repo);
        git(&["commit", "--allow-empty", "-m", "init"], &repo);
        let worktree = dir.path().join("linked");
        create_worktree(&repo, &worktree, "feat/listed", "main")
            .await
            .expect("create");

        let entries = list_worktrees(&repo).await.expect("list");
        assert_eq!(entries.len(), 2, "{entries:?}");
        assert!(entries
            .iter()
            .any(|entry| entry.branch.as_deref() == Some("feat/listed")));
        assert!(registered_worktree(&repo, &worktree, "feat/listed")
            .await
            .expect("registered"));
        assert!(!registered_worktree(&repo, &worktree, "main")
            .await
            .expect("registered"));

        git(&["checkout", "--detach"], &worktree);
        let entries = list_worktrees(&repo).await.expect("list");
        assert!(entries
            .iter()
            .any(|entry| entry.path == canonical(&worktree) && entry.branch.is_none()));
    }

    #[tokio::test]
    async fn a_missing_worktree_is_pruned_instead_of_failing() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).expect("mkdir");
        git(&["init", "-b", "main"], &repo);
        git(&["commit", "--allow-empty", "-m", "init"], &repo);
        let worktree = dir.path().join("gone");
        create_worktree(&repo, &worktree, "feat/gone", "main")
            .await
            .expect("create");
        std::fs::remove_dir_all(&worktree).expect("remove by hand");

        remove_worktree(&repo, &worktree, false)
            .await
            .expect("missing checkout is absent");
        assert_eq!(list_worktrees(&repo).await.expect("list").len(), 1);
    }

    #[tokio::test]
    async fn rev_expressions_are_valid_bases() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).expect("mkdir");
        git(&["init", "-b", "main"], &repo);
        git(&["commit", "--allow-empty", "-m", "one"], &repo);
        git(&["commit", "--allow-empty", "-m", "two"], &repo);

        assert!(commit_exists(&repo, "HEAD~1").await.expect("exists"));
        assert!(commit_exists(&repo, "main^").await.expect("exists"));
        assert!(!commit_exists(&repo, "no-such-rev").await.expect("exists"));
        assert!(!commit_exists(&repo, "--upload-pack=x")
            .await
            .expect("option-like revs are data, not options"));
    }
}
