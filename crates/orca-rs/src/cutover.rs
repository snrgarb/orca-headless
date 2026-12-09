//! `orca-rs cutover`: the off-by-default switch that makes the stock Orca CLI
//! talk to the orca-rs runtime (SPEC D7).
//!
//! This never edits the stock install. It reads the installed `orca` wrapper
//! (read-only) to learn the Node and CLI bundle paths, then writes a shim in a
//! directory of our own that runs that same bundle with
//! `ORCA_USER_DATA_PATH=~/.config/orca-rs`. Enabling is therefore a PATH change
//! the owner makes deliberately; disabling removes the shim and its marker and
//! leaves the stock CLI exactly as it was.
//!
//! Why a shim and not `~/.local/bin`: on this host `~/.config/orca/cli/bin`
//! comes first on `PATH`, so a file in `~/.local/bin` would never win. The shim
//! dir is printed with the exact `PATH=` line to put first.

use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde_json::json;

/// Directory (under `$HOME`) that holds the runtime's own data folder.
const DATA_DIR_RELATIVE: &str = ".config/orca-rs";
/// Cutover state lives beside the data folder, inside it.
const CUTOVER_RELATIVE: &str = ".config/orca-rs/cutover";
/// The shim file is named `orca`, like the stock wrapper it replaces on PATH.
const SHIM_NAME: &str = "orca";
/// Marker written by `--enable`; its presence means "enabled".
const STATE_NAME: &str = "state.json";
/// The stock wrapper read (never executed) to learn the bundle paths.
const STOCK_WRAPPER_RELATIVE: &str = ".config/orca/cli/bin/orca";

/// Resolved locations for one cutover invocation.
#[derive(Debug, Clone)]
pub struct CutoverPaths {
    pub home: PathBuf,
    pub shim_dir: PathBuf,
    pub shim: PathBuf,
    pub state: PathBuf,
    pub data_dir: PathBuf,
    pub stock_wrapper: PathBuf,
}

impl CutoverPaths {
    /// Resolve every path. `shim_dir` defaults to `~/.config/orca-rs/cutover/bin`.
    pub fn resolve(home: &Path, shim_dir: Option<&Path>) -> Self {
        let data_dir = home.join(DATA_DIR_RELATIVE);
        let shim_dir = shim_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| home.join(CUTOVER_RELATIVE).join("bin"));
        let state = home.join(CUTOVER_RELATIVE).join(STATE_NAME);
        Self {
            home: home.to_path_buf(),
            shim: shim_dir.join(SHIM_NAME),
            shim_dir,
            state,
            data_dir,
            stock_wrapper: home.join(STOCK_WRAPPER_RELATIVE),
        }
    }

    /// Refuse a shim dir that resolves into the stock `~/.config/orca` tree.
    ///
    /// The check canonicalises the longest existing prefix so a symlinked path
    /// cannot smuggle the shim inside the tree this command promises never to
    /// change.
    pub fn check_not_stock(&self) -> Result<()> {
        let stock = canonicalish(&self.home.join(".config/orca"));
        let shim = canonicalish(&self.shim_dir);
        if shim == stock || shim.starts_with(&stock) {
            bail!(
                "refusing to put the cutover shim under {}: --shim-dir must stay outside the stock Orca data folder",
                stock.display()
            );
        }
        Ok(())
    }
}

/// What the stock wrapper says to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StockCli {
    pub node: PathBuf,
    pub js: PathBuf,
}

/// Read the installed wrapper and parse its `exec '<node>' '<js>' "$@"` line.
///
/// Mirrors the conformance harness's `CliPaths`, which is the only other reader
/// of this file. Never executes the wrapper: it hardcodes the stock data path.
pub fn read_stock_cli(wrapper: &Path) -> Result<StockCli> {
    let text = fs::read_to_string(wrapper).with_context(|| {
        format!(
            "read the stock Orca CLI wrapper {} (is Orca 1.4.279 installed?)",
            wrapper.display()
        )
    })?;
    let exec = text
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("exec "))
        .with_context(|| {
            format!(
                "{} has no `exec` line naming the CLI bundle",
                wrapper.display()
            )
        })?;
    let words = shell_words(&exec["exec ".len()..]);
    let (node, js) = match words.as_slice() {
        [node, js, ..] => (PathBuf::from(node), PathBuf::from(js)),
        _ => bail!(
            "{}: the `exec` line does not name a Node binary and a CLI bundle",
            wrapper.display()
        ),
    };
    for (label, path) in [("Node binary", &node), ("CLI bundle", &js)] {
        if !path.is_file() {
            bail!(
                "{}: the stock Orca {label} {} is missing; install Orca first",
                wrapper.display(),
                path.display()
            );
        }
    }
    Ok(StockCli { node, js })
}

/// The shim: run the stock bundle unchanged, but point it at orca-rs.
pub fn render_shim(cli: &StockCli, data_dir: &Path) -> String {
    let mut shim = String::new();
    shim.push_str("#!/usr/bin/env sh\n");
    shim.push_str("# Generated by `orca-rs cutover --enable`; remove with\n");
    shim.push_str("# `orca-rs cutover --disable`. The stock Orca CLI bundle is unchanged.\n");
    shim.push_str("set -eu\n");
    shim.push_str(&format!(
        "export ORCA_USER_DATA_PATH={}\n",
        shell_quote(data_dir)
    ));
    shim.push_str("unset NODE_OPTIONS NODE_REPL_EXTERNAL_MODULE ELECTRON_RUN_AS_NODE\n");
    shim.push_str(&format!(
        "exec {} {} \"$@\"\n",
        shell_quote(&cli.node),
        shell_quote(&cli.js)
    ));
    shim
}

/// Quote one word for `/bin/sh` (single quotes, `'\''` for an embedded quote).
fn shell_quote(value: &Path) -> String {
    let text = value.to_string_lossy();
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('\'');
    for character in text.chars() {
        if character == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(character);
        }
    }
    quoted.push('\'');
    quoted
}

/// Split a shell line on whitespace, honouring single and double quotes.
///
/// Same rules as the harness parser: the wrapper only uses simple quoting and
/// nothing here is ever executed.
fn shell_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for character in input.chars() {
        match character {
            '\'' | '"' if quote == Some(character) => quote = None,
            '\'' | '"' if quote.is_none() => quote = Some(character),
            character if character.is_whitespace() && quote.is_none() => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            character => current.push(character),
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// Canonicalise the longest existing prefix, keeping the tail as given.
fn canonicalish(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut tail: Vec<OsString> = Vec::new();
    loop {
        if let Ok(canonical) = existing.canonicalize() {
            let mut resolved = canonical;
            for part in tail.iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
                tail.push(name.to_owned());
                existing = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// True when `shim_dir` is the first entry on the current `PATH`.
pub fn shim_is_first_on_path(shim_dir: &Path, path: Option<&std::ffi::OsStr>) -> bool {
    let Some(path) = path else {
        return false;
    };
    let mut entries = std::env::split_paths(path);
    let Some(first) = entries.next() else {
        return false;
    };
    canonicalish(&first) == canonicalish(shim_dir)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Enable the cutover: read the stock wrapper, write the shim and the marker.
pub fn enable(paths: &CutoverPaths, dry_run: bool) -> Result<()> {
    paths.check_not_stock()?;
    let cli = read_stock_cli(&paths.stock_wrapper)?;
    let shim = render_shim(&cli, &paths.data_dir);

    if dry_run {
        println!("would create {}", paths.shim.display());
        println!("would write {}", paths.state.display());
        print_next_steps(paths);
        return Ok(());
    }

    create_dir(&paths.shim_dir, 0o755)?;
    write_file(&paths.shim, shim.as_bytes(), 0o755)?;
    if let Some(parent) = paths.state.parent() {
        create_dir(parent, 0o700)?;
    }
    let marker = json!({
        "version": 1,
        "enabled": true,
        "enabledAtUnix": now_unix(),
        "shim": paths.shim,
        "shimDir": paths.shim_dir,
        "dataDir": paths.data_dir,
        "stockWrapper": paths.stock_wrapper,
        "node": cli.node,
        "js": cli.js,
    });
    let mut text = serde_json::to_string_pretty(&marker).context("serialise the marker")?;
    text.push('\n');
    write_file(&paths.state, text.as_bytes(), 0o600)?;

    println!("cutover enabled");
    println!("  shim:   {}", paths.shim.display());
    println!("  marker: {}", paths.state.display());
    print_next_steps(paths);
    Ok(())
}

/// Disable the cutover: remove exactly the shim and marker `--enable` wrote.
pub fn disable(paths: &CutoverPaths, dry_run: bool) -> Result<()> {
    let mut removed = false;
    for path in [&paths.shim, &paths.state] {
        if path.exists() {
            removed = true;
            if dry_run {
                println!("would remove {}", path.display());
            } else {
                fs::remove_file(path).with_context(|| format!("remove {}", path.display()))?;
                println!("removed {}", path.display());
            }
        }
    }
    if !removed {
        println!("cutover is already disabled; nothing to remove");
        return Ok(());
    }
    if dry_run {
        println!(
            "would remove {} and {} when empty",
            paths.shim_dir.display(),
            paths.state.parent().unwrap_or(&paths.shim_dir).display()
        );
        return Ok(());
    }
    // Only remove directories this command owns, and only when empty, so an
    // owner's unrelated file survives.
    for directory in [
        paths.state.parent().map(Path::to_path_buf),
        Some(paths.shim_dir.clone()),
    ]
    .into_iter()
    .flatten()
    {
        let _ = fs::remove_dir(&directory);
    }
    println!("cutover disabled");
    Ok(())
}

/// Report the state without changing anything.
pub fn status(paths: &CutoverPaths) -> Result<()> {
    let shim = paths.shim.is_file();
    let marker = paths.state.is_file();
    let executable = fs::metadata(&paths.shim)
        .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false);
    let first = shim_is_first_on_path(&paths.shim_dir, std::env::var_os("PATH").as_deref());
    if shim && marker {
        println!("cutover: enabled");
    } else if !shim && !marker {
        println!("cutover: disabled");
    } else {
        println!("cutover: incomplete (shim={shim}, marker={marker})");
    }
    println!(
        "  shim: {} ({})",
        paths.shim.display(),
        if shim {
            if executable {
                "executable"
            } else {
                "not executable"
            }
        } else {
            "absent"
        }
    );
    println!(
        "  marker: {} ({})",
        paths.state.display(),
        if marker { "present" } else { "absent" }
    );
    println!("  data dir: {}", paths.data_dir.display());
    println!(
        "  shim dir first on PATH: {}",
        if first { "yes" } else { "no" }
    );
    if shim && marker && !first {
        println!("  to finish, put this line first in your shell rc:");
        println!("    export PATH=\"{0}:$PATH\"", paths.shim_dir.display());
    }
    Ok(())
}

fn print_next_steps(paths: &CutoverPaths) {
    println!("put this line first in your shell rc (or this shell):");
    println!("    export PATH=\"{0}:$PATH\"", paths.shim_dir.display());
    println!("then verify with:");
    println!("    orca status --json");
    println!(
        "it must show runtimeId from {} (not the stock orca runtime).",
        paths.data_dir.join("orca-runtime.json").display()
    );
    println!("undo at any time with: orca-rs cutover --disable");
}

fn create_dir(path: &Path, mode: u32) -> Result<()> {
    match fs::create_dir_all(path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(error).with_context(|| format!("create {}", path.display()));
        }
    }
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .with_context(|| format!("set mode on {}", path.display()))
}

fn write_file(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    fs::write(path, bytes).with_context(|| format!("write {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .with_context(|| format!("set mode on {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shim_runs_the_stock_bundle_against_orca_rs() {
        let cli = StockCli {
            node: PathBuf::from("/opt/node/bin/node"),
            js: PathBuf::from("/opt/orcad/out/cli/index.js"),
        };
        let shim = render_shim(&cli, Path::new("/home/u/.config/orca-rs"));
        assert!(shim.contains("export ORCA_USER_DATA_PATH='/home/u/.config/orca-rs'"));
        assert!(shim.contains("exec '/opt/node/bin/node' '/opt/orcad/out/cli/index.js' \"$@\""));
        assert!(shim.contains("set -eu"));
        assert!(shim.contains("unset NODE_OPTIONS"));
        assert!(!shim.contains("~/.config/orca/cli/bin"));
    }

    #[test]
    fn paths_with_quotes_are_quoted_safely() {
        let cli = StockCli {
            node: PathBuf::from("/opt/it's here/node"),
            js: PathBuf::from("/opt/cli/index.js"),
        };
        let shim = render_shim(&cli, Path::new("/home/u"));
        assert!(shim.contains("'/opt/it'\\''s here/node'"), "{shim}");
        assert!(!shim.contains("eval"));
    }

    #[test]
    fn the_wrapper_parser_finds_the_bundle() {
        let words = shell_words("'/opt/node/bin/node' \"/opt/cli/index.js\" \"$@\"");
        assert_eq!(words, ["/opt/node/bin/node", "/opt/cli/index.js", "$@"]);
    }

    #[test]
    fn a_shim_dir_inside_the_stock_tree_is_refused() {
        let paths = CutoverPaths::resolve(
            Path::new("/home/u"),
            Some(Path::new("/home/u/.config/orca/cli/bin")),
        );
        let error = paths.check_not_stock().unwrap_err();
        assert!(
            error.to_string().contains("stock Orca data folder"),
            "{error}"
        );

        let okay = CutoverPaths::resolve(Path::new("/home/u"), None);
        okay.check_not_stock().unwrap();
    }

    #[test]
    fn the_default_shim_dir_is_beside_the_data_folder() {
        let paths = CutoverPaths::resolve(Path::new("/home/u"), None);
        assert_eq!(
            paths.shim_dir,
            PathBuf::from("/home/u/.config/orca-rs/cutover/bin")
        );
        assert_eq!(paths.shim, paths.shim_dir.join("orca"));
        assert_eq!(
            paths.state,
            PathBuf::from("/home/u/.config/orca-rs/cutover/state.json")
        );
    }

    #[test]
    fn path_first_only_matches_the_first_entry() {
        let shim = Path::new("/home/u/.config/orca-rs/cutover/bin");
        let first = std::ffi::OsStr::new("/home/u/.config/orca-rs/cutover/bin:/usr/bin");
        let second = std::ffi::OsStr::new("/usr/bin:/home/u/.config/orca-rs/cutover/bin");
        assert!(shim_is_first_on_path(shim, Some(first)));
        assert!(!shim_is_first_on_path(shim, Some(second)));
        assert!(!shim_is_first_on_path(shim, None));
    }
}
