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

/// True when `name` resolves to a commit in `repo`.
pub async fn ref_exists(repo: &Path, name: &str) -> Result<bool, RpcError> {
    let output = run(vec![
        "-C".into(),
        repo.display().to_string(),
        "rev-parse".into(),
        "--verify".into(),
        "--quiet".into(),
        format!("{name}^{{commit}}"),
    ])
    .await?;
    Ok(output.success)
}

/// Create a linked worktree for `branch` at `path`.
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
        args.push(path.display().to_string());
    } else {
        let base = if base.is_empty() { "HEAD" } else { base };
        args.push("-b".into());
        args.push(branch.to_owned());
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
    args.push(path.display().to_string());
    let output = run(args).await?;
    if output.success || already_absent(&output.message()) {
        return Ok(());
    }
    Err(RpcError::new(
        codes::INVALID_ARGUMENT,
        format!("git worktree remove failed: {}", output.message()),
    ))
}

/// True when Git's complaint means the checkout is already gone.
fn already_absent(message: &str) -> bool {
    message.contains("is not a working tree")
        || message.contains("not a working tree")
        || message.contains("No such file or directory")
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
    async fn a_plain_directory_is_not_a_repository() {
        let dir = tempfile::tempdir().expect("temp dir");
        assert_eq!(repo_root(dir.path()).await.expect("repo root"), None);
    }
}
