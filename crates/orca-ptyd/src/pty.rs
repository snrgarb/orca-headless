//! One PTY: the child process, its master side, scrollback and exit status.
//!
//! A PTY is created with `openpty`, the child is placed in its own session with
//! the slave as its controlling terminal, and two daemon threads own the rest:
//! a reader that appends output to the scrollback ring and broadcasts it, and a
//! reaper that waits for the child and publishes its exit status.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;

use anyhow::{bail, Context, Result};
use nix::pty::{openpty, Winsize};
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;

use crate::codec;
use crate::protocol::{EventFrame, ExitStatus, PtyInfo};
use crate::ring::RingBuffer;
use crate::{DEFAULT_SCROLLBACK_BYTES, MAX_SCROLLBACK_BYTES};

/// The read buffer the daemon uses per PTY.
const READ_CHUNK: usize = 8192;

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
        let winsize_fd = master.try_clone().context("duplicate PTY master")?;
        let reader_fd = master.try_clone().context("duplicate PTY master")?;
        let writer_fd = master.try_clone().context("duplicate PTY master")?;

        let mut command = Command::new(&spec.argv[0]);
        command.args(&spec.argv[1..]);
        if spec.env_clear {
            command.env_clear();
        }
        command.envs(&spec.env);
        if let Some(cwd) = spec.cwd.as_deref() {
            command.current_dir(cwd);
        }
        command.stdin(Stdio::from(slave.try_clone().context("slave stdin")?));
        command.stdout(Stdio::from(slave.try_clone().context("slave stdout")?));
        command.stderr(Stdio::from(slave));
        // A new session plus the slave as controlling terminal is what makes
        // the child a real terminal job (`isatty`, job control, `stty`).
        unsafe {
            command.pre_exec(|| {
                let _ = nix::unistd::setsid();
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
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
    pub fn write(&self, data: &[u8]) -> Result<()> {
        if self.has_exited() {
            bail!("PTY {} has exited", self.id);
        }
        let mut master = lock(&self.master);
        master.write_all(data).context("write to PTY")?;
        master.flush().context("flush PTY")?;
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

fn spawn_reader(fd: OwnedFd, pty_id: String, shared: Arc<Shared>) {
    let mut file = File::from(fd);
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
    use super::{Pty, PtySpec};
    use std::collections::BTreeMap;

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
}
