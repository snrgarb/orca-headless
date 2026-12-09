//! The daemon: a unix socket, authentication, and the PTY table.
//!
//! [`run`] prepares the data directory, takes the daemon lock, refuses to start
//! when another daemon is live on the same socket, binds with mode 0600 and
//! serves connections until SIGTERM/SIGINT. Each connection authenticates with
//! `hello` and then drives the methods in [`crate::protocol`]; attached PTYs
//! stream output events on the same socket.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};
use serde::de::DeserializeOwned;
use serde_json::Value;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio::task::JoinHandle;

use crate::frame::{self, Frame};
use crate::protocol::{
    codes, Ack, AttachParams, AttachResult, CreateParams, CreateResult, ErrorBody, EventFrame,
    HelloParams, HelloResult, ListResult, PtyParams, RequestFrame, ResizeParams, ResponseFrame,
    SignalParams, SnapshotResult, WriteParams,
};
use crate::pty::{Pty, PtySpec};
use crate::{
    codec, lock_path, socket_path, token_path, CLIENT_OUT_QUEUE, DEFAULT_SCROLLBACK_BYTES,
    MAX_FRAME_AFTER_AUTH, MAX_FRAME_BEFORE_AUTH, PROTOCOL_VERSION,
};

/// How long a `reap` waits for a killed child before dropping the record.
const REAP_WAIT: Duration = Duration::from_secs(2);

/// How often `reap` re-checks the exit status.
const REAP_POLL: Duration = Duration::from_millis(25);

/// How long the connection writer may take to flush a final frame before it is
/// aborted.
const WRITER_FLUSH_WAIT: Duration = Duration::from_millis(250);

/// How many random bytes the daemon token holds.
const TOKEN_BYTES: usize = 32;

/// Where and how the daemon runs.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    /// Directory holding the socket, token and log.
    pub data_dir: PathBuf,
    /// Socket path; defaults to `orca-ptyd.sock` in `data_dir`.
    pub socket: Option<PathBuf>,
    /// Token path; defaults to `orca-ptyd.token` in `data_dir`.
    pub token_file: Option<PathBuf>,
    /// Default scrollback for PTYs that do not ask for their own.
    pub scrollback_bytes: usize,
}

impl DaemonConfig {
    /// A config for `data_dir` with defaults.
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            socket: None,
            token_file: None,
            scrollback_bytes: DEFAULT_SCROLLBACK_BYTES,
        }
    }

    /// The socket this config binds.
    pub fn socket_path(&self) -> PathBuf {
        self.socket
            .clone()
            .unwrap_or_else(|| socket_path(&self.data_dir))
    }

    /// The token file this config reads.
    pub fn token_path(&self) -> PathBuf {
        self.token_file
            .clone()
            .unwrap_or_else(|| token_path(&self.data_dir))
    }
}

/// The PTYs a daemon owns, in creation order.
#[derive(Default)]
struct PtyTable {
    entries: Vec<(String, Arc<Pty>)>,
}

impl PtyTable {
    fn insert(&mut self, pty: Arc<Pty>) {
        self.entries.push((pty.id().to_string(), pty));
    }

    fn get(&self, id: &str) -> Option<Arc<Pty>> {
        self.entries
            .iter()
            .find(|(name, _)| name == id)
            .map(|(_, pty)| Arc::clone(pty))
    }

    fn remove(&mut self, id: &str) -> Option<Arc<Pty>> {
        let index = self.entries.iter().position(|(name, _)| name == id)?;
        Some(self.entries.remove(index).1)
    }

    fn list(&self) -> Vec<Arc<Pty>> {
        self.entries
            .iter()
            .map(|(_, pty)| Arc::clone(pty))
            .collect()
    }

    fn next_id(&self) -> String {
        loop {
            let mut bytes = [0u8; 6];
            if getrandom::fill(&mut bytes).is_err() {
                // Fall back to a counter-based id; uniqueness still checked.
                let id = format!("p-{:08x}", self.entries.len() + 1);
                if self.get(&id).is_none() {
                    return id;
                }
                continue;
            }
            let id = format!("p-{}", hex(&bytes));
            if self.get(&id).is_none() {
                return id;
            }
        }
    }
}

/// The shared daemon state.
struct Daemon {
    ptys: Mutex<PtyTable>,
    token: String,
    scrollback_bytes: usize,
    /// Woken by the `shutdown` request (the runtime's daemon restart).
    shutdown: tokio::sync::Notify,
}

impl Daemon {
    fn table(&self) -> MutexGuard<'_, PtyTable> {
        self.ptys
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn pty(&self, params: &Value) -> Result<Arc<Pty>, ErrorBody> {
        let params: PtyParams = serde_json::from_value(params.clone()).map_err(bad_request)?;
        self.pty_by_id(&params.pty_id)
    }

    fn pty_by_id(&self, pty_id: &str) -> Result<Arc<Pty>, ErrorBody> {
        self.table()
            .get(pty_id)
            .ok_or_else(|| ErrorBody::new(codes::NOT_FOUND, format!("no PTY {pty_id}")))
    }
}

/// Run the daemon until SIGTERM/SIGINT.
pub async fn run(config: DaemonConfig) -> Result<()> {
    prepare_data_dir(&config.data_dir)?;
    // The lock comes first: only its holder may create the token or replace a
    // stale socket, so two daemons racing on one data directory cannot both
    // remove the socket and bind, orphaning one of them.
    let _lock = acquire_lock(&config.data_dir)?;
    let socket = config.socket_path();
    let token = load_or_create_token(&config.token_path())?;

    if socket.exists() {
        if socket_is_live(&socket).await {
            bail!(
                "another orca-ptyd is already listening on {}",
                socket.display()
            );
        }
        fs::remove_file(&socket)
            .with_context(|| format!("remove stale socket {}", socket.display()))?;
    }

    let listener =
        UnixListener::bind(&socket).with_context(|| format!("bind {}", socket.display()))?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("restrict {}", socket.display()))?;

    let daemon = Arc::new(Daemon {
        ptys: Mutex::new(PtyTable::default()),
        token,
        scrollback_bytes: config
            .scrollback_bytes
            .clamp(1, crate::MAX_SCROLLBACK_BYTES),
        shutdown: tokio::sync::Notify::new(),
    });

    tracing::info!(socket = %socket.display(), pid = std::process::id(), "orca-ptyd listening");

    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("listen for SIGTERM")?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .context("listen for SIGINT")?;

    loop {
        tokio::select! {
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
            // `shutdown` is the runtime's `terminalDaemon.restartSevered`: it
            // ends every PTY, exactly like SIGTERM, but without needing the
            // daemon's pid or a signal.
            _ = daemon.shutdown.notified() => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let daemon = Arc::clone(&daemon);
                        tokio::spawn(async move { serve_connection(daemon, stream).await });
                    }
                    Err(error) => tracing::warn!(%error, "accept failed"),
                }
            }
        }
    }

    shutdown(&daemon).await;
    let _ = fs::remove_file(&socket);
    tracing::info!("orca-ptyd stopped");
    Ok(())
}

/// Run one client connection until it closes.
async fn serve_connection(daemon: Arc<Daemon>, stream: UnixStream) {
    let (read_half, write_half) = stream.into_split();
    let (out, out_rx) = mpsc::channel::<String>(CLIENT_OUT_QUEUE);
    let mut writer = tokio::spawn(write_frames(write_half, out_rx));

    let mut connection = Connection {
        authed: false,
        subscriptions: HashMap::new(),
        out,
    };
    let mut reader = BufReader::new(read_half);
    loop {
        // Before `hello` a client has nothing big to say, so the cap is small;
        // after it, `write` frames carry base64 PTY input and need room.
        let limit = if connection.authed {
            MAX_FRAME_AFTER_AUTH
        } else {
            MAX_FRAME_BEFORE_AUTH
        };
        let line = match frame::read_frame(&mut reader, limit).await {
            Ok(Frame::Line(line)) => line,
            Ok(Frame::Eof) => break,
            Ok(Frame::Oversized) => {
                tracing::warn!(
                    limit,
                    "closing a connection that sent a frame over the size cap"
                );
                let error = ErrorBody::new(
                    codes::BAD_REQUEST,
                    format!("frame exceeds the {limit}-byte limit"),
                );
                reply(&connection.out, ResponseFrame::err(0, error));
                break;
            }
            Err(error) => {
                tracing::debug!(%error, "connection read failed");
                break;
            }
        };
        let text = String::from_utf8_lossy(&line);
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<RequestFrame>(text) {
            Ok(request) => {
                let id = request.id;
                match dispatch(&daemon, &mut connection, &request).await {
                    Ok(result) => ResponseFrame::ok(id, result),
                    Err(error) => ResponseFrame::err(id, error),
                }
            }
            Err(error) => ResponseFrame::err(
                0,
                ErrorBody::new(codes::BAD_REQUEST, format!("invalid request: {error}")),
            ),
        };
        if !reply(&connection.out, response) {
            tracing::warn!("client is not reading its replies; closing");
            break;
        }
    }

    // Stop the subscriptions and close the queue, then give the writer a moment
    // to flush what is queued (an oversized frame's `bad_request`, say).
    for (_, subscription) in connection.subscriptions.drain() {
        subscription.abort();
    }
    drop(connection);
    if tokio::time::timeout(WRITER_FLUSH_WAIT, &mut writer)
        .await
        .is_err()
    {
        writer.abort();
    }
}

/// Queue a response frame. Returns false when the queue is full (a client that
/// does not read) or the writer is gone.
fn reply(out: &mpsc::Sender<String>, response: ResponseFrame) -> bool {
    match serde_json::to_string(&response) {
        Ok(line) => match out.try_send(line) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => false,
            Err(TrySendError::Closed(_)) => false,
        },
        Err(error) => {
            tracing::error!(%error, "could not serialise response");
            true
        }
    }
}

/// Write queued frames until the queue closes.
async fn write_frames(
    write_half: tokio::net::unix::OwnedWriteHalf,
    mut out_rx: mpsc::Receiver<String>,
) {
    let mut writer = tokio::io::BufWriter::new(write_half);
    while let Some(line) = out_rx.recv().await {
        if writer.write_all(line.as_bytes()).await.is_err()
            || writer.write_all(b"\n").await.is_err()
            || writer.flush().await.is_err()
        {
            break;
        }
    }
}

/// Per-connection state.
struct Connection {
    authed: bool,
    subscriptions: HashMap<String, JoinHandle<()>>,
    out: mpsc::Sender<String>,
}

async fn dispatch(
    daemon: &Arc<Daemon>,
    connection: &mut Connection,
    request: &RequestFrame,
) -> Result<Value, ErrorBody> {
    let params = request.params.clone();
    if request.method == "hello" {
        let hello: HelloParams = decode(params)?;
        if hello.version != PROTOCOL_VERSION {
            return Err(ErrorBody::new(
                codes::VERSION_MISMATCH,
                format!("daemon speaks protocol {PROTOCOL_VERSION}"),
            ));
        }
        if !token_matches(&hello.token, &daemon.token) {
            return Err(ErrorBody::new(codes::UNAUTHORIZED, "invalid token"));
        }
        connection.authed = true;
        let result = HelloResult {
            version: PROTOCOL_VERSION,
            pid: std::process::id(),
        };
        return to_value(result);
    }
    if !connection.authed {
        return Err(ErrorBody::new(codes::UNAUTHORIZED, "send hello first"));
    }

    match request.method.as_str() {
        "create" => {
            let params: CreateParams = decode(params)?;
            create(daemon, params)
        }
        "list" => {
            let ptys = daemon.table().list();
            to_value(ListResult {
                ptys: ptys.iter().map(|pty| pty.info()).collect(),
            })
        }
        "snapshot" => {
            let pty = daemon.pty(&params)?;
            let (bytes, cursor) = pty.snapshot();
            to_value(SnapshotResult {
                pty_id: pty.id().to_string(),
                data: codec::encode(&bytes),
                cursor,
                exited: pty.has_exited(),
                exit_status: pty.exit_status(),
            })
        }
        "attach" => {
            let params: AttachParams = decode(params)?;
            attach(daemon, connection, &params.pty_id)
        }
        "detach" => {
            let params: AttachParams = decode(params)?;
            if let Some(subscription) = connection.subscriptions.remove(&params.pty_id) {
                subscription.abort();
            }
            to_value(Ack { ok: true })
        }
        "write" => {
            let params: WriteParams = decode(params)?;
            let pty = daemon.pty_by_id(&params.pty_id)?;
            if pty.has_exited() {
                return Err(ErrorBody::new(
                    codes::PTY_EXITED,
                    format!("PTY {} has exited", params.pty_id),
                ));
            }
            let data = codec::decode(&params.data)
                .map_err(|error| ErrorBody::new(codes::BAD_REQUEST, error.to_string()))?;
            // The master is non-blocking but may still wait briefly for room;
            // keep that wait off the tokio workers.
            let pty = Arc::clone(&pty);
            tokio::task::spawn_blocking(move || pty.write(&data))
                .await
                .map_err(|error| {
                    ErrorBody::new(codes::INTERNAL, format!("PTY write task failed: {error}"))
                })?
                .map_err(|error| ErrorBody::new(codes::INTERNAL, error.to_string()))?;
            to_value(Ack { ok: true })
        }
        "resize" => {
            let params: ResizeParams = decode(params)?;
            let pty = daemon.pty_by_id(&params.pty_id)?;
            pty.resize(params.cols, params.rows).map_err(|error| {
                ErrorBody::new(codes::BAD_REQUEST, format!("resize failed: {error}"))
            })?;
            to_value(Ack { ok: true })
        }
        "signal" => {
            let params: SignalParams = decode(params)?;
            let pty = daemon.pty_by_id(&params.pty_id)?;
            pty.signal(Some(params.signal))
                .map_err(|error| ErrorBody::new(codes::BAD_REQUEST, error.to_string()))?;
            to_value(Ack { ok: true })
        }
        "kill" => {
            let pty = daemon.pty(&params)?;
            if pty.has_exited() {
                // Killing an already-exited PTY is an idempotent no-op; its
                // scrollback stays available until `reap`.
                return to_value(Ack { ok: true });
            }
            pty.signal(None).map_err(|error| {
                ErrorBody::new(codes::BAD_REQUEST, format!("kill failed: {error}"))
            })?;
            to_value(Ack { ok: true })
        }
        "reap" => reap(daemon, &params).await,
        "shutdown" => {
            // The reply goes out on this connection; the accept loop then ends
            // every PTY and removes the socket, so the next runtime client
            // spawns a fresh daemon.
            daemon.shutdown.notify_one();
            to_value(Ack { ok: true })
        }
        other => Err(ErrorBody::new(
            codes::METHOD_NOT_FOUND,
            format!("unknown method {other}"),
        )),
    }
}

fn create(daemon: &Daemon, params: CreateParams) -> Result<Value, ErrorBody> {
    let cols = if params.cols == 0 { 80 } else { params.cols };
    let rows = if params.rows == 0 { 24 } else { params.rows };
    let scrollback_bytes = params
        .scrollback_bytes
        .unwrap_or(daemon.scrollback_bytes)
        .clamp(1, crate::MAX_SCROLLBACK_BYTES);
    let spec = PtySpec {
        argv: params.argv,
        cwd: params.cwd.map(PathBuf::from),
        env: params.env,
        env_clear: params.env_clear,
        cols,
        rows,
        scrollback_bytes,
    };
    let mut table = daemon.table();
    let id = table.next_id();
    let pty = Pty::spawn(id.clone(), spec).map_err(|error| {
        ErrorBody::new(codes::BAD_REQUEST, format!("could not start PTY: {error}"))
    })?;
    let result = CreateResult {
        pty_id: id,
        pid: pty.pid(),
    };
    table.insert(pty);
    to_value(result)
}

fn attach(
    daemon: &Arc<Daemon>,
    connection: &mut Connection,
    pty_id: &str,
) -> Result<Value, ErrorBody> {
    let pty = daemon
        .table()
        .get(pty_id)
        .ok_or_else(|| ErrorBody::new(codes::NOT_FOUND, format!("no PTY {pty_id}")))?;
    // Subscribe before snapshotting so no output can fall between the two.
    let receiver = pty.subscribe();
    let (bytes, cursor) = pty.snapshot();
    let (cols, rows) = pty.geometry();
    let result = AttachResult {
        pty_id: pty.id().to_string(),
        snapshot: codec::encode(&bytes),
        cursor,
        cols,
        rows,
        exited: pty.has_exited(),
        exit_status: pty.exit_status(),
    };

    let out = connection.out.clone();
    let subscribed_id = pty.id().to_string();
    let task = tokio::spawn(async move {
        let mut receiver = receiver;
        // Byte offset the consumer has been sent up to, for `gap` markers.
        let mut delivered = cursor;
        loop {
            let event = match receiver.recv().await {
                Ok(event) => event,
                Err(RecvError::Lagged(skipped)) => {
                    tracing::debug!(pty = %subscribed_id, skipped, "output events lagged");
                    let gap = EventFrame::Gap {
                        pty_id: subscribed_id.clone(),
                        skipped,
                        cursor: delivered,
                    };
                    if !forward(&out, &gap, &subscribed_id) {
                        break;
                    }
                    continue;
                }
                Err(RecvError::Closed) => break,
            };
            let belongs = match &event {
                EventFrame::Output { pty_id, .. }
                | EventFrame::Exit { pty_id, .. }
                | EventFrame::Gap { pty_id, .. } => *pty_id == subscribed_id,
            };
            if !belongs {
                continue;
            }
            if let EventFrame::Output { offset, data, .. } = &event {
                delivered = offset.saturating_add(codec::decoded_len(data) as u64);
            }
            let line = match serde_json::to_string(&event) {
                Ok(line) => line,
                Err(error) => {
                    tracing::error!(%error, "could not serialise output event");
                    break;
                }
            };
            match out.try_send(line) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    // The client is too slow to keep up. Drop this subscription
                    // rather than buffer without bound; once the queue drains,
                    // tell the client where continuity broke so it can
                    // re-attach and take a fresh snapshot. The cursor is the
                    // start of the frame that was dropped, which is also the end
                    // of everything this connection was actually handed —
                    // `delivered` has already moved past it.
                    tracing::warn!(
                        pty = %subscribed_id,
                        "client output queue full; dropping the subscription"
                    );
                    let cursor = gap_cursor(&event, delivered);
                    let gap = EventFrame::Gap {
                        pty_id: subscribed_id.clone(),
                        skipped: 0,
                        cursor,
                    };
                    if let Ok(line) = serde_json::to_string(&gap) {
                        let _ = out.send(line).await;
                    }
                    break;
                }
                Err(TrySendError::Closed(_)) => break,
            }
        }
    });
    if let Some(previous) = connection.subscriptions.insert(pty.id().to_string(), task) {
        previous.abort();
    }
    to_value(result)
}

/// The cursor to report when a frame could not be queued: the start of the
/// dropped frame, which is also the end of everything the client was actually
/// sent. Non-output frames do not advance the cursor.
fn gap_cursor(event: &EventFrame, delivered: u64) -> u64 {
    match event {
        EventFrame::Output { offset, .. } => *offset,
        _ => delivered,
    }
}

/// Send one event frame, reporting whether the queue accepted it.
fn forward(out: &mpsc::Sender<String>, event: &EventFrame, pty_id: &str) -> bool {
    let line = match serde_json::to_string(event) {
        Ok(line) => line,
        Err(error) => {
            tracing::error!(%error, pty = %pty_id, "could not serialise output event");
            return false;
        }
    };
    match out.try_send(line) {
        Ok(()) => true,
        Err(TrySendError::Full(_)) => {
            tracing::warn!(pty = %pty_id, "client output queue full; dropping the subscription");
            false
        }
        Err(TrySendError::Closed(_)) => false,
    }
}

async fn reap(daemon: &Arc<Daemon>, params: &Value) -> Result<Value, ErrorBody> {
    let pty = daemon.pty(params)?;
    if !pty.has_exited() {
        let _ = pty.signal(None);
        let mut waited = Duration::ZERO;
        while !pty.has_exited() && waited < REAP_WAIT {
            tokio::time::sleep(REAP_POLL).await;
            waited += REAP_POLL;
        }
    }
    daemon.table().remove(pty.id());
    to_value(Ack { ok: true })
}

async fn shutdown(daemon: &Daemon) {
    let ptys = daemon.table().list();
    for pty in &ptys {
        let _ = pty.signal(None);
    }
    let mut waited = Duration::ZERO;
    while waited < REAP_WAIT {
        if ptys.iter().all(|pty| pty.has_exited()) {
            break;
        }
        tokio::time::sleep(REAP_POLL).await;
        waited += REAP_POLL;
    }
    daemon.table().entries.clear();
}

/// Create the data directory with mode 0700.
fn prepare_data_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("restrict {}", dir.display()))
}

/// Take the daemon's exclusive lock on `<data_dir>/orca-ptyd.lock`.
///
/// The lock is held for the daemon's lifetime. A second daemon on the same data
/// directory fails here with a clear "already running" error before it can
/// touch the token file or replace the socket.
fn acquire_lock(dir: &Path) -> Result<Flock<File>> {
    let path = lock_path(dir);
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("open lock file {}", path.display()))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("restrict {}", path.display()))?;
    match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(lock) => Ok(lock),
        Err((_file, Errno::EWOULDBLOCK)) => bail!(
            "another orca-ptyd is already running for {} (lock {})",
            dir.display(),
            path.display()
        ),
        Err((_file, error)) => Err(error).with_context(|| format!("lock {}", path.display())),
    }
}

/// Load the token, creating or repairing it with mode 0600.
///
/// Only the daemon holding the data-directory lock calls this, so a short or
/// empty file is a leftover from a crash during creation rather than another
/// process's token: it is regenerated instead of being rejected forever. Writes
/// go to a temporary file that is renamed into place, so a crash can never leave
/// a partially written token behind again.
fn load_or_create_token(path: &Path) -> Result<String> {
    match fs::read_to_string(path) {
        Ok(text) => {
            let token = text.trim().to_string();
            if token.len() >= 32 {
                return Ok(token);
            }
            tracing::warn!(
                token_bytes = token.len(),
                "orca-ptyd token file is too short; regenerating it"
            );
            write_token(path)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => write_token(path),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

/// Write a fresh token through a temporary file and rename it into place.
fn write_token(path: &Path) -> Result<String> {
    let mut bytes = [0u8; TOKEN_BYTES];
    getrandom::fill(&mut bytes).context("gather entropy for the daemon token")?;
    let token = hex(&bytes);
    let temporary = path.with_extension("tmp");
    let _ = fs::remove_file(&temporary);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .with_context(|| format!("create {}", temporary.display()))?;
    file.write_all(token.as_bytes())
        .with_context(|| format!("write {}", temporary.display()))?;
    file.sync_all()
        .with_context(|| format!("flush {}", temporary.display()))?;
    drop(file);
    fs::rename(&temporary, path)
        .with_context(|| format!("rename {} to {}", temporary.display(), path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("restrict {}", path.display()))?;
    Ok(token)
}

/// Whether something is listening on `socket` right now.
async fn socket_is_live(socket: &Path) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_millis(500), UnixStream::connect(socket)).await,
        Ok(Ok(_))
    )
}

fn decode<T: DeserializeOwned>(params: Value) -> Result<T, ErrorBody> {
    serde_json::from_value(params).map_err(bad_request)
}

fn bad_request(error: serde_json::Error) -> ErrorBody {
    ErrorBody::new(codes::BAD_REQUEST, error.to_string())
}

fn to_value<T: serde::Serialize>(value: T) -> Result<Value, ErrorBody> {
    serde_json::to_value(value)
        .map_err(|error| ErrorBody::new(codes::INTERNAL, format!("serialise result: {error}")))
}

fn token_matches(given: &str, expected: &str) -> bool {
    given.as_bytes().ct_eq(expected.as_bytes()).into()
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{gap_cursor, load_or_create_token, token_matches};
    use crate::protocol::EventFrame;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_token_is_private_and_stable() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("token");
        let first = load_or_create_token(&path).expect("create token");
        let second = load_or_create_token(&path).expect("reload token");
        assert_eq!(first, second);
        assert_eq!(first.len(), 64);
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn token_comparison_rejects_near_misses() {
        assert!(token_matches("abc", "abc"));
        assert!(!token_matches("abd", "abc"));
        assert!(!token_matches("abc", "abcd"));
        assert!(!token_matches("", "abc"));
    }

    #[test]
    fn a_short_token_is_regenerated_and_persisted() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("token");
        // A crash between creating the file and writing the token used to
        // leave this behind and be rejected forever.
        std::fs::write(&path, "abc").expect("short token");
        let token = load_or_create_token(&path).expect("regenerate token");
        assert_eq!(token.len(), 64);
        assert_ne!(token, "abc");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read token"),
            token,
            "the repaired token must be the one that was returned"
        );
        assert_eq!(load_or_create_token(&path).expect("reload"), token);
    }

    #[test]
    fn a_dropped_output_frame_reports_its_own_offset() {
        let output = EventFrame::Output {
            pty_id: "pty-1".to_string(),
            offset: 120,
            data: String::new(),
        };
        // `delivered` moved past the frame already; the gap must point at the
        // start of the frame that was dropped, not at its end.
        assert_eq!(gap_cursor(&output, 140), 120);

        let exit = EventFrame::Exit {
            pty_id: "pty-1".to_string(),
            status: crate::protocol::ExitStatus {
                code: Some(0),
                signal: None,
                success: true,
            },
        };
        assert_eq!(gap_cursor(&exit, 140), 140);
    }
}
