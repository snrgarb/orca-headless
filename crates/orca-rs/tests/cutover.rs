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
fn the_stock_shim_dir_is_refused_for_every_action() -> Result<()> {
    let fixture = Fixture::new()?;
    let stock_dir = fixture.wrapper.parent().unwrap().to_path_buf();
    let before = std::fs::read(&fixture.wrapper)?;
    for action in ["--enable", "--disable", "--status"] {
        let output = fixture.run(
            &["cutover", action, "--shim-dir", stock_dir.to_str().unwrap()],
            None,
        )?;
        assert!(
            !output.status.success(),
            "{action} must refuse a shim dir inside ~/.config/orca"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("refusing"),
            "{action} must say why: {stderr}"
        );
    }
    assert_eq!(
        std::fs::read(&fixture.wrapper)?,
        before,
        "the stock wrapper must be byte-identical"
    );
    assert!(
        stock_dir.is_dir(),
        "the stock cli/bin directory must survive"
    );
    assert!(!fixture.state().exists(), "no marker is written");
    Ok(())
}

#[test]
fn disable_leaves_a_foreign_orca_file_alone() -> Result<()> {
    let fixture = Fixture::new()?;
    let custom = fixture.home.path().join("custom-bin");
    std::fs::create_dir_all(&custom)?;
    let foreign = custom.join("orca");
    std::fs::write(&foreign, b"#!/bin/sh\necho not-ours\n")?;
    let output = fixture.run(
        &[
            "cutover",
            "--disable",
            "--shim-dir",
            custom.to_str().unwrap(),
        ],
        None,
    )?;
    expect_success(&output)?;
    assert_eq!(
        std::fs::read(&foreign)?,
        b"#!/bin/sh\necho not-ours\n",
        "a file without the generated-by header is never removed"
    );
    assert!(custom.is_dir(), "a directory we did not create survives");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("leaving") && stderr.contains("generated-by"),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn disable_does_not_remove_a_custom_dir_it_did_not_create() -> Result<()> {
    let fixture = Fixture::new()?;
    // Our shim in a custom dir that also holds an owner's file.
    let custom = fixture.home.path().join("custom-bin");
    expect_success(&fixture.run(
        &[
            "cutover",
            "--enable",
            "--shim-dir",
            custom.to_str().unwrap(),
        ],
        None,
    )?)?;
    assert!(custom.join("orca").is_file());
    std::fs::write(custom.join("notes.txt"), b"mine\n")?;
    let output = fixture.run(
        &[
            "cutover",
            "--disable",
            "--shim-dir",
            custom.to_str().unwrap(),
        ],
        None,
    )?;
    expect_success(&output)?;
    assert!(!custom.join("orca").exists(), "our shim is removed");
    assert_eq!(std::fs::read(custom.join("notes.txt"))?, b"mine\n");
    assert!(custom.is_dir(), "a non-empty dir is never removed");
    Ok(())
}

#[test]
fn enabling_through_a_symlinked_shim_is_refused() -> Result<()> {
    let fixture = Fixture::new()?;
    let custom = fixture.home.path().join("shim-bin");
    std::fs::create_dir_all(&custom)?;
    // The attack: <dir>/orca is a symlink to the stock wrapper.
    let before = std::fs::read(&fixture.wrapper)?;
    std::os::unix::fs::symlink(&fixture.wrapper, custom.join("orca"))?;
    let output = fixture.run(
        &[
            "cutover",
            "--enable",
            "--shim-dir",
            custom.to_str().unwrap(),
        ],
        None,
    )?;
    assert!(!output.status.success(), "a symlinked shim path is refused");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("symlink"), "{stderr}");
    assert_eq!(
        std::fs::read(&fixture.wrapper)?,
        before,
        "the symlink target must not be written through"
    );
    assert!(std::fs::symlink_metadata(custom.join("orca"))?
        .file_type()
        .is_symlink());
    assert!(!fixture.state().exists(), "no marker is written");
    Ok(())
}

#[test]
fn enable_refuses_to_overwrite_a_foreign_orca_file() -> Result<()> {
    let fixture = Fixture::new()?;
    let custom = fixture.home.path().join("shim-bin");
    std::fs::create_dir_all(&custom)?;
    let foreign = custom.join("orca");
    std::fs::write(&foreign, b"#!/bin/sh\necho mine\n")?;
    let output = fixture.run(
        &[
            "cutover",
            "--enable",
            "--shim-dir",
            custom.to_str().unwrap(),
        ],
        None,
    )?;
    assert!(!output.status.success(), "an unrelated orca file is kept");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("refusing to overwrite"), "{stderr}");
    assert_eq!(std::fs::read(&foreign)?, b"#!/bin/sh\necho mine\n");
    assert!(!fixture.state().exists());
    Ok(())
}

#[test]
fn status_warns_when_the_recorded_bundle_is_gone() -> Result<()> {
    let fixture = Fixture::new()?;
    expect_success(&fixture.run(&["cutover", "--enable"], None)?)?;
    std::fs::remove_file(&fixture.js)?;
    let status = fixture.run(&["cutover", "--status"], None)?;
    expect_success(&status)?;
    let stderr = String::from_utf8_lossy(&status.stderr);
    assert!(
        stderr.contains("CLI bundle") && stderr.contains("gone"),
        "status must warn about the missing bundle: {stderr}"
    );
    expect_success(&fixture.run(&["cutover", "--disable"], None)?)?;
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
