//! `packaging/install.sh` tests: a temp prefix, unit dir and HOME, so the real
//! install and the user's systemd directory are never touched.
//!
//! This also covers the service-level half of TC-08: the rendered unit and the
//! config it references are asserted here, and `packaging/README.md` carries
//! the owner's manual verification steps.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{bail, Context, Result};
use tempfile::TempDir;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the repository root")
}

fn script() -> PathBuf {
    repo_root().join("packaging/install.sh")
}

struct Fixture {
    home: TempDir,
    binaries: TempDir,
    prefix: PathBuf,
    unit_dir: PathBuf,
}

impl Fixture {
    fn new() -> Result<Self> {
        let home = tempfile::Builder::new()
            .prefix("orca-rs-install-")
            .tempdir()?;
        let binaries = tempfile::Builder::new()
            .prefix("orca-rs-install-bins-")
            .tempdir()?;
        // The script only copies these; their content does not matter.
        for name in ["orca-rs", "orca-ptyd"] {
            std::fs::copy("/bin/true", binaries.path().join(name))?;
        }
        let prefix = home.path().join("prefix");
        let unit_dir = home.path().join("units");
        Ok(Self {
            home,
            binaries,
            prefix,
            unit_dir,
        })
    }

    fn run(&self, extra: &[&str]) -> Result<Output> {
        self.run_paths(&self.prefix, &self.unit_dir, extra)
    }

    fn run_paths(&self, prefix: &Path, unit_dir: &Path, extra: &[&str]) -> Result<Output> {
        let mut command = Command::new("bash");
        command.arg(script());
        command.args([
            "--binaries",
            self.binaries.path().to_str().context("binaries path")?,
            "--prefix",
            prefix.to_str().context("prefix path")?,
            "--unit-dir",
            unit_dir.to_str().context("unit dir path")?,
        ]);
        command.args(extra);
        command.env_clear();
        command.env("HOME", self.home.path());
        command.env("PATH", "/usr/bin:/bin");
        command
            .output()
            .with_context(|| format!("run install.sh {extra:?}"))
    }

    fn unit(&self) -> PathBuf {
        self.unit_dir.join("orca-rs.service")
    }

    fn config(&self) -> PathBuf {
        self.home.path().join(".config/orca-rs/config.toml")
    }

    fn manifest(&self) -> PathBuf {
        self.prefix.join("share/orca-rs/install-manifest.txt")
    }
}

fn success(output: &Output) -> Result<String> {
    if !output.status.success() {
        bail!(
            "install.sh failed ({}):\nstdout: {}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[test]
fn install_is_idempotent_and_keeps_an_edited_config() -> Result<()> {
    let fixture = Fixture::new()?;

    let stdout = success(&fixture.run(&[])?)?;
    assert!(
        stdout.contains("systemctl --user daemon-reload"),
        "{stdout}"
    );
    assert!(
        stdout.contains("systemctl --user enable --now orca-rs"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("modprobe"),
        "the script must not run anything privileged"
    );

    for name in ["orca-rs", "orca-ptyd"] {
        let installed = fixture.prefix.join("bin").join(name);
        assert!(installed.is_file(), "{installed:?} must exist");
        assert_eq!(
            std::fs::metadata(&installed)?.permissions().mode() & 0o777,
            0o755
        );
    }
    assert!(fixture.unit().is_file());
    assert!(fixture.config().is_file());
    assert!(fixture.manifest().is_file());

    // TC-08: the rendered unit stops only the main process and the config
    // launches the daemon in its own scope.
    let unit = std::fs::read_to_string(fixture.unit())?;
    assert!(unit.contains("KillMode=process"), "{unit}");
    assert!(unit.contains("Restart=on-failure"), "{unit}");
    assert!(unit.contains("RestartSec=10"), "{unit}");
    assert!(unit.contains("TimeoutStopSec=90"), "{unit}");
    assert!(unit.contains("StartLimitIntervalSec=900"), "{unit}");
    assert!(unit.contains("StartLimitBurst=5"), "{unit}");
    assert!(
        unit.contains(&format!(
            "ExecStart={}/bin/orca-rs serve --data-dir %h/.config/orca-rs --config %h/.config/orca-rs/config.toml",
            fixture.prefix.display()
        )),
        "{unit}"
    );
    assert!(
        unit.contains(&format!(
            "Environment=ORCA_PTYD_BIN={}/bin/orca-ptyd",
            fixture.prefix.display()
        )),
        "{unit}"
    );
    assert!(unit.contains("Environment=PATH="), "{unit}");
    assert!(unit.contains("[Install]"), "{unit}");
    assert!(unit.contains("WantedBy=default.target"), "{unit}");
    assert!(
        !unit.contains("ORCA_USER_DATA_PATH"),
        "no stock path leaks: {unit}"
    );

    let config: toml::Value = toml::from_str(&std::fs::read_to_string(fixture.config())?)?;
    assert_eq!(config["server"]["ptyd_systemd_scope"].as_bool(), Some(true));
    assert_eq!(config["websocket"]["bind"].as_str(), Some("127.0.0.1"));
    assert_eq!(config["websocket"]["port"].as_integer(), Some(6770));
    assert_eq!(config["websocket"]["refuse_public"].as_bool(), Some(true));

    // Idempotent: a second run keeps the user's config edit.
    let edited = format!(
        "{}\n# my edit\n",
        std::fs::read_to_string(fixture.config())?
    );
    std::fs::write(fixture.config(), &edited)?;
    let stdout = success(&fixture.run(&[])?)?;
    assert!(stdout.contains("kept existing config"), "{stdout}");
    assert_eq!(std::fs::read_to_string(fixture.config())?, edited);

    // Uninstall removes what it installed and keeps the edited config.
    let stdout = success(&fixture.run(&["--uninstall"])?)?;
    assert!(stdout.contains("kept"), "{stdout}");
    assert!(!fixture.prefix.join("bin/orca-rs").exists());
    assert!(!fixture.prefix.join("bin/orca-ptyd").exists());
    assert!(!fixture.unit().exists());
    assert!(!fixture.manifest().exists());
    assert!(
        fixture.config().is_file(),
        "an edited config survives uninstall"
    );

    // Uninstall is idempotent.
    let stdout = success(&fixture.run(&["--uninstall"])?)?;
    assert!(stdout.contains("nothing to remove"), "{stdout}");
    Ok(())
}

#[test]
fn uninstall_removes_an_unmodified_default_config() -> Result<()> {
    let fixture = Fixture::new()?;
    success(&fixture.run(&[])?)?;
    assert!(fixture.config().is_file());
    success(&fixture.run(&["--uninstall"])?)?;
    assert!(
        !fixture.config().exists(),
        "the untouched default is removed"
    );
    Ok(())
}

#[test]
fn dry_run_writes_nothing() -> Result<()> {
    let fixture = Fixture::new()?;
    let stdout = success(&fixture.run(&["--dry-run"])?)?;
    assert!(stdout.contains("would install"), "{stdout}");
    assert!(stdout.contains("would render"), "{stdout}");
    assert!(
        stdout.contains("systemctl --user daemon-reload"),
        "{stdout}"
    );
    assert!(
        stdout.contains("KillMode=process"),
        "rendered unit is printed"
    );
    assert!(!fixture.prefix.exists(), "no prefix directory");
    assert!(!fixture.unit_dir.exists(), "no unit directory");
    assert!(!fixture.home.path().join(".config/orca-rs").exists());
    Ok(())
}

#[test]
fn writing_into_the_stock_orca_folder_is_refused() -> Result<()> {
    let fixture = Fixture::new()?;
    let stock = fixture.home.path().join(".config/orca");
    std::fs::create_dir_all(&stock)?;
    let output = Command::new("bash")
        .arg(script())
        .args([
            "--binaries",
            fixture.binaries.path().to_str().unwrap(),
            "--unit-dir",
            fixture.unit_dir.to_str().unwrap(),
            "--prefix",
            stock.join("nested").to_str().unwrap(),
        ])
        .env_clear()
        .env("HOME", fixture.home.path())
        .env("PATH", "/usr/bin:/bin")
        .output()?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("stock Orca"));
    assert!(!stock.join("nested").exists());
    Ok(())
}

#[test]
fn uninstall_ignores_a_tampered_manifest() -> Result<()> {
    let fixture = Fixture::new()?;
    success(&fixture.run(&[])?)?;
    // A victim file outside every install root, and the stock wrapper inside
    // ~/.config/orca, both appended to the manifest by an attacker (or a
    // corrupted file). Uninstall must not trust either path.
    let victim = fixture.home.path().join("victim.txt");
    std::fs::write(&victim, b"do not remove me\n")?;
    let stock_wrapper = fixture.home.path().join(".config/orca/cli/bin/orca");
    std::fs::create_dir_all(stock_wrapper.parent().unwrap())?;
    std::fs::write(&stock_wrapper, b"#!/bin/sh\n# stock wrapper\nexit 0\n")?;
    let mut manifest = std::fs::read_to_string(fixture.manifest())?;
    manifest.push_str(&format!("file\t{}\n", victim.display()));
    manifest.push_str(&format!("file\t{}\n", stock_wrapper.display()));
    manifest.push_str(&format!(
        "file\t{}/nested/../../victim.txt\n",
        fixture.prefix.display()
    ));
    std::fs::write(fixture.manifest(), manifest)?;

    let output = fixture.run(&["--uninstall"])?;
    let stdout = success(&output)?;
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    assert_eq!(
        std::fs::read(&victim)?,
        b"do not remove me\n",
        "a tampered manifest must never delete an arbitrary path"
    );
    assert_eq!(
        std::fs::read(&stock_wrapper)?,
        b"#!/bin/sh\n# stock wrapper\nexit 0\n",
        "the stock wrapper must survive"
    );
    assert!(
        stderr.contains("ignoring manifest entry") && stderr.contains("victim.txt"),
        "each ignored entry is reported: {stderr}"
    );
    assert!(
        stderr.contains(&stock_wrapper.display().to_string()),
        "the stock wrapper entry is reported: {stderr}"
    );
    // The files the script did install are still removed, but the manifest is
    // kept: it still lists entries that were refused, and deleting it would
    // hide them and orphan anything it names.
    assert!(!fixture.prefix.join("bin/orca-rs").exists());
    assert!(!fixture.prefix.join("bin/orca-ptyd").exists());
    assert!(!fixture.unit().exists());
    assert!(
        fixture.manifest().is_file(),
        "a manifest with rejected entries must be kept"
    );
    assert!(stdout.contains("removed"), "{stdout}");
    assert!(
        stdout.contains("kept") && stdout.contains("rejected"),
        "the kept manifest is explained: {stdout}"
    );
    Ok(())
}

#[test]
fn installing_through_a_symlinked_bin_directory_is_refused() -> Result<()> {
    let fixture = Fixture::new()?;
    let elsewhere = fixture.home.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere)?;
    std::fs::create_dir_all(&fixture.prefix)?;
    std::os::unix::fs::symlink(&elsewhere, fixture.prefix.join("bin"))?;
    let output = fixture.run(&["--dry-run"])?;
    assert!(!output.status.success(), "a symlinked bin dir is refused");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(stderr.contains("symlink"), "{stderr}");
    assert!(
        !elsewhere.join("orca-rs").exists(),
        "nothing may be written through the symlink"
    );
    Ok(())
}

#[test]
fn installing_into_a_symlinked_unit_directory_is_refused() -> Result<()> {
    let fixture = Fixture::new()?;
    let elsewhere = fixture.home.path().join("elsewhere-units");
    std::fs::create_dir_all(&elsewhere)?;
    std::os::unix::fs::symlink(&elsewhere, &fixture.unit_dir)?;
    let output = fixture.run(&["--dry-run"])?;
    assert!(!output.status.success(), "a symlinked unit dir is refused");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(stderr.contains("symlink"), "{stderr}");
    assert!(
        !elsewhere.join("orca-rs.service").exists(),
        "nothing may be written through the symlink"
    );
    Ok(())
}

#[test]
fn installing_through_a_symlinked_ancestor_outside_the_stock_folder_is_allowed() -> Result<()> {
    let fixture = Fixture::new()?;
    // A dotfile-manager layout: ~/.config/systemd is a link into a checkout.
    let dotfiles = fixture.home.path().join("dotfiles/systemd");
    std::fs::create_dir_all(dotfiles.join("user"))?;
    std::fs::create_dir_all(fixture.home.path().join(".config"))?;
    std::os::unix::fs::symlink(&dotfiles, fixture.home.path().join(".config/systemd"))?;
    let unit_dir = fixture.home.path().join(".config/systemd/user");
    let output = fixture.run_paths(&fixture.prefix, &unit_dir, &["--dry-run"])?;
    let stdout = success(&output)?;
    assert!(
        stdout.contains("would render"),
        "a symlinked ancestor outside the stock folder must be allowed: {stdout}"
    );
    Ok(())
}

#[test]
fn installing_through_a_symlinked_ancestor_into_the_stock_folder_is_refused() -> Result<()> {
    let fixture = Fixture::new()?;
    let stock = fixture.home.path().join(".config/orca/systemd");
    std::fs::create_dir_all(stock.join("user"))?;
    // The final component is a real directory; only the ancestor is a link.
    std::os::unix::fs::symlink(&stock, fixture.home.path().join("units-link"))?;
    let unit_dir = fixture.home.path().join("units-link/user");
    let output = fixture.run_paths(&fixture.prefix, &unit_dir, &["--dry-run"])?;
    assert!(
        !output.status.success(),
        "an ancestor that resolves into the stock folder is refused"
    );
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(stderr.contains("stock Orca"), "{stderr}");
    Ok(())
}

#[test]
fn uninstall_does_not_delete_through_a_symlink() -> Result<()> {
    let fixture = Fixture::new()?;
    success(&fixture.run(&[])?)?;
    let target = fixture.home.path().join("someone-elses-binary");
    std::fs::write(&target, b"keep me\n")?;
    let installed = fixture.prefix.join("bin/orca-rs");
    std::fs::remove_file(&installed)?;
    std::os::unix::fs::symlink(&target, &installed)?;
    let output = fixture.run(&["--uninstall"])?;
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        stderr.contains("symlink"),
        "the symlink is reported, not followed: {stderr}"
    );
    assert_eq!(std::fs::read(&target)?, b"keep me\n");
    Ok(())
}

#[test]
fn the_unit_renders_a_prefix_with_an_ampersand_literally() -> Result<()> {
    let fixture = Fixture::new()?;
    let prefix = fixture.home.path().join("p&refix");
    let unit_dir = fixture.home.path().join("units&more");
    let output = fixture.run_paths(&prefix, &unit_dir, &["--dry-run"])?;
    let stdout = success(&output)?;
    assert!(
        stdout.contains(&format!("ExecStart={}/bin/orca-rs serve", prefix.display())),
        "an `&` in a path must not be expanded by the templater: {stdout}"
    );
    assert!(
        stdout.contains(&format!(
            "Environment=ORCA_PTYD_BIN={}/bin/orca-ptyd",
            prefix.display()
        )),
        "{stdout}"
    );
    Ok(())
}

#[test]
fn systemd_unsafe_paths_are_refused() -> Result<()> {
    let fixture = Fixture::new()?;
    for (label, prefix, unit_dir) in [
        (
            "space",
            fixture.home.path().join("pa refix"),
            fixture.unit_dir.clone(),
        ),
        (
            "percent",
            fixture.home.path().join("pa%refix"),
            fixture.unit_dir.clone(),
        ),
        (
            "unit dir space",
            fixture.prefix.clone(),
            fixture.home.path().join("uni ts"),
        ),
    ] {
        let output = fixture.run_paths(&prefix, &unit_dir, &["--dry-run"])?;
        assert!(
            !output.status.success(),
            "{label}: an unsafe path must be refused"
        );
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(
            stderr.contains("systemd unit"),
            "{label}: the error must explain why: {stderr}"
        );
    }
    Ok(())
}

#[test]
fn installing_through_a_symlinked_unit_is_refused() -> Result<()> {
    let fixture = Fixture::new()?;
    std::fs::create_dir_all(&fixture.unit_dir)?;
    let target = fixture.home.path().join("elsewhere.service");
    std::fs::write(&target, b"untouched\n")?;
    std::os::unix::fs::symlink(&target, fixture.unit())?;
    let output = fixture.run(&[])?;
    assert!(!output.status.success(), "a symlinked unit is refused");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(stderr.contains("symlink"), "{stderr}");
    assert_eq!(
        std::fs::read(&target)?,
        b"untouched\n",
        "the symlink target must not be written"
    );
    Ok(())
}

#[test]
fn the_readme_documents_the_restart_check() -> Result<()> {
    let readme = std::fs::read_to_string(repo_root().join("packaging/README.md"))?;
    assert!(readme.contains("systemctl --user restart orca-rs"));
    assert!(readme.contains("systemd-run --user --scope"));
    assert!(readme.contains("run-*.scope"));
    Ok(())
}
