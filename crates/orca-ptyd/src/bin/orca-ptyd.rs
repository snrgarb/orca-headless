//! The `orca-ptyd` daemon binary.
//!
//! Runs in the foreground of its own session; `orca_ptyd::spawn` is what puts
//! it in the background with the log file. See the crate docs for the protocol
//! and the systemd launch option.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use orca_ptyd::{version, DaemonConfig, DEFAULT_SCROLLBACK_BYTES};

const USAGE: &str = "\
orca-ptyd — PTY daemon for the orca-rs runtime

Usage: orca-ptyd [OPTIONS]

Options:
  --data-dir <DIR>     Data directory for the socket, token and log
                       [default: $ORCA_USER_DATA_PATH or ~/.config/orca-rs]
  --socket <PATH>      Socket path [default: <data-dir>/orca-ptyd.sock]
  --scrollback <BYTES> Default scrollback per PTY [default: 1 MiB]
  -h, --help           Print this help
  -V, --version        Print the version
";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("orca-ptyd: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    match parse_args(std::env::args().skip(1))? {
        Invocation::Help => {
            print!("{USAGE}");
            Ok(())
        }
        Invocation::Version => {
            println!("orca-ptyd {}", version());
            Ok(())
        }
        Invocation::Serve(config) => {
            let _ = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::INFO)
                .with_target(false)
                .try_init();
            // Leave the launcher's session when possible; a systemd scope may
            // already run us as a session leader, in which case this is EPERM.
            let _ = nix::unistd::setsid();
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .context("build the tokio runtime")?;
            runtime.block_on(orca_ptyd::daemon::run(config))
        }
    }
}

enum Invocation {
    Help,
    Version,
    Serve(DaemonConfig),
}

fn parse_args(args: impl Iterator<Item = String>) -> Result<Invocation> {
    let mut data_dir: Option<PathBuf> = None;
    let mut socket: Option<PathBuf> = None;
    let mut scrollback: Option<usize> = None;
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        let mut value = |name: &str| -> Result<String> {
            args.next().with_context(|| format!("{name} needs a value"))
        };
        match arg.as_str() {
            "-h" | "--help" => return Ok(Invocation::Help),
            "-V" | "--version" => return Ok(Invocation::Version),
            "--data-dir" => data_dir = Some(PathBuf::from(value("--data-dir")?)),
            "--socket" => socket = Some(PathBuf::from(value("--socket")?)),
            "--scrollback" => {
                let raw = value("--scrollback")?;
                scrollback = Some(
                    raw.parse()
                        .with_context(|| format!("--scrollback {raw} is not a byte count"))?,
                );
            }
            other => bail!("unrecognised argument {other}\n\n{USAGE}"),
        }
    }
    let data_dir = data_dir.unwrap_or_else(default_data_dir);
    let mut config = DaemonConfig::new(data_dir);
    config.socket = socket;
    config.scrollback_bytes = scrollback.unwrap_or(DEFAULT_SCROLLBACK_BYTES);
    Ok(Invocation::Serve(config))
}

fn default_data_dir() -> PathBuf {
    if let Some(path) = std::env::var_os("ORCA_USER_DATA_PATH") {
        return PathBuf::from(path);
    }
    let home = std::env::var_os("HOME").unwrap_or_default();
    PathBuf::from(home).join(".config").join("orca-rs")
}
