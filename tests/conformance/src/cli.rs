use std::path::{Path, PathBuf};

/// The default Node binary bundled with the installed Orca runtime.
pub const DEFAULT_NODE: &str =
    "/opt/orca-server/runtimes/node-e32e2d16081cf644f88392934288086e7662529d0d43277c34f7aad2207cfafb/bin/node";
/// The default CLI bundle shipped with Orca 1.4.279.
pub const DEFAULT_CLI_JS: &str = "/opt/orca-server/orcad/out/cli/index.js";

/// Paths to the stock Orca CLI entry points.
///
/// The `orca` wrapper on `PATH` hardcodes the live `ORCA_USER_DATA_PATH`, so the
/// harness never calls it: it invokes the bundle directly with a Node binary of
/// its own choosing.
#[derive(Debug, Clone)]
pub struct CliPaths {
    pub node: PathBuf,
    pub js: PathBuf,
}

impl CliPaths {
    /// Read `ORCA_RS_CLI_NODE` / `ORCA_RS_CLI_JS`, falling back to the installed
    /// Orca 1.4.279 bundle.
    pub fn discover() -> Self {
        Self {
            node: std::env::var_os("ORCA_RS_CLI_NODE")
                .map_or_else(|| PathBuf::from(DEFAULT_NODE), PathBuf::from),
            js: std::env::var_os("ORCA_RS_CLI_JS")
                .map_or_else(|| PathBuf::from(DEFAULT_CLI_JS), PathBuf::from),
        }
    }

    pub fn is_available(&self) -> bool {
        self.node.is_file() && self.js.is_file()
    }

    /// A short reason for skipping CLI-driven tests when the bundle is absent.
    pub fn unavailable_reason(&self) -> String {
        format!(
            "stock Orca CLI not found (node={}, js={}); set ORCA_RS_CLI_NODE and ORCA_RS_CLI_JS to run the CLI conformance tests",
            self.node.display(),
            self.js.display()
        )
    }
}

/// Build a `Command` for the CLI, clearing the environment first.
pub(crate) fn command(cli: &CliPaths, data_dir: &Path, cwd: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(&cli.node);
    cmd.arg(&cli.js);
    cmd.current_dir(cwd);
    cmd.env_clear();
    // Only these reach the child. `PATH` is deliberately minimal: the CLI is
    // invoked through an absolute Node path and must not find helper binaries
    // from the caller's shell.
    cmd.env("PATH", "/usr/bin:/bin");
    cmd.env("HOME", data_dir);
    cmd.env("ORCA_USER_DATA_PATH", data_dir);
    cmd.env("XDG_CONFIG_HOME", data_dir.join("xdg"));
    cmd.env("XDG_RUNTIME_DIR", data_dir.join("xdg/run"));
    cmd.env("TMPDIR", data_dir.join("tmp"));
    cmd
}
