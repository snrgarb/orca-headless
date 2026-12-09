#![allow(dead_code)]

//! Shared helpers for the `orca-ptyd` integration tests.
//! Every test runs its daemon in a fresh temporary directory and kills it in
//! [`Daemon`]'s `Drop`, including the PTY children if the daemon was killed
//! before it could clean up.

use std::path::Path;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use orca_ptyd::client::PtyOutput;
use orca_ptyd::protocol::{EventFrame, ExitStatus};
use orca_ptyd::spawn::{spawn_daemon, SpawnOptions};
use orca_ptyd::{codec, socket_path, Client, CreateParams, CreateResult};
use serde_json::Value;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

/// A daemon started for one test, with its temporary data directory.
pub struct Daemon {
    dir: TempDir,
    pids: Vec<u32>,
    children: Vec<u32>,
}

impl Daemon {
    /// Start a daemon with the default detached launch and wait for `hello`.
    pub async fn start() -> Result<Self> {
        let dir = TempDir::new().context("temp dir")?;
        let pid = spawn_daemon(dir.path(), &SpawnOptions::default())?;
        let daemon = Self {
            dir,
            pids: vec![pid],
            children: Vec::new(),
        };
        daemon.wait_ready().await?;
        Ok(daemon)
    }

    /// Wrap an already-running daemon (for example from `connect_or_spawn`).
    pub fn adopt(dir: TempDir, pid: u32) -> Self {
        Self {
            dir,
            pids: vec![pid],
            children: Vec::new(),
        }
    }

    /// The daemon's data directory.
    pub fn data_dir(&self) -> &Path {
        self.dir.path()
    }

    /// The first daemon pid.
    pub fn pid(&self) -> u32 {
        self.pids[0]
    }

    /// Wait until the daemon answers `hello`.
    pub async fn wait_ready(&self) -> Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if Client::connect(self.data_dir()).await.is_ok() {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("orca-ptyd did not answer in {}", self.data_dir().display());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// A connected client.
    pub async fn client(&self) -> Result<Client> {
        Client::connect(self.data_dir()).await
    }

    /// Remember a PTY child so `Drop` can kill it if the daemon cannot.
    pub fn track(&mut self, pid: u32) {
        self.children.push(pid);
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        for pid in &self.pids {
            let _ = kill(Pid::from_raw(*pid as i32), Signal::SIGTERM);
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let alive = self
                .pids
                .iter()
                .any(|pid| kill(Pid::from_raw(*pid as i32), None).is_ok());
            if !alive || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        for pid in &self.pids {
            let _ = kill(Pid::from_raw(*pid as i32), Signal::SIGKILL);
        }
        for pid in &self.children {
            let _ = kill(Pid::from_raw(*pid as i32), Signal::SIGKILL);
        }
    }
}

/// Create a PTY and track its child.
pub async fn create(
    daemon: &mut Daemon,
    client: &Client,
    params: CreateParams,
) -> Result<CreateResult> {
    let created = client.create(params).await?;
    daemon.track(created.pid);
    Ok(created)
}

/// The PTY's scrollback as text.
pub async fn snapshot_text(client: &Client, pty_id: &str) -> Result<String> {
    let snapshot = client.snapshot(pty_id).await?;
    let bytes = codec::decode(&snapshot.data).context("decode snapshot")?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Poll the scrollback until it contains `needle`.
pub async fn wait_for_output(
    client: &Client,
    pty_id: &str,
    needle: &str,
    limit: Duration,
) -> Result<String> {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        let text = snapshot_text(client, pty_id).await?;
        if text.contains(needle) {
            return Ok(text);
        }
        if tokio::time::Instant::now() >= deadline {
            bail!("timed out waiting for {needle:?}; output was {text:?}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Poll until the PTY reports an exit status.
pub async fn wait_for_exit(client: &Client, pty_id: &str, limit: Duration) -> Result<ExitStatus> {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        let snapshot = client.snapshot(pty_id).await?;
        if let Some(status) = snapshot.exit_status {
            return Ok(status);
        }
        if tokio::time::Instant::now() >= deadline {
            bail!("PTY {pty_id} did not exit in time");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Read output events until `needle` appears.
pub async fn read_stream_until(
    output: &mut PtyOutput,
    needle: &[u8],
    limit: Duration,
) -> Result<Vec<u8>> {
    let deadline = tokio::time::Instant::now() + limit;
    let mut collected = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, output.next()).await {
            Ok(Some(EventFrame::Output { data, .. })) => {
                collected.extend(codec::decode(&data).context("decode output event")?);
                if collected
                    .windows(needle.len())
                    .any(|window| window == needle)
                {
                    return Ok(collected);
                }
            }
            Ok(Some(EventFrame::Exit { status, .. })) => {
                bail!("PTY exited before output arrived: {status:?}");
            }
            Ok(Some(EventFrame::Gap {
                skipped, cursor, ..
            })) => {
                bail!("output stream lost bytes before {needle:?}: skipped {skipped} chunks at offset {cursor}");
            }
            Ok(None) => bail!("output stream closed"),
            Err(_) => bail!(
                "timed out waiting for {:?}; saw {:?}",
                String::from_utf8_lossy(needle),
                String::from_utf8_lossy(&collected)
            ),
        }
    }
}

/// Send raw request frames to the daemon and return one reply each.
pub async fn raw_exchange(data_dir: &Path, requests: &[Value]) -> Result<Vec<Value>> {
    let stream = UnixStream::connect(socket_path(data_dir))
        .await
        .context("connect raw client")?;
    let (read_half, mut write_half) = stream.into_split();
    let mut lines = BufReader::new(read_half).lines();
    let mut replies = Vec::with_capacity(requests.len());
    for request in requests {
        let mut line = serde_json::to_string(request).context("serialise raw request")?;
        line.push('\n');
        write_half
            .write_all(line.as_bytes())
            .await
            .context("write raw request")?;
        write_half.flush().await.context("flush raw request")?;
        let reply = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .context("daemon did not answer a raw request")?
            .context("read raw reply")?
            .context("daemon closed the raw connection")?;
        replies.push(serde_json::from_str(&reply).context("parse raw reply")?);
    }
    Ok(replies)
}
