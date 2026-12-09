//! The runtime-side client: one socket, request/reply plus event streaming.
//!
//! [`Client::connect_or_spawn`] is the entry point the runtime uses: it attaches
//! to a live daemon when one answers `hello` and otherwise launches a detached
//! one (see [`crate::spawn`]). Dropping a client closes its connection; the
//! daemon and its PTYs keep running.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{timeout, Instant};

use crate::frame::{self, Frame};
use crate::protocol::{
    AttachParams, AttachResult, CreateParams, CreateResult, EventFrame, HelloParams, HelloResult,
    ListResult, PtyInfo, PtyParams, RequestFrame, ResizeParams, ResponseFrame, SignalParams,
    SnapshotResult, WriteParams,
};
use crate::spawn::{self, SpawnOptions};
use crate::{codec, socket_path, token_path, MAX_DAEMON_FRAME_BYTES, PROTOCOL_VERSION};

/// How long a request may take before the client gives up.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// How long `connect_or_spawn` waits for a freshly spawned daemon.
const DEFAULT_SPAWN_TIMEOUT: Duration = Duration::from_secs(10);

/// How often `connect_or_spawn` retries the handshake.
const SPAWN_POLL: Duration = Duration::from_millis(25);

/// Where output events queue before a subscriber reads them.
const EVENT_BUFFER: usize = 4096;

/// How to reach the daemon, or how to launch it when there is none.
#[derive(Debug, Clone)]
pub struct ConnectOptions {
    /// Launch the daemon through `systemd-run --user --scope` instead of a
    /// plain `setsid` child. Off by default: it exists for deployments where a
    /// runtime restart's `KillMode` would take the daemon down too. Never
    /// exercised by the test suite.
    pub systemd_scope: bool,
    /// Scrollback for PTYs that do not request their own.
    pub scrollback_bytes: Option<usize>,
    /// Where the daemon writes its log; defaults to `orca-ptyd.log` in the
    /// data directory.
    pub daemon_log: Option<PathBuf>,
    /// How long to wait for a spawned daemon to answer.
    pub spawn_timeout: Duration,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            systemd_scope: false,
            scrollback_bytes: None,
            daemon_log: None,
            spawn_timeout: DEFAULT_SPAWN_TIMEOUT,
        }
    }
}

/// A daemon request that the daemon refused.
#[derive(Debug, Clone)]
pub struct RpcError {
    /// The structured error code, for example `not_found`.
    pub code: String,
    /// The human-readable message.
    pub message: String,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for RpcError {}

/// A connected daemon client.
pub struct Client {
    inner: Arc<Inner>,
}

struct Inner {
    out: mpsc::UnboundedSender<String>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<ResponseFrame>>>>,
    events: broadcast::Sender<EventFrame>,
    next_id: AtomicU64,
    daemon_pid: AtomicU32,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// The live output stream for one PTY.
pub struct PtyOutput {
    pty_id: String,
    /// Where the attached snapshot ended in the PTY's byte stream.
    pub cursor: u64,
    /// Whether the child had already exited at attach time.
    pub exited: bool,
    /// The exit status at attach time.
    pub exit_status: Option<crate::protocol::ExitStatus>,
    events: broadcast::Receiver<EventFrame>,
    /// Byte offset the consumer has been handed up to, so stale chunks from
    /// before the snapshot are skipped and a real gap is reported.
    next_offset: u64,
    /// A frame held back because a gap marker had to be reported first.
    pending: Option<EventFrame>,
}

impl PtyOutput {
    /// The id of the PTY this stream follows.
    pub fn pty_id(&self) -> &str {
        &self.pty_id
    }

    /// The byte offset the consumer has been handed up to.
    pub fn next_offset(&self) -> u64 {
        self.next_offset
    }

    /// The next output, exit or gap event for this PTY.
    ///
    /// Output chunks that the attach snapshot already covered are skipped, and
    /// any discontinuity (client lag or a daemon subscription dropped for a
    /// slow client) is reported as an [`EventFrame::Gap`]: the caller should
    /// re-attach to take a fresh snapshot when it cannot tolerate the loss.
    pub async fn next(&mut self) -> Option<EventFrame> {
        if let Some(frame) = self.pending.take() {
            if let EventFrame::Output { offset, data, .. } = &frame {
                let end = offset.saturating_add(codec::decoded_len(data) as u64);
                self.next_offset = self.next_offset.max(end);
            }
            return Some(frame);
        }
        loop {
            match self.events.recv().await {
                Ok(EventFrame::Output {
                    pty_id,
                    offset,
                    data,
                }) => {
                    if pty_id != self.pty_id {
                        continue;
                    }
                    let end = offset.saturating_add(codec::decoded_len(&data) as u64);
                    if end <= self.next_offset {
                        // The snapshot already covered this chunk.
                        continue;
                    }
                    if offset > self.next_offset {
                        // A chunk arrived past where we are: report the gap,
                        // then hand the chunk over on the next call.
                        let gap = EventFrame::Gap {
                            pty_id: self.pty_id.clone(),
                            skipped: 1,
                            cursor: self.next_offset,
                        };
                        self.pending = Some(EventFrame::Output {
                            pty_id,
                            offset,
                            data,
                        });
                        return Some(gap);
                    }
                    if offset < self.next_offset {
                        // Stale prefix: drop the bytes the snapshot rendered.
                        let Some(trimmed) =
                            trim_prefix(&data, (self.next_offset - offset) as usize)
                        else {
                            continue;
                        };
                        let offset = self.next_offset;
                        self.next_offset += trimmed.len() as u64;
                        return Some(EventFrame::Output {
                            pty_id: self.pty_id.clone(),
                            offset,
                            data: codec::encode(&trimmed),
                        });
                    }
                    self.next_offset = end;
                    return Some(EventFrame::Output {
                        pty_id,
                        offset,
                        data,
                    });
                }
                Ok(event) if event.pty_id() == self.pty_id => return Some(event),
                Ok(_) => continue,
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(pty = %self.pty_id, skipped, "client output lagged");
                    return Some(EventFrame::Gap {
                        pty_id: self.pty_id.clone(),
                        skipped,
                        cursor: self.next_offset,
                    });
                }
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }
}

/// Drop the first `skip` decoded bytes of a base64 chunk.
fn trim_prefix(data: &str, skip: usize) -> Option<Vec<u8>> {
    let bytes = codec::decode(data).ok()?;
    if skip >= bytes.len() {
        return None;
    }
    Some(bytes[skip..].to_vec())
}

impl Client {
    /// Attach to the daemon for `data_dir`, failing when none is listening.
    pub async fn connect(data_dir: impl AsRef<Path>) -> Result<Self> {
        let data_dir = data_dir.as_ref();
        let token = fs::read_to_string(token_path(data_dir))
            .with_context(|| format!("read daemon token in {}", data_dir.display()))?;
        let stream = UnixStream::connect(socket_path(data_dir))
            .await
            .with_context(|| format!("connect to orca-ptyd in {}", data_dir.display()))?;
        Self::handshake(stream, token.trim()).await
    }

    /// Attach to a live daemon, or spawn a detached one and attach to it.
    pub async fn connect_or_spawn(data_dir: impl AsRef<Path>) -> Result<Self> {
        Self::connect_or_spawn_with(data_dir, ConnectOptions::default()).await
    }

    /// [`Client::connect_or_spawn`] with explicit launch options.
    pub async fn connect_or_spawn_with(
        data_dir: impl AsRef<Path>,
        options: ConnectOptions,
    ) -> Result<Self> {
        let data_dir = data_dir.as_ref();
        if let Ok(client) = Self::connect(data_dir).await {
            return Ok(client);
        }
        // If the launcher itself cannot start (missing binary, and the
        // `systemd-run` scope fallback failed too) nothing will ever answer,
        // so fail now instead of polling the full spawn timeout and blaming
        // the daemon.
        spawn::spawn_daemon(
            data_dir,
            &SpawnOptions {
                systemd_scope: options.systemd_scope,
                scrollback_bytes: options.scrollback_bytes,
                log: options.daemon_log.clone(),
            },
        )
        .context("could not start orca-ptyd")?;
        let deadline = Instant::now() + options.spawn_timeout;
        loop {
            match Self::connect(data_dir).await {
                Ok(client) => return Ok(client),
                Err(error) => {
                    if Instant::now() >= deadline {
                        return Err(error).context("orca-ptyd did not answer after spawning");
                    }
                }
            }
            tokio::time::sleep(SPAWN_POLL).await;
        }
    }

    async fn handshake(stream: UnixStream, token: &str) -> Result<Self> {
        let (read_half, write_half) = stream.into_split();
        let (out, out_rx) = mpsc::unbounded_channel::<String>();
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let (events, _) = broadcast::channel(EVENT_BUFFER);

        let writer = tokio::spawn(write_loop(write_half, out_rx));
        let reader = tokio::spawn(read_loop(read_half, Arc::clone(&pending), events.clone()));
        let client = Self {
            inner: Arc::new(Inner {
                out,
                pending,
                events,
                next_id: AtomicU64::new(1),
                daemon_pid: AtomicU32::new(0),
                tasks: vec![writer, reader],
            }),
        };

        let params = serde_json::to_value(HelloParams {
            version: PROTOCOL_VERSION,
            token: token.to_string(),
        })?;
        let result = client.request("hello", params).await?;
        let hello: HelloResult =
            serde_json::from_value(result).context("unexpected hello result from orca-ptyd")?;
        if hello.version != PROTOCOL_VERSION {
            bail!(
                "orca-ptyd speaks protocol {}, not {}",
                hello.version,
                PROTOCOL_VERSION
            );
        }
        client.inner.daemon_pid.store(hello.pid, Ordering::SeqCst);
        Ok(client)
    }

    /// The daemon's process id.
    pub fn daemon_pid(&self) -> u32 {
        self.inner.daemon_pid.load(Ordering::SeqCst)
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = oneshot::channel();
        lock(&self.inner.pending).insert(id, sender);
        let frame = RequestFrame {
            id,
            method: method.to_string(),
            params,
        };
        let line = serde_json::to_string(&frame).context("serialise daemon request")?;
        if self.inner.out.send(line).is_err() {
            bail!("orca-ptyd connection closed");
        }
        let response = timeout(REQUEST_TIMEOUT, receiver)
            .await
            .context("orca-ptyd did not answer in time")?
            .context("orca-ptyd connection closed")?;
        if let Some(error) = response.error {
            return Err(RpcError {
                code: error.code,
                message: error.message,
            }
            .into());
        }
        Ok(response.result.unwrap_or(Value::Null))
    }

    /// Create a PTY and return its id and child pid.
    pub async fn create(&self, params: CreateParams) -> Result<CreateResult> {
        let params = serde_json::to_value(params)?;
        let result = self.request("create", params).await?;
        serde_json::from_value(result).context("unexpected create result")
    }

    /// Every PTY the daemon knows, in creation order.
    pub async fn list(&self) -> Result<Vec<PtyInfo>> {
        let result = self.request("list", json!({})).await?;
        let list: ListResult = serde_json::from_value(result).context("unexpected list result")?;
        Ok(list.ptys)
    }

    /// The buffered scrollback and exit state of a PTY.
    pub async fn snapshot(&self, pty_id: &str) -> Result<SnapshotResult> {
        let result = self
            .request("snapshot", json!({ "pty_id": pty_id }))
            .await?;
        serde_json::from_value(result).context("unexpected snapshot result")
    }

    /// Write bytes to a PTY as if typed.
    pub async fn write(&self, pty_id: &str, data: &[u8]) -> Result<()> {
        self.request(
            "write",
            serde_json::to_value(WriteParams {
                pty_id: pty_id.to_string(),
                data: codec::encode(data),
            })?,
        )
        .await?;
        Ok(())
    }

    /// Resize a PTY.
    pub async fn resize(&self, pty_id: &str, cols: u16, rows: u16) -> Result<()> {
        self.request(
            "resize",
            serde_json::to_value(ResizeParams {
                pty_id: pty_id.to_string(),
                cols,
                rows,
            })?,
        )
        .await?;
        Ok(())
    }

    /// Send a signal to a PTY's child.
    pub async fn signal(&self, pty_id: &str, signal: i32) -> Result<()> {
        self.request(
            "signal",
            serde_json::to_value(SignalParams {
                pty_id: pty_id.to_string(),
                signal,
            })?,
        )
        .await?;
        Ok(())
    }

    /// Kill a PTY's child with SIGKILL, keeping its scrollback and exit status.
    pub async fn kill(&self, pty_id: &str) -> Result<()> {
        self.request("kill", json!({ "pty_id": pty_id })).await?;
        Ok(())
    }

    /// Kill a PTY's child if needed and drop its record.
    pub async fn reap(&self, pty_id: &str) -> Result<()> {
        self.request(
            "reap",
            serde_json::to_value(PtyParams {
                pty_id: pty_id.to_string(),
            })?,
        )
        .await?;
        Ok(())
    }

    /// Attach to a PTY: its snapshot plus the live event stream.
    pub async fn attach(&self, pty_id: &str) -> Result<PtyOutput> {
        let events = self.inner.events.subscribe();
        let result = self
            .request(
                "attach",
                serde_json::to_value(AttachParams {
                    pty_id: pty_id.to_string(),
                })?,
            )
            .await?;
        let attached: AttachResult =
            serde_json::from_value(result).context("unexpected attach result")?;
        Ok(PtyOutput {
            pty_id: attached.pty_id,
            cursor: attached.cursor,
            exited: attached.exited,
            exit_status: attached.exit_status,
            events,
            next_offset: attached.cursor,
            pending: None,
        })
    }

    /// Ask the daemon to end every PTY and exit.
    ///
    /// The daemon acknowledges first, then tears its PTYs down like SIGTERM.
    /// A connection that closes instead of replying still means the daemon is
    /// going away, so callers treat a failure here as "asked and gone".
    pub async fn shutdown(&self) -> Result<()> {
        self.request("shutdown", json!({})).await?;
        Ok(())
    }

    /// Stop the event stream for a PTY; the PTY keeps running.
    pub async fn detach(&self, pty_id: &str) -> Result<()> {
        self.request(
            "detach",
            serde_json::to_value(AttachParams {
                pty_id: pty_id.to_string(),
            })?,
        )
        .await?;
        Ok(())
    }
}

async fn write_loop(mut write_half: OwnedWriteHalf, mut out_rx: mpsc::UnboundedReceiver<String>) {
    while let Some(line) = out_rx.recv().await {
        if write_half.write_all(line.as_bytes()).await.is_err()
            || write_half.write_all(b"\n").await.is_err()
            || write_half.flush().await.is_err()
        {
            break;
        }
    }
}

async fn read_loop(
    read_half: OwnedReadHalf,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<ResponseFrame>>>>,
    events: broadcast::Sender<EventFrame>,
) {
    let mut reader = BufReader::new(read_half);
    loop {
        let frame = match frame::read_frame(&mut reader, MAX_DAEMON_FRAME_BYTES).await {
            Ok(frame) => frame,
            Err(error) => {
                tracing::debug!(%error, "daemon connection read failed");
                break;
            }
        };
        let line = match frame {
            Frame::Line(line) => line,
            Frame::Eof => break,
            Frame::Oversized => {
                // The same bounded read protects the client: a buggy or hostile
                // daemon cannot make the runtime buffer an unbounded line.
                tracing::warn!(
                    limit = MAX_DAEMON_FRAME_BYTES,
                    "daemon sent an oversized frame; dropping the connection"
                );
                break;
            }
        };
        let text = String::from_utf8_lossy(&line);
        let value: Value = match serde_json::from_str(text.trim()) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(%error, "ignoring malformed daemon frame");
                continue;
            }
        };
        if value.get("event").is_some() {
            match serde_json::from_value::<EventFrame>(value) {
                Ok(event) => {
                    let _ = events.send(event);
                }
                Err(error) => tracing::warn!(%error, "ignoring malformed daemon event"),
            }
            continue;
        }
        let Some(id) = value.get("id").and_then(Value::as_u64) else {
            continue;
        };
        match serde_json::from_value::<ResponseFrame>(value) {
            Ok(response) => {
                if let Some(sender) = lock(&pending).remove(&id) {
                    let _ = sender.send(response);
                }
            }
            Err(error) => tracing::warn!(%error, id, "ignoring malformed daemon response"),
        }
    }
    // The connection is gone: fail every request still waiting instead of
    // letting it sit until its timeout.
    lock(&pending).clear();
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::{codec, PtyOutput};
    use crate::protocol::EventFrame;
    use tokio::sync::broadcast;

    fn chunk(pty_id: &str, offset: u64, bytes: &[u8]) -> EventFrame {
        EventFrame::Output {
            pty_id: pty_id.to_string(),
            offset,
            data: codec::encode(bytes),
        }
    }

    fn stream(receiver: broadcast::Receiver<EventFrame>, cursor: u64) -> PtyOutput {
        PtyOutput {
            pty_id: "p-1".to_string(),
            cursor,
            exited: false,
            exit_status: None,
            events: receiver,
            next_offset: cursor,
            pending: None,
        }
    }

    #[tokio::test]
    async fn skips_bytes_the_snapshot_already_covers() {
        let (sender, receiver) = broadcast::channel(16);
        let mut output = stream(receiver, 5);
        sender.send(chunk("p-1", 0, b"abcde")).expect("stale chunk");
        sender.send(chunk("p-1", 5, b"fg")).expect("fresh chunk");

        match output.next().await {
            Some(EventFrame::Output { offset, data, .. }) => {
                assert_eq!(offset, 5);
                assert_eq!(codec::decode(&data).expect("decode"), b"fg");
            }
            other => panic!("expected output, got {other:?}"),
        }
        assert_eq!(output.next_offset(), 7);
    }

    #[tokio::test]
    async fn trims_a_chunk_that_straddles_the_snapshot_end() {
        let (sender, receiver) = broadcast::channel(16);
        let mut output = stream(receiver, 3);
        sender.send(chunk("p-1", 0, b"abcde")).expect("chunk");

        match output.next().await {
            Some(EventFrame::Output { offset, data, .. }) => {
                assert_eq!(offset, 3);
                assert_eq!(codec::decode(&data).expect("decode"), b"de");
            }
            other => panic!("expected output, got {other:?}"),
        }
        assert_eq!(output.next_offset(), 5);
    }

    #[tokio::test]
    async fn a_lag_is_reported_as_a_gap() {
        let (sender, receiver) = broadcast::channel(2);
        let mut output = stream(receiver, 0);
        for index in 0..5u64 {
            sender.send(chunk("p-1", index, b"x")).expect("chunk");
        }
        match output.next().await {
            Some(EventFrame::Gap {
                skipped, cursor, ..
            }) => {
                assert!(skipped > 0, "lag must report how much was skipped");
                assert_eq!(cursor, 0);
            }
            other => panic!("expected a gap, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_jump_in_offsets_reports_a_gap_then_the_chunk() {
        let (sender, receiver) = broadcast::channel(16);
        let mut output = stream(receiver, 0);
        sender.send(chunk("p-1", 10, b"xy")).expect("chunk");

        match output.next().await {
            Some(EventFrame::Gap { cursor, .. }) => assert_eq!(cursor, 0),
            other => panic!("expected a gap, got {other:?}"),
        }
        match output.next().await {
            Some(EventFrame::Output { offset, data, .. }) => {
                assert_eq!(offset, 10);
                assert_eq!(codec::decode(&data).expect("decode"), b"xy");
            }
            other => panic!("expected the held-back chunk, got {other:?}"),
        }
        assert_eq!(output.next_offset(), 12);
    }

    #[tokio::test]
    async fn events_for_other_ptys_are_ignored() {
        let (sender, receiver) = broadcast::channel(16);
        let mut output = stream(receiver, 0);
        sender.send(chunk("p-2", 0, b"no")).expect("other pty");
        sender.send(chunk("p-1", 0, b"yes")).expect("this pty");
        match output.next().await {
            Some(EventFrame::Output { offset, data, .. }) => {
                assert_eq!(offset, 0);
                assert_eq!(codec::decode(&data).expect("decode"), b"yes");
            }
            other => panic!("expected output, got {other:?}"),
        }
    }
}
