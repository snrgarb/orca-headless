//! Cutover switch tests: enable, status, disable and dry-run in a temp HOME.
//!
//! The real `~/.config/orca` is never involved: each case builds a fake HOME
//! whose stock wrapper and bundle are small local files.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{bail, Context, Result};
use tempfile::TempDir;

struct Fixture {
    home: TempDir,
    node: PathBuf,
    js: PathBuf,
    wrapper: PathBuf,
    shim_dir: PathBuf,
}

impl Fixture {
    fn new() -> Result<Self> {
        let home = tempfile::Builder::new()
            .prefix("orca-rs-cutover-")
            .tempdir()?;
        let node = home.path().join("opt/node/bin/node");
        let js = home.path().join("opt/orcad/out/cli/index.js");
        std::fs::create_dir_all(node.parent().unwrap())?;
        std::fs::create_dir_all(js.parent().unwrap())?;
        // The shim really runs this: it reports the arguments and data path.
        std::fs::write(
            &node,
            "#!/bin/sh\nprintf 'node:%s data:%s\\n' \"$*\" \"${ORCA_USER_DATA_PATH:-}\"\n",
        )?;
        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o755))?;
        std::fs::write(&js, "// fake CLI bundle\n")?;

        let wrapper = home.path().join(".config/orca/cli/bin/orca");
        std::fs::create_dir_all(wrapper.parent().unwrap())?;
        std::fs::write(
            &wrapper,
            format!(
                "#!/usr/bin/env sh\nset -eu\nexport ORCA_USER_DATA_PATH='{}'\nexec '{}' '{}' \"$@\"\n",
                home.path().join(".config/orca").display(),
                node.display(),
                js.display()
            ),
        )?;
        let shim_dir = home.path().join(".config/orca-rs/cutover/bin");
        Ok(Self {
            node,
            js,
            wrapper,
            shim_dir,
            home,
        })
    }

    fn run(&self, args: &[&str], path_prefix: Option<&Path>) -> Result<Output> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_orca-rs"));
        command.args(args);
        command.env_clear();
        command.env("HOME", self.home.path());
        let path = match path_prefix {
            Some(prefix) => format!("{}:/usr/bin:/bin", prefix.display()),
            None => "/usr/bin:/bin".to_owned(),
        };
        command.env("PATH", path);
        command
            .output()
            .with_context(|| format!("run orca-rs {args:?}"))
    }

    fn shim(&self) -> PathBuf {
        self.shim_dir.join("orca")
    }

    fn state(&self) -> PathBuf {
        self.home.path().join(".config/orca-rs/cutover/state.json")
    }
}

fn expect_success(output: &Output) -> Result<()> {
    if !output.status.success() {
        bail!(
            "command failed ({}):\nstdout: {}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

fn stock_snapshot(fixture: &Fixture) -> Result<Vec<(PathBuf, Vec<u8>)>> {
    let mut entries = Vec::new();
    let root = fixture.home.path().join(".config/orca");
    collect(&root, &root, &mut entries)?;
    Ok(entries)
}

fn collect(root: &Path, path: &Path, entries: &mut Vec<(PathBuf, Vec<u8>)>) -> Result<()> {
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let child = entry.path();
        if child.is_dir() {
            collect(root, &child, entries)?;
        } else {
            let relative = child.strip_prefix(root)?.to_path_buf();
            entries.push((relative, std::fs::read(&child)?));
        }
    }
    entries.sort();
    Ok(())
}

#[test]
fn enable_status_disable_round_trip() -> Result<()> {
    let fixture = Fixture::new()?;
    let before = stock_snapshot(&fixture)?;

    let enabled = fixture.run(&["cutover", "--enable"], None)?;
    expect_success(&enabled)?;
    let stdout = String::from_utf8_lossy(&enabled.stdout);
    assert!(stdout.contains("cutover enabled"), "{stdout}");
    assert!(
        stdout.contains(&format!(
            "export PATH=\"{}:$PATH\"",
            fixture.shim_dir.display()
        )),
        "the owner must get the exact PATH line: {stdout}"
    );

    let shim = fixture.shim();
    assert!(shim.is_file());
    let mode = std::fs::metadata(&shim)?.permissions().mode();
    assert_eq!(mode & 0o777, 0o755, "the shim must be executable");
    let text = std::fs::read_to_string(&shim)?;
    assert!(
        text.contains(&format!(
            "export ORCA_USER_DATA_PATH='{}'",
            fixture.home.path().join(".config/orca-rs").display()
        )),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "exec '{}' '{}' \"$@\"",
            fixture.node.display(),
            fixture.js.display()
        )),
        "{text}"
    );
    assert!(text.contains("unset NODE_OPTIONS"), "{text}");
    assert!(
        !text.contains(".config/orca/cli"),
        "never the stock wrapper path"
    );

    let state: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(fixture.state())?)?;
    assert_eq!(state["version"], 1);
    assert_eq!(state["enabled"], true);
    assert_eq!(state["shimDir"], fixture.shim_dir.display().to_string());

    // The shim runs the stock bundle with the orca-rs data path.
    let output = Command::new(&shim)
        .arg("--version")
        .env_clear()
        .env("HOME", fixture.home.path())
        .env("PATH", "/usr/bin:/bin")
        .output()?;
    assert!(output.status.success());
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(printed.contains("node:"), "{printed}");
    assert!(printed.contains("--version"), "{printed}");
    assert!(
        printed.contains(
            &fixture
                .home
                .path()
                .join(".config/orca-rs")
                .display()
                .to_string()
        ),
        "{printed}"
    );

    // Status before the PATH change: enabled but not first.
    let status = fixture.run(&["cutover", "--status"], None)?;
    expect_success(&status)?;
    let text = String::from_utf8_lossy(&status.stdout);
    assert!(text.contains("cutover: enabled"), "{text}");
    assert!(text.contains("shim dir first on PATH: no"), "{text}");

    // Status with the shim dir first on PATH.
    let status = fixture.run(&["cutover", "--status"], Some(&fixture.shim_dir))?;
    expect_success(&status)?;
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("shim dir first on PATH: yes"),
        "{}",
        String::from_utf8_lossy(&status.stdout)
    );

    let disabled = fixture.run(&["cutover", "--disable"], None)?;
    expect_success(&disabled)?;
    assert!(!shim.exists(), "the shim must be removed");
    assert!(!fixture.state().exists(), "the marker must be removed");
    assert_eq!(
        stock_snapshot(&fixture)?,
        before,
        "the stock tree is untouched"
    );

    // Disable again is a no-op, not an error.
    let again = fixture.run(&["cutover", "--disable"], None)?;
    expect_success(&again)?;
    assert!(String::from_utf8_lossy(&again.stdout).contains("already disabled"));
    Ok(())
}

#[test]
fn dry_run_writes_nothing() -> Result<()> {
    let fixture = Fixture::new()?;
    let output = fixture.run(&["cutover", "--enable", "--dry-run"], None)?;
    expect_success(&output)?;
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("would create"), "{text}");
    assert!(!fixture.shim().exists());
    assert!(!fixture.state().exists());
    assert!(!fixture.home.path().join(".config/orca-rs/cutover").exists());

    let disable = fixture.run(&["cutover", "--disable", "--dry-run"], None)?;
    expect_success(&disable)?;
    assert!(String::from_utf8_lossy(&disable.stdout).contains("already disabled"));
    Ok(())
}

#[test]
fn a_shim_dir_inside_the_stock_tree_is_refused() -> Result<()> {
    let fixture = Fixture::new()?;
    let inside = fixture.home.path().join(".config/orca/cli/bin");
    let stock_wrapper = inside.join("orca");
    let before = std::fs::read_to_string(&stock_wrapper)?;
    let output = fixture.run(
        &[
            "cutover",
            "--enable",
            "--shim-dir",
            inside.to_str().unwrap(),
        ],
        None,
    )?;
    assert!(!output.status.success(), "the command must refuse");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("refusing"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(&stock_wrapper)?,
        before,
        "the stock wrapper must not be overwritten"
    );
    assert!(!fixture.state().exists(), "no marker is written");
    Ok(())
}

#[test]
fn a_missing_stock_wrapper_is_reported() -> Result<()> {
    let fixture = Fixture::new()?;
    std::fs::remove_file(&fixture.wrapper)?;
    let output = fixture.run(&["cutover", "--enable"], None)?;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("stock Orca CLI wrapper"), "{stderr}");
    assert!(!fixture.shim().exists());
    Ok(())
}
