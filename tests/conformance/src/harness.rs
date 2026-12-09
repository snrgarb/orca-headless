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
    /// Create an isolated `ORCA_USER_DATA_PATH` under `/tmp`.
    ///
    /// The temp directory is mode 0700 and short, so the unix socket stays well
    /// under the ~107-byte path limit.
    pub fn new() -> Result<Self> {
        let data = tempfile::Builder::new()
            .prefix("orca-rs-conformance-")
            .tempdir_in("/tmp")
            .context("create harness temp dir under /tmp")?;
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
        command.env_clear();
        command.env("PATH", "/usr/bin:/bin");
        command.env("HOME", self.data.path());
        command.env("ORCA_USER_DATA_PATH", self.data.path());
        command.env("XDG_CONFIG_HOME", self.data.path().join("xdg"));
        command.env("XDG_RUNTIME_DIR", self.data.path().join("xdg/run"));
        command.env("TMPDIR", self.data.path().join("tmp"));
        command.current_dir(&self.cwd);
        let child = command
            .spawn()
            .with_context(|| format!("spawn runtime {command:?}"))?;
        self.runtime = Runtime::Child(child);
        self.wait_for_runtime(Duration::from_secs(20))?;
        Ok(self)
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
        let mut cmd = cli::command(&self.cli, self.data.path(), &self.cwd);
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
