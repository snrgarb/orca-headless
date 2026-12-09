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
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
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
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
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
        format!("identity:{worktree_id}"),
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

    // `current` and `active` are resolved from the caller's directory.
    let output = harness.run_cli_in(
        Path::new(&worktree_path),
        &["worktree".into(), "current".into(), "--json".into()],
    )?;
    let current = result_of(&["worktree current".into()], output)?;
    assert_eq!(string_at(&current, "/worktree/id")?, worktree_id);
    for selector in ["current", "active"] {
        let output = harness.run_cli_in(
            Path::new(&worktree_path),
            &[
                "worktree".into(),
                "show".into(),
                "--worktree".into(),
                selector.into(),
                "--json".into(),
            ],
        )?;
        let shown = result_of(&[format!("worktree show {selector}")], output)?;
        assert_eq!(
            string_at(&shown, "/worktree/id")?,
            worktree_id,
            "{selector}"
        );
    }

    // Without a cwd outside any checkout, `current`/`active` cannot resolve.
    for selector in ["current", "active"] {
        let output = harness.run_cli(&[
            "worktree".into(),
            "show".into(),
            "--worktree".into(),
            selector.into(),
            "--json".into(),
        ])?;
        assert_ne!(output.exit_code(), Some(0), "{selector} without a cwd");
        assert_eq!(
            output.json()?["error"]["code"],
            "selector_not_found",
            "{selector} without a cwd"
        );
    }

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
        orca_conformance::cli::skip_cli(&format!(
            "the parent/base/metadata half of TC-04: {}",
            harness.cli().unavailable_reason()
        ))?;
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

/// Run one raw RPC through the unix socket, without the CLI in the way.
fn raw_call(harness: &Harness, method: &str, params: Option<Value>) -> Result<Value> {
    let runtime_file = harness.runtime_file()?;
    let mut frame = serde_json::json!({
        "id": format!("test-{method}"),
        "authToken": runtime_file.auth_token,
        "method": method,
    });
    if let Some(params) = params {
        frame["params"] = params;
    }
    let (reply, _closed) = harness.raw_request(&frame)?;
    assert_eq!(reply["ok"], true, "{method} reply: {reply}");
    Ok(reply["result"].clone())
}

/// The first answer of a CLI call that must fail, as an `(exit, error)` pair.
fn orca_error(harness: &Harness, args: &[&str]) -> Result<(Option<i32>, Value)> {
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let output = harness.run_cli(&args)?;
    let envelope = output.json()?;
    Ok((output.exit_code(), envelope["error"].clone()))
}

/// The checked-in branch inside a worktree.
fn head_branch(worktree: &Path) -> Result<String> {
    git(worktree, &["rev-parse", "--abbrev-ref", "HEAD"])
}

/// The branch names in a repository, sorted.
fn branch_names(repo: &Path) -> Result<Vec<String>> {
    let names = git(
        repo,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    )?;
    let mut names: Vec<String> = names.lines().map(str::to_owned).collect();
    names.sort();
    Ok(names)
}

/// Register `repo_path` and return the repo selector to use in later calls.
fn add_repo(harness: &Harness, repo_path: &Path) -> Result<String> {
    let text = repo_path.display().to_string();
    orca(harness, &["repo", "add", "--path", &text, "--json"])?;
    let name = repo_path
        .file_name()
        .context("repo path names a directory")?
        .to_string_lossy()
        .into_owned();
    Ok(format!("name:{name}"))
}

/// Item 1: an existing branch is checked out as-is, never recreated under the
/// new directory's name.
#[test]
fn existing_branch_is_checked_out_not_recreated() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    spawn_runtime(&mut harness)?;

    let repo_path = harness.data_dir().join("n9-repo");
    init_repo(&repo_path)?;
    git(&repo_path, &["branch", "existing"])?;
    let repo = add_repo(&harness, &repo_path)?;

    let created = orca(
        &harness,
        &[
            "worktree", "create", "--repo", &repo, "--name", "n9", "--branch", "existing", "--json",
        ],
    )?;
    let printed_branch = string_at(&created, "/worktree/branch")?;
    let worktree_path = PathBuf::from(string_at(&created, "/worktree/path")?);

    // The store answer and the real checkout agree.
    assert_eq!(printed_branch, "existing");
    assert_eq!(head_branch(&worktree_path)?, "existing");
    assert_eq!(
        branch_names(&repo_path)?,
        vec!["existing".to_owned(), "main".to_owned()],
        "no branch named after the directory was created"
    );
    let porcelain = git(&repo_path, &["worktree", "list", "--porcelain"])?;
    assert!(porcelain.contains("branch refs/heads/existing"));
    Ok(())
}

/// Item 2: `worktree.lineageList` reports the stored parent links.
#[test]
fn lineage_list_reports_parent_child_and_grandchild() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    spawn_runtime(&mut harness)?;

    let repo_path = harness.data_dir().join("lineage-repo");
    init_repo(&repo_path)?;
    let repo = add_repo(&harness, &repo_path)?;

    let parent = orca(
        &harness,
        &[
            "worktree", "create", "--repo", &repo, "--name", "parent", "--json",
        ],
    )?;
    let parent_id = string_at(&parent, "/worktree/id")?.to_owned();
    let child = orca(
        &harness,
        &[
            "worktree",
            "create",
            "--repo",
            &repo,
            "--name",
            "child",
            "--parent-worktree",
            "name:parent",
            "--json",
        ],
    )?;
    let child_id = string_at(&child, "/worktree/id")?.to_owned();
    let grandchild = orca(
        &harness,
        &[
            "worktree",
            "create",
            "--repo",
            &repo,
            "--name",
            "grandchild",
            "--parent-worktree",
            "name:child",
            "--json",
        ],
    )?;
    let grandchild_id = string_at(&grandchild, "/worktree/id")?.to_owned();

    // The CLI only asks for lineageList for cross-store parents, so ask the
    // socket directly, in the fixture shape.
    let result = raw_call(&harness, "worktree.lineageList", None)?;
    assert!(
        string_at(&result, "/installationId")?.starts_with("inst-"),
        "{result}"
    );
    let entries = result["entries"]
        .as_array()
        .context("entries is an array")?;
    assert_eq!(entries.len(), 2, "one link per child: {result}");
    let link = |child_id: &str| {
        entries
            .iter()
            .find(|entry| entry["worktreeId"] == child_id)
            .cloned()
            .with_context(|| format!("no lineage entry for {child_id}"))
    };
    assert_eq!(link(&child_id)?["parentWorktreeId"], parent_id);
    assert_eq!(link(&grandchild_id)?["parentWorktreeId"], child_id);
    assert_eq!(link(&child_id)?["parentWorktreeInstanceId"], parent_id);
    assert_eq!(link(&grandchild_id)?["parentWorktreeInstanceId"], child_id);
    Ok(())
}

/// Item 3: one name in two repos is a clear error, not the first row.
#[test]
fn a_name_in_two_repos_is_an_ambiguous_selector_error() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    spawn_runtime(&mut harness)?;

    let mut ids = Vec::new();
    for repo_name in ["repo-a", "repo-b"] {
        let repo_path = harness.data_dir().join(repo_name);
        init_repo(&repo_path)?;
        let repo = add_repo(&harness, &repo_path)?;
        let created = orca(
            &harness,
            &[
                "worktree", "create", "--repo", &repo, "--name", "feat", "--json",
            ],
        )?;
        ids.push(string_at(&created, "/worktree/id")?.to_owned());
    }

    let (exit, error) = orca_error(
        &harness,
        &["worktree", "show", "--worktree", "name:feat", "--json"],
    )?;
    assert_eq!(exit, Some(1), "{error}");
    assert_eq!(error["code"], "invalid_argument", "{error}");
    for id in &ids {
        assert!(
            error["message"]
                .as_str()
                .is_some_and(|text| text.contains(id)),
            "the error lists {id}: {error}"
        );
    }
    Ok(())
}

/// Item 4: identical concurrent creates all succeed and return one row.
#[test]
fn concurrent_identical_creates_are_idempotent() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    spawn_runtime(&mut harness)?;

    let repo_path = harness.data_dir().join("race-repo");
    init_repo(&repo_path)?;
    let repo = add_repo(&harness, &repo_path)?;

    let ids = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..5)
            .map(|_| {
                let harness = &harness;
                let repo = repo.clone();
                scope.spawn(move || -> Result<String> {
                    let created = orca(
                        harness,
                        &[
                            "worktree", "create", "--repo", &repo, "--name", "race", "--json",
                        ],
                    )?;
                    Ok(string_at(&created, "/worktree/id")?.to_owned())
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("create thread"))
            .collect::<Result<Vec<_>>>()
    })?;

    assert_eq!(ids.len(), 5);
    assert!(
        ids.windows(2).all(|pair| pair[0] == pair[1]),
        "every create returns the same worktree: {ids:?}"
    );
    let porcelain = git(&repo_path, &["worktree", "list", "--porcelain"])?;
    let worktrees = porcelain.matches("worktree ").count();
    assert_eq!(
        worktrees, 2,
        "one root plus one created checkout: {porcelain}"
    );
    Ok(())
}

/// Item 5: a checkout without a store row is adopted; an unrelated directory
/// is a clear error.
#[test]
fn an_orphaned_checkout_is_adopted_and_a_plain_dir_is_refused() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    spawn_runtime(&mut harness)?;

    let repo_path = harness.data_dir().join("orphan-repo");
    init_repo(&repo_path)?;
    let repo = add_repo(&harness, &repo_path)?;

    // Simulate "git succeeded, insert failed": the checkout exists, no row.
    let orphan = harness.data_dir().join("workspaces/orphan-repo/adopted");
    std::fs::create_dir_all(orphan.parent().context("target parent")?)?;
    git(
        &repo_path,
        &[
            "worktree",
            "add",
            "-b",
            "feat/adopted",
            "--",
            orphan.to_str().context("target path is utf8")?,
            "main",
        ],
    )?;

    let adopted = orca(
        &harness,
        &[
            "worktree",
            "create",
            "--repo",
            &repo,
            "--name",
            "adopted",
            "--branch",
            "feat/adopted",
            "--json",
        ],
    )?;
    assert_eq!(string_at(&adopted, "/worktree/branch")?, "feat/adopted");
    assert_eq!(head_branch(&orphan)?, "feat/adopted");
    let listed = orca(&harness, &["worktree", "list", "--json"])?;
    assert_eq!(
        worktree_ids(&listed).len(),
        2,
        "the adopted checkout got a row: {listed}"
    );

    // A directory that is not a registered worktree of this repo is refused.
    let blocked = harness.data_dir().join("workspaces/orphan-repo/blocked");
    std::fs::create_dir_all(&blocked)?;
    let (exit, error) = orca_error(
        &harness,
        &[
            "worktree",
            "create",
            "--repo",
            &repo,
            "--name",
            "blocked",
            "--branch",
            "feat/blocked",
            "--json",
        ],
    )?;
    assert_eq!(exit, Some(1), "{error}");
    assert_eq!(error["code"], "invalid_argument", "{error}");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|text| text.contains("already exists")
                && text.contains("not a registered worktree")),
        "{error}"
    );
    Ok(())
}

/// Item 6: idempotency only holds when both name and branch match.
#[test]
fn create_conflicts_when_only_the_name_or_only_the_branch_matches() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    spawn_runtime(&mut harness)?;

    let repo_path = harness.data_dir().join("conflict-repo");
    init_repo(&repo_path)?;
    let repo = add_repo(&harness, &repo_path)?;
    let first = orca(
        &harness,
        &[
            "worktree", "create", "--repo", &repo, "--name", "d1", "--branch", "dup", "--json",
        ],
    )?;
    let first_id = string_at(&first, "/worktree/id")?.to_owned();

    // Same name and branch is the same worktree, not a duplicate.
    let retried = orca(
        &harness,
        &[
            "worktree", "create", "--repo", &repo, "--name", "d1", "--branch", "dup", "--json",
        ],
    )?;
    assert_eq!(string_at(&retried, "/worktree/id")?, first_id);

    // Same branch, different name: branch conflict.
    let (exit, error) = orca_error(
        &harness,
        &[
            "worktree", "create", "--repo", &repo, "--name", "d2", "--branch", "dup", "--json",
        ],
    )?;
    assert_eq!(exit, Some(1), "{error}");
    assert_eq!(error["code"], "invalid_argument", "{error}");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|text| text.contains("dup")),
        "the branch conflict names the branch: {error}"
    );

    // Same name, different branch: name conflict.
    let (exit, error) = orca_error(
        &harness,
        &[
            "worktree", "create", "--repo", &repo, "--name", "d1", "--branch", "other", "--json",
        ],
    )?;
    assert_eq!(exit, Some(1), "{error}");
    assert_eq!(error["code"], "invalid_argument", "{error}");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|text| text.contains("d1")),
        "the name conflict names the worktree: {error}"
    );
    Ok(())
}

/// Item 1/7: `--base-branch` accepts rev expressions and rejects options.
#[test]
fn base_branch_accepts_rev_expressions_and_rejects_options() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    spawn_runtime(&mut harness)?;

    let repo_path = harness.data_dir().join("rev-repo");
    init_repo(&repo_path)?;
    git(&repo_path, &["commit", "--allow-empty", "-m", "second"])?;
    let head = git(&repo_path, &["rev-parse", "HEAD"])?;
    let parent = git(&repo_path, &["rev-parse", "HEAD~1"])?;
    git(&repo_path, &["branch", "older", "HEAD~1"])?;
    let repo = add_repo(&harness, &repo_path)?;

    for (name, base, expected) in [
        ("rev-head", "HEAD~1", &parent),
        ("rev-sha", head.as_str(), &head),
        ("rev-caret", "main^", &parent),
        ("rev-branch", "older", &parent),
    ] {
        let created = orca(
            &harness,
            &[
                "worktree",
                "create",
                "--repo",
                &repo,
                "--name",
                name,
                "--branch",
                &format!("feat/{name}"),
                "--base-branch",
                base,
                "--json",
            ],
        )?;
        let path = PathBuf::from(string_at(&created, "/worktree/path")?);
        assert_eq!(
            git(&path, &["rev-parse", "HEAD"])?,
            *expected,
            "base {base}"
        );
    }

    for (args, field) in [
        (
            vec![
                "worktree",
                "create",
                "--repo",
                &repo,
                "--name",
                "opt-base",
                "--base-branch=-x",
                "--json",
            ],
            "baseBranch",
        ),
        (
            vec![
                "worktree",
                "create",
                "--repo",
                &repo,
                "--name",
                "opt-branch",
                "--branch=--upload-pack=x",
                "--json",
            ],
            "branch",
        ),
    ] {
        let (exit, error) = orca_error(&harness, &args)?;
        assert_eq!(exit, Some(1), "{error}");
        assert_eq!(error["code"], "invalid_argument", "{error}");
        assert!(
            error["message"]
                .as_str()
                .is_some_and(|text| text.contains(field)),
            "the error names {field}: {error}"
        );
    }
    Ok(())
}

/// Item 9: option-looking and path-like names are refused.
#[test]
fn names_cannot_escape_or_inject_options() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    spawn_runtime(&mut harness)?;

    let repo_path = harness.data_dir().join("names-repo");
    init_repo(&repo_path)?;
    let repo = add_repo(&harness, &repo_path)?;
    for name in ["../evil", "/abs", "-x"] {
        let (exit, error) = orca_error(
            &harness,
            &[
                "worktree", "create", "--repo", &repo, "--name", name, "--json",
            ],
        )?;
        assert_eq!(exit, Some(1), "{name}: {error}");
        assert_eq!(error["code"], "invalid_argument", "{name}: {error}");
    }
    assert_eq!(
        git(&repo_path, &["worktree", "list", "--porcelain"])?
            .matches("worktree ")
            .count(),
        1,
        "no checkout was created"
    );
    Ok(())
}

/// Item 9: a dirty checkout needs `--force`, and removal keeps the branch.
#[test]
fn dirty_worktree_removal_needs_force_and_keeps_the_branch() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        orca_conformance::cli::skip_cli(&harness.cli().unavailable_reason())?;
        return Ok(());
    }
    spawn_runtime(&mut harness)?;

    let repo_path = harness.data_dir().join("dirty-repo");
    init_repo(&repo_path)?;
    let repo = add_repo(&harness, &repo_path)?;
    let created = orca(
        &harness,
        &[
            "worktree",
            "create",
            "--repo",
            &repo,
            "--name",
            "dirty",
            "--branch",
            "feat/dirty",
            "--json",
        ],
    )?;
    let worktree = PathBuf::from(string_at(&created, "/worktree/path")?);
    std::fs::write(worktree.join("untracked.txt"), "changes")?;

    let (exit, error) = orca_error(
        &harness,
        &["worktree", "rm", "--worktree", "name:dirty", "--json"],
    )?;
    assert_eq!(
        exit,
        Some(1),
        "a dirty checkout must not be removed: {error}"
    );
    assert!(worktree.exists(), "the checkout is still there");
    assert!(
        branch_names(&repo_path)?.contains(&"feat/dirty".to_owned()),
        "the branch survived the refused removal"
    );

    orca(
        &harness,
        &[
            "worktree",
            "rm",
            "--worktree",
            "name:dirty",
            "--force",
            "--json",
        ],
    )?;
    assert!(
        !worktree.exists(),
        "the forced removal deleted the checkout"
    );
    assert!(
        branch_names(&repo_path)?.contains(&"feat/dirty".to_owned()),
        "removal keeps the branch"
    );
    assert_eq!(
        git(&repo_path, &["worktree", "list", "--porcelain"])?
            .matches("worktree ")
            .count(),
        1,
        "no stale administrative entry is left behind"
    );
    Ok(())
}
