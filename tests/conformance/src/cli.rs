use std::path::{Path, PathBuf};
use std::process::Command;

/// Fallback Node binary bundled with the installed Orca runtime.
///
/// `CliPaths::discover` prefers the path parsed from the `orca` wrapper so a
/// Node upgrade does not silently break the harness; this constant is only used
/// when the wrapper cannot be read.
pub const DEFAULT_NODE: &str =
    "/opt/orca-server/runtimes/node-e32e2d16081cf644f88392934288086e7662529d0d43277c34f7aad2207cfafb/bin/node";
/// Fallback CLI bundle shipped with Orca 1.4.279.
pub const DEFAULT_CLI_JS: &str = "/opt/orca-server/orcad/out/cli/index.js";

/// The wrapper whose text names the live Node and CLI paths.
const WRAPPER_RELATIVE: &str = ".config/orca/cli/bin/orca";

/// Paths to the stock Orca CLI entry points.
///
/// The `orca` wrapper on `PATH` hardcodes the live `ORCA_USER_DATA_PATH`, so the
/// harness never calls it: it invokes the bundle directly with a Node binary of
/// its own choosing. The wrapper is read (never executed) only to learn the
/// current Node path and CLI bundle.
#[derive(Debug, Clone)]
pub struct CliPaths {
    pub node: PathBuf,
    pub js: PathBuf,
}

impl CliPaths {
    /// Read `ORCA_RS_CLI_NODE` / `ORCA_RS_CLI_JS`, then the paths named in the
    /// installed `orca` wrapper, then the baked-in Orca 1.4.279 defaults.
    pub fn discover() -> Self {
        let derived = derive_from_wrapper();
        let node = std::env::var_os("ORCA_RS_CLI_NODE")
            .map(PathBuf::from)
            .or_else(|| derived.as_ref().map(|(node, _)| node.clone()))
            .unwrap_or_else(|| PathBuf::from(DEFAULT_NODE));
        let js = std::env::var_os("ORCA_RS_CLI_JS")
            .map(PathBuf::from)
            .or_else(|| derived.map(|(_, js)| js))
            .unwrap_or_else(|| PathBuf::from(DEFAULT_CLI_JS));
        Self { node, js }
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

/// Read the wrapper text without executing it. The wrapper's last command is
/// `exec '<node>' '<js>' "$@"`.
fn derive_from_wrapper() -> Option<(PathBuf, PathBuf)> {
    let home = std::env::var_os("HOME")?;
    let wrapper = PathBuf::from(home).join(WRAPPER_RELATIVE);
    let text = std::fs::read_to_string(wrapper).ok()?;
    parse_wrapper(&text)
}

fn parse_wrapper(text: &str) -> Option<(PathBuf, PathBuf)> {
    let exec = text
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("exec "))?;
    let words = shell_words(&exec["exec ".len()..]);
    match words.as_slice() {
        [node, js, ..] => Some((PathBuf::from(node), PathBuf::from(js))),
        _ => None,
    }
}

/// Split a shell line on whitespace, honouring single and double quotes. The
/// wrapper only uses simple quoting; nothing here is ever executed.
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

/// Announce that a CLI-driven test was skipped because the stock CLI is not
/// installed. The skip is loud, and `ORCA_RS_REQUIRE_CLI=1` turns it into a
/// failure so a CI run cannot pass without ever exercising the CLI.
pub fn skip_cli(reason: &str) -> Result<(), anyhow::Error> {
    if std::env::var("ORCA_RS_REQUIRE_CLI").as_deref() == Ok("1") {
        anyhow::bail!("ORCA_RS_REQUIRE_CLI=1 but the stock Orca CLI is unavailable: {reason}");
    }
    eprintln!("SKIPPED: {reason}");
    Ok(())
}

/// Build a `Command` for the CLI, clearing the environment first.
pub(crate) fn command(cli: &CliPaths, data_dir: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(&cli.node);
    cmd.arg(&cli.js);
    cmd.current_dir(cwd);
    apply_isolated_env(&mut cmd, data_dir);
    cmd
}

/// Clear the environment and set exactly the variables a runtime or CLI child is
/// allowed to see. Shared by the CLI command, `Harness::spawn_runtime` and
/// real-binary tests that spawn `orca-rs serve` themselves.
pub fn apply_isolated_env(cmd: &mut Command, data_dir: &Path) {
    cmd.env_clear();
    // `PATH` is deliberately minimal: both children are invoked through
    // absolute paths and must not find helper binaries from the caller's shell.
    cmd.env("PATH", "/usr/bin:/bin");
    cmd.env("HOME", data_dir);
    cmd.env("ORCA_USER_DATA_PATH", data_dir);
    cmd.env("XDG_CONFIG_HOME", data_dir.join("xdg"));
    cmd.env("XDG_RUNTIME_DIR", data_dir.join("xdg/run"));
    cmd.env("TMPDIR", data_dir.join("tmp"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapper_parse_finds_node_and_cli() {
        let text = "#!/usr/bin/env sh\nset -eu\nexport X=1\nexec '/opt/node/bin/node' '/opt/cli/index.js' \"$@\"\n";
        let (node, js) = parse_wrapper(text).expect("wrapper parses");
        assert_eq!(node, PathBuf::from("/opt/node/bin/node"));
        assert_eq!(js, PathBuf::from("/opt/cli/index.js"));
    }

    #[test]
    fn wrapper_parse_rejects_a_wrapper_without_exec() {
        assert!(parse_wrapper("#!/bin/sh\necho hi\n").is_none());
    }

    #[test]
    fn quoted_words_are_split_correctly() {
        assert_eq!(
            shell_words("'/a b/node' \"/c d/index.js\" \"$@\""),
            vec!["/a b/node", "/c d/index.js", "$@"]
        );
    }
}
