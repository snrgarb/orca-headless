//! A harness around "a runtime under test" plus an isolated stock CLI.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::Value;
use tempfile::TempDir;

use crate::cli::{self, CliPaths};
use crate::runtime_file::RuntimeFile;
use crate::stub::StubRuntime;

/// Where the runtime under test comes from.
enum Runtime {
    Stub(StubRuntime),
    Child(Child),
    None,
}

pub struct Harness {
    data: TempDir,
    cwd: PathBuf,
    runtime: Runtime,
    cli: CliPaths,
}

impl Harness {
    /// Create an isolated `ORCA_USER_DATA_PATH` in the system temp directory.
    ///
    /// The temp directory is mode 0700 and its name is short, so the unix socket
    /// stays well under the ~107-byte path limit. A temp dir that is too deep
    /// fails with a message naming `TMPDIR` rather than falling back to a
    /// hardcoded location.
    pub fn new() -> Result<Self> {
        let data = tempfile::Builder::new()
            .prefix("orca-rs-conformance-")
            .tempdir_in(short_temp_root()?)
            .context("create harness temp dir")?;
        let data_path = data.path().to_path_buf();
        std::fs::create_dir_all(data_path.join("xdg/run"))?;
        std::fs::create_dir_all(data_path.join("tmp"))?;
        let cwd = data_path.clone();
        Ok(Self {
            data,
            cwd,
            runtime: Runtime::None,
            cli: CliPaths::discover(),
        })
    }

    pub fn data_dir(&self) -> &Path {
        self.data.path()
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn cli(&self) -> &CliPaths {
        &self.cli
    }

    /// Start the in-process scripted stub as the runtime under test.
    pub fn spawn_stub(&mut self, script: crate::stub::Script) -> Result<&mut Self> {
        let stub = StubRuntime::start(self.data.path(), script).context("start stub runtime")?;
        self.runtime = Runtime::Stub(stub);
        Ok(self)
    }

    /// Start a real runtime binary, for example `orca-rs serve`.
    ///
    /// The child is given a cleared environment plus the same isolated
    /// `ORCA_USER_DATA_PATH`, `HOME` and XDG paths the CLI will use. The method
    /// waits until `orca-runtime.json` appears and its socket accepts a
    /// connection.
    pub fn spawn_runtime(&mut self, command: &mut Command) -> Result<&mut Self> {
        self.spawn_runtime_with_env(command, &[])
    }

    /// [`Harness::spawn_runtime`] with extra environment variables set after the
    /// isolated environment, so a test can point the runtime at a binary it
    /// knows (`ORCA_PTYD_BIN`) without undoing the isolation.
    pub fn spawn_runtime_with_env(
        &mut self,
        command: &mut Command,
        env: &[(String, String)],
    ) -> Result<&mut Self> {
        cli::apply_isolated_env(command, self.data.path());
        for (key, value) in env {
            command.env(key, value);
        }
        command.current_dir(&self.cwd);
        let child = command
            .spawn()
            .with_context(|| format!("spawn runtime {command:?}"))?;
        self.runtime = Runtime::Child(child);
        self.wait_for_runtime(Duration::from_secs(20))?;
        Ok(self)
    }

    /// Stop the runtime under test, keeping its data folder and database.
    ///
    /// Used by restart tests: the next [`Harness::spawn_runtime`] on the same
    /// harness sees the state the previous process left on disk.
    pub fn stop_runtime(&mut self) {
        if let Runtime::Child(child) = &mut self.runtime {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.runtime = Runtime::None;
    }

    /// The runtime child's pid, when a real runtime is running.
    pub fn runtime_pid(&self) -> Option<u32> {
        match &self.runtime {
            Runtime::Child(child) => Some(child.id()),
            _ => None,
        }
    }

    /// Wait for a runtime that was signalled to exit, then forget it.
    ///
    /// [`Harness::stop_runtime`] kills and reaps; this is for tests that send
    /// their own signal (SIGTERM, SIGKILL) and need the process reaped before
    /// the replacement starts, so no zombie is left behind.
    pub fn wait_runtime(&mut self) {
        if let Runtime::Child(child) = &mut self.runtime {
            let _ = child.wait();
        }
        self.runtime = Runtime::None;
    }

    fn wait_for_runtime(&self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            if Instant::now() > deadline {
                bail!(
                    "runtime did not publish {} within {timeout:?}",
                    RuntimeFile::path(self.data.path()).display()
                );
            }
            if let Ok(file) = RuntimeFile::read(self.data.path()) {
                if let Some(endpoint) = file.unix_endpoint() {
                    if UnixStream::connect(endpoint).is_ok() {
                        return Ok(());
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The runtime file the CLI reads.
    pub fn runtime_file(&self) -> Result<RuntimeFile> {
        RuntimeFile::read(self.data.path()).context("read orca-runtime.json")
    }

    /// True when the stock CLI bundle is installed.
    pub fn cli_available(&self) -> bool {
        self.cli.is_available()
    }

    /// Run the stock CLI with a cleared environment and `--json`-style argv.
    pub fn run_cli(&self, args: &[String]) -> Result<CliOutput> {
        self.run_cli_with_env(args, &[])
    }

    /// Environment additions for a single case (capture-only cases such as the
    /// `ORCA_TERMINAL_HANDLE` paths). Never used to point at a live runtime.
    pub fn run_cli_with_env(&self, args: &[String], env: &[(String, String)]) -> Result<CliOutput> {
        self.run_cli_in_with_env(&self.cwd, args, env)
    }

    /// Run the stock CLI from `cwd`, for commands such as `worktree current`
    /// that resolve the caller's directory.
    pub fn run_cli_in(&self, cwd: &Path, args: &[String]) -> Result<CliOutput> {
        self.run_cli_in_with_env(cwd, args, &[])
    }

    fn run_cli_in_with_env(
        &self,
        cwd: &Path,
        args: &[String],
        env: &[(String, String)],
    ) -> Result<CliOutput> {
        let mut cmd = cli::command(&self.cli, self.data.path(), cwd);
        for (key, value) in env {
            cmd.env(key, value);
        }
        cmd.args(args);
        let output = cmd.output().context("run stock orca CLI")?;
        Ok(CliOutput {
            status: output.status,
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    /// Recorded requests from the stub, if the stub is the runtime.
    pub fn recorded_requests(&self) -> Vec<crate::stub::RecordedRequest> {
        match &self.runtime {
            Runtime::Stub(stub) => stub.recorded(),
            _ => Vec::new(),
        }
    }

    /// Open a raw connection to the runtime socket and exchange one frame.
    ///
    /// Returns the parsed reply and whether the peer closed the connection
    /// afterwards.
    pub fn raw_request(&self, frame: &Value) -> Result<(Value, bool)> {
        let file = self.runtime_file()?;
        let endpoint = file
            .unix_endpoint()
            .context("runtime file has no unix transport")?
            .to_owned();
        let mut stream = UnixStream::connect(&endpoint).context("connect to runtime socket")?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.write_all(frame.to_string().as_bytes())?;
        stream.write_all(b"\n")?;
        stream.flush()?;

        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).context("read runtime reply")?;
        if line.trim().is_empty() {
            bail!("runtime closed the connection without a reply");
        }
        let reply: Value = serde_json::from_str(line.trim()).context("parse runtime reply")?;

        // A short probe: does the peer close right away? A timeout means the
        // connection is still open, which is a normal answer for most methods.
        reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(250)))?;
        let mut probe = String::new();
        let closed = matches!(reader.read_line(&mut probe), Ok(0));
        Ok((reply, closed))
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Runtime::Child(child) = &mut self.runtime {
            let _ = child.kill();
            let _ = child.wait();
        }
        // Drop the runtime (and join the stub's accept thread) while the temp
        // dir still exists; field order alone would remove the socket first.
        self.runtime = Runtime::None;
    }
}

/// A temp root whose path still leaves room for the harness prefix, a random
/// suffix and `/s.sock` under the ~107-byte unix socket limit.
///
/// When the system temp dir is too deep, fail with the offending path rather
/// than guessing at a shorter location; `TMPDIR` is the one knob that changes
/// this.
fn short_temp_root() -> Result<PathBuf> {
    // "orca-rs-conformance-" (20) + a 10-char random suffix + "/s.sock" (7).
    const OVERHEAD: usize = 37;
    const SOCKET_LIMIT: usize = 100;

    let root = std::env::temp_dir();
    if root.as_os_str().as_encoded_bytes().len() + OVERHEAD <= SOCKET_LIMIT {
        return Ok(root);
    }
    bail!(
        "temp dir {} is too long for a unix socket ({} + {OVERHEAD} bytes must be at most \
         {SOCKET_LIMIT}); set TMPDIR to a shorter path",
        root.display(),
        root.as_os_str().as_encoded_bytes().len()
    )
}

#[derive(Debug)]
pub struct CliOutput {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

impl CliOutput {
    pub fn exit_code(&self) -> Option<i32> {
        self.status.code()
    }

    pub fn combined(&self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }

    /// Parse the `--json` envelope the CLI prints.
    pub fn json(&self) -> Result<Value> {
        let text = self.stdout.trim();
        // The CLI may print a warning line before the envelope; take the last
        // JSON object in the stream.
        let start = text.find('{').context("no JSON object in CLI stdout")?;
        serde_json::from_str(&text[start..]).context("parse CLI JSON output")
    }
}
