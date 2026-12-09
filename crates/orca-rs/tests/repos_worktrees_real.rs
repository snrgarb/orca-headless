//! TC-03 and TC-04 against the real `orca-rs serve` binary and the stock CLI.
//!
//! TC-03: repos and worktrees written through the CLI are still there after the
//! runtime stops and starts on the same data folder.
//! TC-04: creating, listing, showing and removing worktrees works through the
//! selector forms the CLI documents, and removal keeps the Git branch.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use orca_conformance::harness::CliOutput;
use orca_conformance::Harness;
use serde_json::Value;

/// Spawn `orca-rs serve` in the harness's isolated data folder.
fn spawn_runtime(harness: &mut Harness) -> Result<()> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_orca-rs"));
    command
        .arg("serve")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    harness.spawn_runtime(&mut command)?;
    Ok(())
}

/// Run `git` in `cwd` with no user or system configuration.
fn git(cwd: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "orca-rs tests")
        .env("GIT_AUTHOR_EMAIL", "tests@example.com")
        .env("GIT_COMMITTER_NAME", "orca-rs tests")
        .env("GIT_COMMITTER_EMAIL", "tests@example.com")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .with_context(|| format!("run git {args:?}"))?;
    if !output.status.success() {
        bail!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Create a Git repository with a `main` branch and one commit.
fn init_repo(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)?;
    git(path, &["init", "-b", "main"])?;
    git(path, &["commit", "--allow-empty", "-m", "init"])?;
    Ok(())
}

/// Run a stock-CLI command that must succeed, and return its `result`.
fn orca(harness: &Harness, args: &[&str]) -> Result<Value> {
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let output = harness.run_cli(&args)?;
    result_of(&args, output)
}

fn result_of(args: &[String], output: CliOutput) -> Result<Value> {
    let envelope = output.json().unwrap_or_else(|error| {
        panic!(
            "orca {args:?} did not print a JSON envelope ({error}); stdout: {} stderr: {}",
            output.stdout, output.stderr
        )
    });
    if envelope["ok"] != true {
        bail!(
            "orca {args:?} failed: {} (stderr: {})",
            envelope["error"],
            output.stderr.trim()
        );
    }
    Ok(envelope["result"].clone())
}

fn string_at<'a>(value: &'a Value, pointer: &str) -> Result<&'a str> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .with_context(|| format!("{pointer} is not a string in {value}"))
}

fn worktree_ids(result: &Value) -> Vec<String> {
    result["worktrees"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row["id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn tc03_repos_and_worktrees_survive_a_restart() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        eprintln!("skipping TC-03: {}", harness.cli().unavailable_reason());
        return Ok(());
    }
    spawn_runtime(&mut harness)?;

    let repo_path = harness.data_dir().join("tc03-project");
    let repo_text = repo_path.display().to_string();
    init_repo(&repo_path)?;

    let added = orca(&harness, &["repo", "add", "--path", &repo_text, "--json"])?;
    let repo_id = string_at(&added, "/repo/id")?.to_owned();
    assert_eq!(string_at(&added, "/repo/path")?, repo_text);
    assert_eq!(string_at(&added, "/repo/kind")?, "git");

    let listed = orca(&harness, &["repo", "list", "--json"])?;
    let repos = listed["repos"].as_array().context("repos is an array")?;
    assert_eq!(repos.len(), 1, "one repo registered: {listed}");

    let created = orca(
        &harness,
        &[
            "worktree",
            "create",
            "--repo",
            "name:tc03-project",
            "--name",
            "feature-one",
            "--json",
        ],
    )?;
    let worktree_id = string_at(&created, "/worktree/id")?.to_owned();
    let worktree_path = string_at(&created, "/worktree/path")?.to_owned();
    assert_eq!(string_at(&created, "/worktree/repoId")?, repo_id);
    assert_eq!(string_at(&created, "/worktree/branch")?, "feature-one");
    assert!(
        Path::new(&worktree_path).is_dir(),
        "the checkout exists at {worktree_path}"
    );

    // The runtime stops with the row committed; the next process reads it back.
    harness.stop_runtime();
    spawn_runtime(&mut harness)?;

    let listed = orca(&harness, &["worktree", "list", "--json"])?;
    assert!(
        worktree_ids(&listed).contains(&worktree_id),
        "worktree {worktree_id} survived the restart: {listed}"
    );
    let shown = orca(
        &harness,
        &[
            "worktree",
            "show",
            "--worktree",
            &format!("id:{worktree_id}"),
            "--json",
        ],
    )?;
    assert_eq!(string_at(&shown, "/worktree/id")?, worktree_id);
    assert_eq!(string_at(&shown, "/worktree/branch")?, "feature-one");

    let repos = orca(&harness, &["repo", "list", "--json"])?;
    assert_eq!(
        string_at(&repos, "/repos/0/id")?,
        repo_id,
        "the repo survived the restart"
    );
    Ok(())
}

#[test]
fn tc04_removal_keeps_the_branch_and_selectors_resolve() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        eprintln!("skipping TC-04: {}", harness.cli().unavailable_reason());
        return Ok(());
    }
    spawn_runtime(&mut harness)?;

    let repo_path = harness.data_dir().join("tc04-project");
    let repo_text = repo_path.display().to_string();
    init_repo(&repo_path)?;
    orca(&harness, &["repo", "add", "--path", &repo_text, "--json"])?;

    let created = orca(
        &harness,
        &[
            "worktree",
            "create",
            "--repo",
            "name:tc04-project",
            "--name",
            "keeper",
            "--branch",
            "feat/keep",
            "--json",
        ],
    )?;
    let worktree_id = string_at(&created, "/worktree/id")?.to_owned();
    let worktree_path = string_at(&created, "/worktree/path")?.to_owned();

    // Every selector form the CLI documents resolves the same row.
    for selector in [
        format!("id:{worktree_id}"),
        "name:keeper".to_owned(),
        "branch:feat/keep".to_owned(),
        format!("path:{worktree_path}"),
    ] {
        let shown = orca(
            &harness,
            &["worktree", "show", "--worktree", &selector, "--json"],
        )?;
        assert_eq!(
            string_at(&shown, "/worktree/id")?,
            worktree_id,
            "selector {selector}"
        );
    }

    // `current` is resolved by the CLI from the caller's directory.
    let output = harness.run_cli_in(
        Path::new(&worktree_path),
        &["worktree".into(), "current".into(), "--json".into()],
    )?;
    let current = result_of(&["worktree current".into()], output)?;
    assert_eq!(string_at(&current, "/worktree/id")?, worktree_id);

    let renamed = orca(
        &harness,
        &[
            "worktree",
            "set",
            "--worktree",
            "name:keeper",
            "--display-name",
            "Feature Keeper",
            "--json",
        ],
    )?;
    assert_eq!(
        string_at(&renamed, "/worktree/displayName")?,
        "Feature Keeper"
    );
    let by_display = orca(
        &harness,
        &[
            "worktree",
            "show",
            "--worktree",
            "name:Feature Keeper",
            "--json",
        ],
    )?;
    assert_eq!(string_at(&by_display, "/worktree/id")?, worktree_id);

    orca(
        &harness,
        &["worktree", "rm", "--worktree", "name:keeper", "--json"],
    )?;
    assert!(
        !Path::new(&worktree_path).exists(),
        "the checkout directory is gone"
    );
    assert_eq!(
        git(
            &repo_path,
            &["rev-parse", "--verify", "refs/heads/feat/keep"]
        )?,
        git(&repo_path, &["rev-parse", "feat/keep"])?,
        "the branch and its commit are kept after removal"
    );
    let listed = orca(&harness, &["worktree", "list", "--json"])?;
    assert!(!worktree_ids(&listed).contains(&worktree_id));

    // A selector that matches nothing is a structured error, not a crash.
    let args = ["repo", "show", "--repo", "id:does-not-exist", "--json"];
    let output = harness.run_cli(&args.map(str::to_owned))?;
    assert_ne!(output.exit_code(), Some(0));
    let envelope = output.json()?;
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["error"]["code"], "selector_not_found");
    Ok(())
}

#[test]
fn create_is_idempotent_and_honours_parent_base_and_repo_metadata() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        eprintln!(
            "skipping the parent/base/metadata half of TC-04: {}",
            harness.cli().unavailable_reason()
        );
        return Ok(());
    }
    spawn_runtime(&mut harness)?;

    let repo_path = harness.data_dir().join("tc04-meta");
    let repo_text = repo_path.display().to_string();
    init_repo(&repo_path)?;
    git(&repo_path, &["checkout", "-b", "develop"])?;
    git(
        &repo_path,
        &["commit", "--allow-empty", "-m", "develop work"],
    )?;
    let develop_sha = git(&repo_path, &["rev-parse", "HEAD"])?;
    git(&repo_path, &["checkout", "main"])?;
    orca(&harness, &["repo", "add", "--path", &repo_text, "--json"])?;

    let parent = orca(
        &harness,
        &[
            "worktree",
            "create",
            "--repo",
            "name:tc04-meta",
            "--name",
            "parent",
            "--json",
        ],
    )?;
    let parent_id = string_at(&parent, "/worktree/id")?.to_owned();

    // A retry with the same name returns the same row, not a second checkout.
    let retried = orca(
        &harness,
        &[
            "worktree",
            "create",
            "--repo",
            "name:tc04-meta",
            "--name",
            "parent",
            "--json",
        ],
    )?;
    assert_eq!(string_at(&retried, "/worktree/id")?, parent_id);

    let child = orca(
        &harness,
        &[
            "worktree",
            "create",
            "--repo",
            "name:tc04-meta",
            "--name",
            "child",
            "--parent-worktree",
            "name:parent",
            "--json",
        ],
    )?;
    assert_eq!(string_at(&child, "/worktree/parentWorktreeId")?, parent_id);
    let child_path = PathBuf::from(string_at(&child, "/worktree/path")?);

    // `--base-branch` starts the new branch at that ref, not at `main`.
    let based = orca(
        &harness,
        &[
            "worktree",
            "create",
            "--repo",
            "name:tc04-meta",
            "--name",
            "based",
            "--branch",
            "feat/from-develop",
            "--base-branch",
            "develop",
            "--json",
        ],
    )?;
    let based_path = PathBuf::from(string_at(&based, "/worktree/path")?);
    assert_eq!(git(&based_path, &["rev-parse", "HEAD"])?, develop_sha);
    assert_ne!(
        git(&child_path, &["rev-parse", "HEAD"])?,
        develop_sha,
        "without --base-branch the worktree starts at main"
    );

    // Repo metadata round-trips through the CLI.
    orca(
        &harness,
        &[
            "repo",
            "set-base-ref",
            "--repo",
            "name:tc04-meta",
            "--ref",
            "develop",
            "--json",
        ],
    )?;
    let shown = orca(
        &harness,
        &["repo", "show", "--repo", "name:tc04-meta", "--json"],
    )?;
    assert_eq!(string_at(&shown, "/repo/baseRef")?, "develop");

    let hidden = orca(
        &harness,
        &["repo", "hide", "--repo", "name:tc04-meta", "--json"],
    )?;
    assert!(
        hidden["repo"]["hiddenAt"].is_i64(),
        "hide records a timestamp: {hidden}"
    );
    let visible = orca(
        &harness,
        &["repo", "unhide", "--repo", "name:tc04-meta", "--json"],
    )?;
    assert!(visible["repo"]["hiddenAt"].is_null());

    let refs = orca(
        &harness,
        &[
            "repo",
            "search-refs",
            "--repo",
            "name:tc04-meta",
            "--query",
            "from-develop",
            "--json",
        ],
    )?;
    let names: Vec<&str> = refs["refs"]
        .as_array()
        .context("refs is an array")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        names.contains(&"refs/heads/feat/from-develop"),
        "search finds the branch by name: {refs}"
    );
    Ok(())
}
