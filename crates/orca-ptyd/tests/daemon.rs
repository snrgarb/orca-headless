//! Daemon-level integration tests (SNR-67, TC-08 and friends).

mod common;

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use common::{
    create, raw_exchange, read_stream_until, snapshot_text, wait_for_exit, wait_for_output, Daemon,
};
use orca_ptyd::{socket_path, Client, CreateParams};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

/// Bash with no user startup files, as the agents would run it.
fn bash() -> Vec<String> {
    vec![
        "bash".to_string(),
        "--noprofile".to_string(),
        "--norc".to_string(),
        "-i".to_string(),
    ]
}

/// A shell that keeps printing ticks until it is killed.
fn ticker() -> Vec<String> {
    vec![
        "sh".to_string(),
        "-c".to_string(),
        "i=0; while :; do i=$((i+1)); echo tick-$i; sleep 0.05; done".to_string(),
    ]
}

#[tokio::test]
async fn spawns_writes_reads_and_streams_output() -> Result<()> {
    let mut daemon = Daemon::start().await?;
    let client = daemon.client().await?;
    let created = create(
        &mut daemon,
        &client,
        CreateParams::new(vec!["cat".to_string()]),
    )
    .await?;
    let mut output = client.attach(&created.pty_id).await?;

    client.write(&created.pty_id, b"echo hi\n").await?;
    let seen = read_stream_until(&mut output, b"hi", Duration::from_secs(5)).await?;
    assert!(
        String::from_utf8_lossy(&seen).contains("hi"),
        "stream did not carry the echoed bytes"
    );
    let snapshot = wait_for_output(&client, &created.pty_id, "hi", Duration::from_secs(5)).await?;
    assert!(snapshot.contains("hi"));

    let listed = client.list().await?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].pty_id, created.pty_id);
    assert_eq!(listed[0].pid, created.pid);
    assert!(!listed[0].exited);

    client.reap(&created.pty_id).await?;
    assert!(client.list().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn resize_reaches_the_child() -> Result<()> {
    let mut daemon = Daemon::start().await?;
    let client = daemon.client().await?;
    let created = create(&mut daemon, &client, CreateParams::new(bash())).await?;

    client
        .write(&created.pty_id, b"stty size; echo SIZE-ONE\n")
        .await?;
    wait_for_output(&client, &created.pty_id, "24 80", Duration::from_secs(10)).await?;

    client.resize(&created.pty_id, 100, 40).await?;
    client
        .write(&created.pty_id, b"stty size; echo SIZE-TWO\n")
        .await?;
    wait_for_output(&client, &created.pty_id, "40 100", Duration::from_secs(10)).await?;

    let info = client.list().await?.remove(0);
    assert_eq!((info.cols, info.rows), (100, 40));
    Ok(())
}

#[tokio::test]
async fn signal_and_kill_capture_the_exit_status() -> Result<()> {
    let mut daemon = Daemon::start().await?;
    let client = daemon.client().await?;

    // SIGTERM handled by the child: a normal exit, scrollback kept. The loop
    // lets the shell run its trap promptly instead of waiting on `sleep 30`.
    let friendly = create(
        &mut daemon,
        &client,
        CreateParams::new(vec![
            "sh".to_string(),
            "-c".to_string(),
            "trap 'echo got-term; exit 0' TERM; echo READY; while :; do sleep 0.05; done"
                .to_string(),
        ]),
    )
    .await?;
    wait_for_output(&client, &friendly.pty_id, "READY", Duration::from_secs(10)).await?;
    client
        .signal(&friendly.pty_id, nix::sys::signal::Signal::SIGTERM as i32)
        .await?;
    let status = wait_for_exit(&client, &friendly.pty_id, Duration::from_secs(10)).await?;
    assert_eq!(status.code, Some(0));
    assert!(status.success);
    let after_exit = snapshot_text(&client, &friendly.pty_id).await?;
    assert!(after_exit.contains("READY"), "scrollback survived the exit");
    assert!(after_exit.contains("got-term"));

    // SIGKILL: the signal is reported, and the record stays until reaped.
    let doomed = create(
        &mut daemon,
        &client,
        CreateParams::new(vec![
            "sh".to_string(),
            "-c".to_string(),
            "sleep 30".to_string(),
        ]),
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    client.kill(&doomed.pty_id).await?;
    let status = wait_for_exit(&client, &doomed.pty_id, Duration::from_secs(10)).await?;
    assert_eq!(
        status.signal,
        Some(nix::sys::signal::Signal::SIGKILL as i32)
    );
    assert!(!status.success);
    assert!(client
        .list()
        .await?
        .iter()
        .any(|pty| pty.pty_id == doomed.pty_id && pty.exited));
    client.reap(&doomed.pty_id).await?;
    assert!(!client
        .list()
        .await?
        .iter()
        .any(|pty| pty.pty_id == doomed.pty_id));
    Ok(())
}

#[tokio::test]
async fn scrollback_ring_keeps_only_the_tail() -> Result<()> {
    let mut daemon = Daemon::start().await?;
    let client = daemon.client().await?;
    let mut params = CreateParams::new(vec![
        "sh".to_string(),
        "-c".to_string(),
        "printf 'abcdefghij'; sleep 30".to_string(),
    ]);
    params.scrollback_bytes = Some(4);
    let created = create(&mut daemon, &client, params).await?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = client.snapshot(&created.pty_id).await?;
        let bytes = orca_ptyd::codec::decode(&snapshot.data)?;
        if bytes == b"ghij" {
            assert_eq!(snapshot.cursor, 10);
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            bail!(
                "scrollback never wrapped: {:?}",
                String::from_utf8_lossy(&bytes)
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

#[tokio::test]
async fn a_bad_token_is_refused() -> Result<()> {
    let daemon = Daemon::start().await?;
    let hello = json!({
        "id": 1,
        "method": "hello",
        "params": { "version": orca_ptyd::PROTOCOL_VERSION, "token": "not-the-token" }
    });
    let list = json!({ "id": 2, "method": "list", "params": {} });
    let replies = raw_exchange(daemon.data_dir(), &[hello, list]).await?;
    assert_eq!(replies[0]["error"]["code"], "unauthorized");
    assert_eq!(replies[1]["error"]["code"], "unauthorized");

    let token = std::fs::read_to_string(orca_ptyd::token_path(daemon.data_dir()))?;
    let hello = json!({
        "id": 3,
        "method": "hello",
        "params": { "version": orca_ptyd::PROTOCOL_VERSION, "token": token.trim() }
    });
    let replies = raw_exchange(daemon.data_dir(), &[hello]).await?;
    assert!(replies[0]["result"]["pid"].as_u64().is_some());
    Ok(())
}

#[tokio::test]
async fn a_second_daemon_refuses_the_same_socket() -> Result<()> {
    let daemon = Daemon::start().await?;
    let output = Command::new(env!("CARGO_BIN_EXE_orca-ptyd"))
        .arg("--data-dir")
        .arg(daemon.data_dir())
        .output()
        .context("run second daemon")?;
    assert!(
        !output.status.success(),
        "second daemon should exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("already running"),
        "unexpected stderr: {stderr}"
    );
    // The first daemon is unharmed.
    assert!(daemon.client().await?.list().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn tc08_ptys_survive_the_client_dropping() -> Result<()> {
    let mut daemon = Daemon::start().await?;
    let client = daemon.client().await?;
    let daemon_pid = client.daemon_pid();
    assert_eq!(daemon_pid, daemon.pid());

    let mut created = Vec::new();
    for _ in 0..3 {
        created.push(create(&mut daemon, &client, CreateParams::new(ticker())).await?);
    }
    for pty in &created {
        wait_for_output(&client, &pty.pty_id, "tick-2", Duration::from_secs(10)).await?;
    }
    let mut cursors = Vec::new();
    for pty in &created {
        cursors.push(client.snapshot(&pty.pty_id).await?.cursor);
    }

    // Drop the client completely: the daemon and the PTYs must keep running.
    drop(client);
    tokio::time::sleep(Duration::from_millis(400)).await;

    let client = daemon.client().await?;
    assert_eq!(client.daemon_pid(), daemon_pid);
    let listed = client.list().await?;
    assert_eq!(listed.len(), 3);
    for (pty, info) in created.iter().zip(&listed) {
        assert_eq!(info.pty_id, pty.pty_id);
        assert_eq!(info.pid, pty.pid, "no child was restarted");
        assert!(!info.exited);
    }
    for (index, pty) in created.iter().enumerate() {
        let text = wait_for_output(&client, &pty.pty_id, "tick-", Duration::from_secs(10)).await?;
        assert!(text.contains("tick-"), "scrollback survived the reattach");
        let cursor = client.snapshot(&pty.pty_id).await?.cursor;
        assert!(
            cursor > cursors[index],
            "new output kept flowing after the reattach"
        );
    }

    // Output continues to arrive on a fresh attach stream too.
    let mut output = client.attach(&created[0].pty_id).await?;
    read_stream_until(&mut output, b"tick-", Duration::from_secs(10)).await?;
    Ok(())
}

/// Kills the process that launched the daemon: the daemon must survive because
/// it is in its own session.
struct Spawner(Option<Child>);

impl Spawner {
    fn kill(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(child.id() as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
            let _ = child.wait();
        }
    }
}

impl Drop for Spawner {
    fn drop(&mut self) {
        self.kill();
    }
}

#[tokio::test]
async fn tc08_ptys_survive_killing_the_launcher() -> Result<()> {
    let dir = tempfile::TempDir::new()?;
    let binary = env!("CARGO_BIN_EXE_orca-ptyd");
    let mut spawner = Spawner(Some(
        Command::new("sh")
            .arg("-c")
            .arg(format!(
                "'{binary}' --data-dir '{}' ; sleep 60",
                dir.path().display()
            ))
            .spawn()
            .context("start the intermediate launcher")?,
    ));

    let client = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            match Client::connect(dir.path()).await {
                Ok(client) => break client,
                Err(error) if tokio::time::Instant::now() >= deadline => {
                    return Err(error).context("daemon never answered");
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
            }
        }
    };
    let mut daemon = Daemon::adopt(dir, client.daemon_pid());
    let created = create(
        &mut daemon,
        &client,
        CreateParams::new(vec!["cat".to_string()]),
    )
    .await?;
    client.write(&created.pty_id, b"before\n").await?;
    wait_for_output(&client, &created.pty_id, "before", Duration::from_secs(10)).await?;

    spawner.kill();
    tokio::time::sleep(Duration::from_millis(200)).await;

    drop(client);
    let client = daemon.client().await?;
    let listed = client.list().await?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].pid, created.pid, "the PTY kept its child");
    assert!(!listed[0].exited);
    client.write(&created.pty_id, b"after\n").await?;
    wait_for_output(&client, &created.pty_id, "after", Duration::from_secs(10)).await?;
    Ok(())
}

#[tokio::test]
async fn connect_or_spawn_reattaches_instead_of_spawning_again() -> Result<()> {
    let dir = tempfile::TempDir::new()?;
    let first = Client::connect_or_spawn(dir.path()).await?;
    let pid = first.daemon_pid();
    assert_ne!(
        pid,
        std::process::id(),
        "the daemon must be its own process"
    );
    let daemon = Daemon::adopt(dir, pid);

    let second = Client::connect_or_spawn(daemon.data_dir()).await?;
    assert_eq!(second.daemon_pid(), pid, "attached to the same daemon");

    // A third daemon on the same socket is refused, so there is only one.
    let output = Command::new(env!("CARGO_BIN_EXE_orca-ptyd"))
        .arg("--data-dir")
        .arg(daemon.data_dir())
        .output()
        .context("run competing daemon")?;
    assert!(!output.status.success());
    Ok(())
}

#[tokio::test]
async fn an_oversized_frame_before_auth_is_dropped() -> Result<()> {
    let daemon = Daemon::start().await?;
    let stream = UnixStream::connect(socket_path(daemon.data_dir())).await?;
    let (read_half, mut write_half) = stream.into_split();

    // Ten times the pre-auth cap, with no newline: the daemon must not buffer
    // this line at all.
    let junk = vec![b'a'; 10 * orca_ptyd::MAX_FRAME_BEFORE_AUTH];
    let _ = tokio::time::timeout(Duration::from_secs(5), write_half.write_all(&junk)).await;
    let _ = write_half.flush().await;

    // Either a final `bad_request` and then EOF, or just EOF/reset.
    let mut lines = BufReader::new(read_half).lines();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, lines.next_line()).await {
            Ok(Ok(Some(line))) => {
                let reply: serde_json::Value = serde_json::from_str(&line)?;
                assert_eq!(reply["error"]["code"], "bad_request");
            }
            Ok(Ok(None)) | Ok(Err(_)) => break,
            Err(_) => bail!("the daemon kept the oversized connection open"),
        }
    }

    // The daemon survived and still serves a normal client.
    let client = daemon.client().await?;
    assert!(client.list().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn children_see_only_their_own_standard_fds() -> Result<()> {
    let mut daemon = Daemon::start().await?;
    let client = daemon.client().await?;

    // The first PTY stays open while the second child runs, so any leaked
    // master/slave fd from the first would show up in the second's table.
    let first = create(
        &mut daemon,
        &client,
        CreateParams::new(vec![
            "sh".to_string(),
            "-c".to_string(),
            "sleep 10".to_string(),
        ]),
    )
    .await?;
    let second = create(
        &mut daemon,
        &client,
        CreateParams::new(vec![
            "sh".to_string(),
            "-c".to_string(),
            "ls -1 /proc/self/fd; echo FDS-DONE; sleep 10".to_string(),
        ]),
    )
    .await?;

    let text =
        wait_for_output(&client, &second.pty_id, "FDS-DONE", Duration::from_secs(10)).await?;
    let fds: Vec<u32> = text
        .lines()
        .filter_map(|line| line.trim().parse::<u32>().ok())
        .collect();
    // 0, 1 and 2 are the terminal; the highest extra fd is `ls`'s own handle on
    // /proc/self/fd. Anything else means a daemon fd leaked through `exec`.
    assert!(
        fds.contains(&0) && fds.contains(&1) && fds.contains(&2),
        "missing standard fds in {fds:?}"
    );
    assert!(
        fds.iter().all(|fd| *fd <= 3),
        "a child inherited extra fds: {fds:?} (output {text:?})"
    );

    let listed = client.list().await?;
    assert!(listed
        .iter()
        .any(|pty| pty.pty_id == first.pty_id && !pty.exited));

    // The daemon itself must not keep the slave side open: that would stop the
    // master from seeing EIO when the child exits. Its master fds point at
    // /dev/ptmx, its slaves at /dev/pts/N.
    let mut slaves = Vec::new();
    for entry in std::fs::read_dir(format!("/proc/{}/fd", daemon.pid()))? {
        let link = std::fs::read_link(entry?.path())?;
        if link.to_string_lossy().starts_with("/dev/pts/") {
            slaves.push(link);
        }
    }
    assert!(
        slaves.is_empty(),
        "the daemon kept PTY slaves open: {slaves:?}"
    );
    Ok(())
}

#[tokio::test]
async fn racing_daemons_on_a_stale_socket_leave_exactly_one() -> Result<()> {
    let dir = tempfile::TempDir::new()?;
    let socket = socket_path(dir.path());
    // A daemon that crashed left its socket file behind.
    drop(UnixListener::bind(&socket)?);
    assert!(socket.exists(), "expected a stale socket file");

    let binary = env!("CARGO_BIN_EXE_orca-ptyd");
    let mut first = Command::new(binary)
        .arg("--data-dir")
        .arg(dir.path())
        .stderr(Stdio::piped())
        .spawn()
        .context("start the first daemon")?;
    let mut second = Command::new(binary)
        .arg("--data-dir")
        .arg(dir.path())
        .stderr(Stdio::piped())
        .spawn()
        .context("start the second daemon")?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let (exited, status) = loop {
        if let Some(status) = first.try_wait()? {
            break (true, status);
        }
        if let Some(status) = second.try_wait()? {
            break (false, status);
        }
        if tokio::time::Instant::now() >= deadline {
            bail!("neither daemon exited; the lock did not arbitrate");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let (loser, winner_pid) = if exited {
        (&mut first, second.id())
    } else {
        (&mut second, first.id())
    };
    assert!(!status.success(), "the losing daemon must exit non-zero");
    let mut stderr = String::new();
    if let Some(mut pipe) = loser.stderr.take() {
        pipe.read_to_string(&mut stderr)?;
    }
    assert!(
        stderr.contains("already running"),
        "unexpected stderr: {stderr}"
    );

    // The winner answers, and it is the only daemon on the data directory.
    let client = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            match Client::connect(dir.path()).await {
                Ok(client) => break client,
                Err(error) if tokio::time::Instant::now() >= deadline => {
                    return Err(error).context("the winning daemon never answered");
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
            }
        }
    };
    assert_eq!(client.daemon_pid(), winner_pid);
    let daemon = Daemon::adopt(dir, winner_pid);
    assert!(client.list().await?.is_empty());
    drop(daemon);
    Ok(())
}

#[tokio::test]
async fn create_reports_a_program_that_does_not_exist() -> Result<()> {
    let daemon = Daemon::start().await?;
    let client = daemon.client().await?;
    let error = client
        .create(CreateParams::new(vec![
            "orca-ptyd-no-such-program".to_string()
        ]))
        .await
        .expect_err("spawning a missing program must fail");
    assert!(
        error.to_string().contains("bad_request"),
        "unexpected error: {error}"
    );
    assert!(client.list().await?.is_empty());
    Ok(())
}
