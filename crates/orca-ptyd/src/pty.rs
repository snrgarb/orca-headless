//! One PTY: the child process, its master side, scrollback and exit status.
//!
//! A PTY is created with `openpty`, the child is placed in its own session with
//! the slave as its controlling terminal, and two daemon threads own the rest:
//! a reader that appends output to the scrollback ring and broadcasts it, and a
//! reaper that waits for the child and publishes its exit status.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use nix::fcntl::{fcntl, FcntlArg, FdFlag, OFlag};
use nix::pty::{openpty, Winsize};
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;

use crate::codec;
use crate::protocol::{EventFrame, ExitStatus, PtyInfo};
use crate::ring::RingBuffer;
use crate::{DEFAULT_SCROLLBACK_BYTES, MAX_SCROLLBACK_BYTES};

/// The read buffer the daemon uses per PTY.
const READ_CHUNK: usize = 8192;

/// How long a PTY write waits for the child to consume input before the call
/// fails with an error instead of parking a thread forever.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Every fd from 3 up to this bound is marked close-on-exec in the forked
/// child before `exec`, so no daemon fd (PTY masters included) leaks into a
/// session.
const CLOEXEC_FDS_UP_TO: RawFd = 1024;

/// How a PTY should be created.
#[derive(Debug, Clone)]
pub struct PtySpec {
    /// Program and arguments; `argv[0]` is resolved through `PATH`.
    pub argv: Vec<String>,
    /// Working directory, or the daemon's when absent.
    pub cwd: Option<PathBuf>,
    /// Extra environment variables overlaid on the daemon's environment.
    pub env: BTreeMap<String, String>,
    /// Start from an empty environment instead of inheriting the daemon's.
    pub env_clear: bool,
    /// Initial terminal width.
    pub cols: u16,
    /// Initial terminal height.
    pub rows: u16,
    /// Scrollback capacity in bytes.
    pub scrollback_bytes: usize,
}

impl PtySpec {
    /// A spec for `argv` with default geometry (80x24) and scrollback.
    pub fn new(argv: Vec<String>) -> Self {
        Self {
            argv,
            cwd: None,
            env: BTreeMap::new(),
            env_clear: false,
            cols: 80,
            rows: 24,
            scrollback_bytes: DEFAULT_SCROLLBACK_BYTES,
        }
    }
}

/// State shared with the reader and reaper threads.
struct Shared {
    ring: Mutex<RingBuffer>,
    written: AtomicU64,
    status: Mutex<Option<ExitStatus>>,
    geometry: Mutex<(u16, u16)>,
    output: tokio::sync::broadcast::Sender<EventFrame>,
}

/// A live-or-exited PTY.
pub struct Pty {
    id: String,
    pid: u32,
    master: Mutex<File>,
    winsize_fd: OwnedFd,
    shared: Arc<Shared>,
}

impl Pty {
    /// Spawn `spec` as PTY `id`.
    pub fn spawn(id: String, spec: PtySpec) -> Result<Arc<Self>> {
        let (cols, rows) = (spec.cols.max(1), spec.rows.max(1));
        let capacity = spec.scrollback_bytes.clamp(1, MAX_SCROLLBACK_BYTES);
        if spec.argv.is_empty() {
            bail!("a PTY needs at least one argv element");
        }
        let winsize = Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let pair = openpty(Some(&winsize), None).context("openpty")?;
        let master = pair.master;
        let slave = pair.slave;
        // `openpty` does not set close-on-exec, so mark both ends now: without
        // this the master and the slave leak into the child (and into every
        // later child, which also delays the EIO/hangup of old PTYs). The
        // master is non-blocking so neither the reader nor a writer can park a
        // daemon thread on a stalled terminal.
        set_cloexec(&master).context("mark PTY master close-on-exec")?;
        set_cloexec(&slave).context("mark PTY slave close-on-exec")?;
        set_nonblocking(&master).context("set PTY master non-blocking")?;
        let winsize_fd = master.try_clone().context("duplicate PTY master")?;
        let reader_fd = master.try_clone().context("duplicate PTY master")?;
        let writer_fd = master.try_clone().context("duplicate PTY master")?;
        for fd in [&winsize_fd, &reader_fd, &writer_fd] {
            set_cloexec(fd).context("mark PTY master duplicate close-on-exec")?;
        }
        // The duplicates share this file description, so the original handle
        // can go; nothing else keeps the master open in the parent.
        drop(master);

        let mut command = Command::new(&spec.argv[0]);
        command.args(&spec.argv[1..]);
        if spec.env_clear {
            command.env_clear();
        }
        command.envs(&spec.env);
        if let Some(cwd) = spec.cwd.as_deref() {
            command.current_dir(cwd);
        }
        let stdin = slave.try_clone().context("slave stdin")?;
        set_cloexec(&stdin).context("mark slave stdin close-on-exec")?;
        let stdout = slave.try_clone().context("slave stdout")?;
        set_cloexec(&stdout).context("mark slave stdout close-on-exec")?;
        command.stdin(Stdio::from(stdin));
        command.stdout(Stdio::from(stdout));
        // `slave` itself becomes stderr; std closes all three parent copies
        // once the child has been spawned.
        command.stderr(Stdio::from(slave));
        // A new session plus the slave as controlling terminal is what makes
        // the child a real terminal job (`isatty`, job control, `stty`).
        unsafe {
            command.pre_exec(|| {
                let _ = nix::unistd::setsid();
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                // Belt and braces: the CLOEXEC flags above already cover our
                // fds, but mark anything else above stderr too so no future
                // handle leaks into a session. Only async-signal-safe calls.
                mark_inherited_fds_cloexec();
                Ok(())
            });
        }
        let child = command
            .spawn()
            .with_context(|| format!("spawn {:?}", spec.argv[0]))?;
        let pid = child.id();

        let (output, _) = tokio::sync::broadcast::channel(1024);
        let shared = Arc::new(Shared {
            ring: Mutex::new(RingBuffer::new(capacity)),
            written: AtomicU64::new(0),
            status: Mutex::new(None),
            geometry: Mutex::new((cols, rows)),
            output,
        });

        spawn_reader(reader_fd, id.clone(), Arc::clone(&shared));
        spawn_reaper(child, id.clone(), Arc::clone(&shared));

        Ok(Arc::new(Self {
            id,
            pid,
            master: Mutex::new(File::from(writer_fd)),
            winsize_fd,
            shared,
        }))
    }

    /// The stable PTY id.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The child process id.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Whether the child has exited.
    pub fn has_exited(&self) -> bool {
        lock(&self.shared.status).is_some()
    }

    /// The exit status once the child has been reaped.
    pub fn exit_status(&self) -> Option<ExitStatus> {
        *lock(&self.shared.status)
    }

    /// Write bytes to the PTY as if typed.
    ///
    /// The master is non-blocking: when the child stops consuming input the
    /// write waits for writability up to [`WRITE_TIMEOUT`] and then fails,
    /// instead of blocking a daemon thread forever. Callers on the async side
    /// run this on the blocking pool.
    pub fn write(&self, data: &[u8]) -> Result<()> {
        if self.has_exited() {
            bail!("PTY {} has exited", self.id);
        }
        // One deadline per call, taken before the lock: a write that has to
        // wait behind other writers must not get a fresh five seconds for each
        // one of them in turn.
        let deadline = Instant::now() + WRITE_TIMEOUT;
        let mut master = lock(&self.master);
        let mut remaining = data;
        while !remaining.is_empty() {
            match master.write(remaining) {
                Ok(0) => bail!("PTY {} closed for writing", self.id),
                Ok(written) => remaining = &remaining[written..],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() || !wait_writable(master.as_raw_fd(), left) {
                        bail!(
                            "PTY {} did not accept input within {WRITE_TIMEOUT:?}",
                            self.id
                        );
                    }
                }
                Err(error) => return Err(error).context("write to PTY"),
            }
        }
        Ok(())
    }

    /// Set the PTY window size.
    pub fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        if cols == 0 || rows == 0 {
            bail!("a PTY needs non-zero cols and rows");
        }
        let winsize = Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe {
            libc::ioctl(
                self.winsize_fd.as_raw_fd(),
                libc::TIOCSWINSZ,
                &winsize as *const Winsize,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error()).context("set PTY window size");
        }
        *lock(&self.shared.geometry) = (cols, rows);
        Ok(())
    }

    /// Send `signal` to the child (SIGKILL when `None`).
    pub fn signal(&self, signal: Option<i32>) -> Result<()> {
        let signal = match signal {
            Some(number) => {
                Signal::try_from(number).with_context(|| format!("unsupported signal {number}"))?
            }
            None => Signal::SIGKILL,
        };
        match kill(Pid::from_raw(self.pid as i32), signal) {
            Ok(()) => Ok(()),
            Err(nix::errno::Errno::ESRCH) => bail!("PTY {} has exited", self.id),
            Err(error) => Err(error).context("signal PTY child"),
        }
    }

    /// The scrollback buffered now and the PTY's total byte count.
    pub fn snapshot(&self) -> (Vec<u8>, u64) {
        // `written` is only advanced while the ring lock is held, so the cursor
        // and the bytes are consistent: every chunk below the cursor is in the
        // snapshot and every chunk at or above it is not.
        let ring = lock(&self.shared.ring);
        let bytes = ring.snapshot();
        let cursor = self.shared.written.load(Ordering::SeqCst);
        (bytes, cursor)
    }

    /// Total bytes the PTY has produced so far.
    pub fn cursor(&self) -> u64 {
        self.shared.written.load(Ordering::SeqCst)
    }

    /// Subscribe to output and exit events for this PTY.
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<EventFrame> {
        self.shared.output.subscribe()
    }

    /// Describe the PTY for `list`.
    pub fn info(&self) -> PtyInfo {
        let (cols, rows) = *lock(&self.shared.geometry);
        PtyInfo {
            pty_id: self.id.clone(),
            pid: self.pid,
            cols,
            rows,
            exited: self.has_exited(),
            exit_status: self.exit_status(),
        }
    }

    /// The current terminal geometry.
    pub fn geometry(&self) -> (u16, u16) {
        *lock(&self.shared.geometry)
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        // A PTY the runtime forgot about must not leak a child process. Only
        // signal while the child is unreaped, so a recycled pid is never hit.
        if !self.has_exited() {
            let _ = kill(Pid::from_raw(self.pid as i32), Signal::SIGKILL);
        }
    }
}

/// Lock a mutex, recovering the data if a previous holder panicked.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Mark `fd` close-on-exec so it is not inherited by a session.
fn set_cloexec(fd: impl AsFd) -> Result<()> {
    let raw = fd.as_fd();
    let flags = fcntl(raw, FcntlArg::F_GETFD).context("read descriptor flags")?;
    let flags = FdFlag::from_bits_truncate(flags) | FdFlag::FD_CLOEXEC;
    fcntl(raw, FcntlArg::F_SETFD(flags)).context("set close-on-exec")?;
    Ok(())
}

/// Put the master in non-blocking mode.
fn set_nonblocking(fd: impl AsFd) -> Result<()> {
    let raw = fd.as_fd();
    let flags = fcntl(raw, FcntlArg::F_GETFL).context("read status flags")?;
    let flags = OFlag::from_bits_truncate(flags) | OFlag::O_NONBLOCK;
    fcntl(raw, FcntlArg::F_SETFL(flags)).context("set non-blocking mode")?;
    Ok(())
}

/// Mark every fd above stderr close-on-exec in the forked child.
///
/// Runs between `fork` and `exec`, so it only uses async-signal-safe `fcntl(2)`
/// calls over a fixed range: no allocation and no locks. The fds are marked
/// rather than closed so the descriptor std uses to report an `exec` failure
/// keeps working; everything is gone by the time the program runs either way.
fn mark_inherited_fds_cloexec() {
    let mut fd: RawFd = libc::STDERR_FILENO + 1;
    while fd < CLOEXEC_FDS_UP_TO {
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        fd += 1;
    }
}

/// Wait until `fd` is readable or hung up. Returns false when `poll` fails.
fn wait_readable(fd: RawFd) -> bool {
    let mut poll_fd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let ready = unsafe { libc::poll(&mut poll_fd, 1, -1) };
        if ready > 0 {
            return true;
        }
        if ready == 0 {
            return false;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return false;
        }
    }
}

/// Wait until `fd` accepts a write, for at most `limit`. Returns false when
/// the time ran out or `poll` failed.
fn wait_writable(fd: RawFd, limit: Duration) -> bool {
    let millis = limit.as_millis().clamp(1, i32::MAX as u128) as i32;
    let mut poll_fd = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    loop {
        let ready = unsafe { libc::poll(&mut poll_fd, 1, millis) };
        if ready > 0 {
            return true;
        }
        if ready == 0 {
            return false;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return false;
        }
    }
}

fn spawn_reader(fd: OwnedFd, pty_id: String, shared: Arc<Shared>) {
    let mut file = File::from(fd);
    let raw = file.as_raw_fd();
    let spawned = thread::Builder::new()
        .name(format!("ptyd-reader-{pty_id}"))
        .spawn(move || {
            let mut buffer = [0u8; READ_CHUNK];
            loop {
                match file.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => {
                        let chunk = &buffer[..count];
                        let offset = {
                            let mut ring = lock(&shared.ring);
                            let offset = shared.written.fetch_add(count as u64, Ordering::SeqCst);
                            ring.push(chunk);
                            offset
                        };
                        let _ = shared.output.send(EventFrame::Output {
                            pty_id: pty_id.clone(),
                            offset,
                            data: codec::encode(chunk),
                        });
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        if !wait_readable(raw) {
                            break;
                        }
                    }
                    Err(error) if error.raw_os_error() == Some(libc::EIO) => break,
                    Err(error) => {
                        tracing::debug!(pty = %pty_id, %error, "PTY read failed");
                        break;
                    }
                }
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "could not start PTY reader thread");
    }
}

fn spawn_reaper(mut child: Child, pty_id: String, shared: Arc<Shared>) {
    let spawned = thread::Builder::new()
        .name(format!("ptyd-reaper-{pty_id}"))
        .spawn(move || match child.wait() {
            Ok(status) => {
                let exit = exit_status_from(&status);
                *lock(&shared.status) = Some(exit);
                let _ = shared.output.send(EventFrame::Exit {
                    pty_id,
                    status: exit,
                });
            }
            Err(error) => tracing::warn!(pty = %pty_id, %error, "could not reap PTY child"),
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "could not start PTY reaper thread");
    }
}

fn exit_status_from(status: &std::process::ExitStatus) -> ExitStatus {
    use std::os::unix::process::ExitStatusExt;
    ExitStatus {
        code: status.code(),
        signal: status.signal(),
        success: status.success(),
    }
}

#[cfg(test)]
mod tests {
    use super::{lock, Pty, PtySpec, WRITE_TIMEOUT};
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant};

    fn shell(script: &str) -> PtySpec {
        let mut spec = PtySpec::new(vec!["sh".to_string(), "-c".to_string(), script.to_string()]);
        let mut env = BTreeMap::new();
        env.insert("TERM".to_string(), "dumb".to_string());
        spec.env = env;
        spec
    }

    #[test]
    fn captures_output_and_exit_status() {
        let pty = Pty::spawn("p-test".into(), shell("printf 'hello'; exit 3")).expect("spawn");
        for _ in 0..200 {
            if pty.has_exited() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(pty.has_exited());
        let (bytes, cursor) = pty.snapshot();
        assert_eq!(cursor, bytes.len() as u64);
        assert!(String::from_utf8_lossy(&bytes).contains("hello"));
        let status = pty.exit_status().expect("exit status");
        assert_eq!(status.code, Some(3));
        assert!(!status.success);
    }

    #[test]
    fn a_killed_child_reports_the_signal() {
        let pty = Pty::spawn("p-kill".into(), shell("sleep 30")).expect("spawn");
        std::thread::sleep(std::time::Duration::from_millis(100));
        pty.signal(None).expect("kill");
        for _ in 0..200 {
            if pty.has_exited() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let status = pty.exit_status().expect("exit status");
        assert_eq!(status.signal, Some(libc::SIGKILL));
        assert_eq!(pty.info().pid, pty.pid());
    }

    #[test]
    fn a_queued_write_uses_one_deadline_taken_at_entry() {
        // A child that never reads its stdin fills the PTY input buffer, so a
        // large write has to wait and then give up.
        let pty = Pty::spawn("p-write".into(), shell("sleep 30")).expect("spawn");
        std::thread::sleep(Duration::from_millis(100));
        // Hold the master first, as another writer would: the queued write must
        // not get a fresh five seconds after it finally acquires the lock.
        let held = lock(&pty.master);
        let writer_pty = std::sync::Arc::clone(&pty);
        let writer = std::thread::spawn(move || {
            let start = Instant::now();
            let payload = vec![b'x'; 1 << 20];
            let result = writer_pty.write(&payload);
            (start.elapsed(), result)
        });
        std::thread::sleep(WRITE_TIMEOUT + Duration::from_millis(300));
        drop(held);
        let (elapsed, result) = writer.join().expect("writer thread");
        assert!(result.is_err(), "a full PTY must refuse the write");
        assert!(
            elapsed < WRITE_TIMEOUT + Duration::from_secs(2),
            "the deadline must count from entry, not from the lock: {elapsed:?}"
        );
        pty.signal(None).expect("kill");
    }
}
