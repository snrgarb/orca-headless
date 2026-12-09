//! TC-14: `packaging/bench/bench.sh --quick` produces the markdown table and
//! JSON with every orca-rs metric, in a temp output directory.
//!
//! The script runs orca-rs and the fake agents in its own temp data folder and
//! cleans them up; `--compare-orcad` is never used here.

use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::Value;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the repository root")
}

/// `ORCA_RS_REQUIRE_CLI=1` means a missing daemon binary is a failure, not a
/// skip: the coordinator's full run must not pass with the benchmark skipped.
fn require_cli() -> bool {
    std::env::var("ORCA_RS_REQUIRE_CLI").as_deref() == Ok("1")
}

fn daemon_binary() -> Result<PathBuf> {
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_orca-rs"));
    let directory = binary.parent().context("binary directory")?.to_path_buf();
    Ok(directory.join("orca-ptyd"))
}

fn require_daemon_or_skip(ptyd: &Path) -> Result<bool> {
    if ptyd.is_file() {
        return Ok(true);
    }
    if require_cli() {
        bail!(
            "ORCA_RS_REQUIRE_CLI=1 but {} is not built; run `cargo build --workspace` first",
            ptyd.display()
        );
    }
    eprintln!(
        "SKIPPED: {} is not built; run `cargo test --workspace` to build it",
        ptyd.display()
    );
    Ok(false)
}

#[test]
fn quick_benchmark_writes_the_table_and_json() -> Result<()> {
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_orca-rs"));
    let binary_dir = binary.parent().context("binary directory")?.to_path_buf();
    let ptyd = binary_dir.join("orca-ptyd");
    if !require_daemon_or_skip(&ptyd)? {
        return Ok(());
    }

    let out_dir = tempfile::Builder::new()
        .prefix("orca-rs-bench-out-")
        .tempdir()?;
    let output = Command::new("bash")
        .arg(repo_root().join("packaging/bench/bench.sh"))
        .args(["--quick", "--binary-dir"])
        .arg(&binary_dir)
        .arg("--out-dir")
        .arg(out_dir.path())
        .env_clear()
        .env("HOME", out_dir.path())
        .env("PATH", "/usr/bin:/bin")
        .output()
        .context("run bench.sh --quick")?;
    if !output.status.success() {
        bail!(
            "bench.sh failed ({}):\nstdout: {}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let mut markdown = None;
    let mut json = None;
    for entry in std::fs::read_dir(out_dir.path())? {
        let path = entry?.path();
        match path.extension().and_then(|extension| extension.to_str()) {
            Some("md") => markdown = Some(path),
            Some("json") => json = Some(path),
            _ => {}
        }
    }
    let markdown = markdown.context("the benchmark wrote no .md file")?;
    let json_path = json.context("the benchmark wrote no .json file")?;

    let table = std::fs::read_to_string(&markdown)?;
    for expected in [
        "| Metric | orca-rs | orcad (read-only) |",
        "Idle RSS, serve + ptyd (MB)",
        "Startup, exec → runtime file + `status.get` (ms)",
        "`status.get` p50 (ms)",
        "`terminal.read` p50 (ms)",
        "RSS with 10 fake agents",
    ] {
        assert!(
            table.contains(expected),
            "missing {expected:?} in:\n{table}"
        );
    }

    let report: Value = serde_json::from_str(&std::fs::read_to_string(&json_path)?)?;
    assert_eq!(report["mode"]["quick"], true);
    assert_eq!(report["mode"]["calls"], 20);
    assert!(report["orcaRs"]["startupMs"].as_f64().unwrap_or(0.0) > 0.0);
    assert!(
        report["orcaRs"]["idle"]["sumRssBytes"]
            .as_u64()
            .unwrap_or(0)
            > 0
    );
    assert!(
        report["orcaRs"]["idle"]["ptydRssBytes"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "the PTY daemon RSS must be measured: {}",
        report["orcaRs"]["idle"]
    );
    assert_eq!(report["orcaRs"]["statusGet"]["count"], 20);
    assert!(report["orcaRs"]["statusGet"]["p50Ms"].as_f64().is_some());
    assert!(report["orcaRs"]["statusGet"]["p95Ms"].as_f64().is_some());
    assert_eq!(report["orcaRs"]["terminalRead"]["count"], 20);
    assert!(
        report["orcaRs"]["terminalRead"]["scrollbackBytes"]
            .as_u64()
            .unwrap_or(0)
            > 10_000,
        "the read terminal must have scrollback: {}",
        report["orcaRs"]["terminalRead"]
    );
    assert_eq!(report["orcaRs"]["agents"]["count"], 10);
    assert_eq!(report["orcaRs"]["agents"]["listed"], 10);
    assert!(
        report["orcaRs"]["agents"]["sumRssBytes"]
            .as_u64()
            .unwrap_or(0)
            > 0
    );
    assert!(report["orcad"].is_null(), "tests never compare with orcad");

    // Nothing from the run may still be alive.
    let leftovers = Command::new("pgrep")
        .args(["-af", "orca-rs|orca-ptyd"])
        .output()?;
    let text = String::from_utf8_lossy(&leftovers.stdout).into_owned();
    for line in text.lines() {
        assert!(
            !line.contains("orca-rs-bench-"),
            "leftover benchmark process: {line}"
        );
    }
    Ok(())
}

/// The `<date>-<host>.md|json` pair `bench.sh` would write into `out_dir`.
fn result_paths(out_dir: &Path) -> Result<(PathBuf, PathBuf)> {
    let date = Command::new("date").arg("+%Y-%m-%d").output()?;
    let host = Command::new("hostname").arg("-s").output()?;
    let date = String::from_utf8_lossy(&date.stdout).trim().to_owned();
    let host: String = String::from_utf8_lossy(&host.stdout)
        .trim()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || "._-".contains(character) {
                character
            } else {
                '-'
            }
        })
        .collect();
    Ok((
        out_dir.join(format!("{date}-{host}.md")),
        out_dir.join(format!("{date}-{host}.json")),
    ))
}

#[test]
fn the_benchmark_refuses_to_overwrite_the_markdown_too() -> Result<()> {
    let binary_dir = daemon_binary()?
        .parent()
        .context("binary directory")?
        .to_path_buf();
    let out_dir = tempfile::Builder::new()
        .prefix("orca-rs-bench-out-")
        .tempdir()?;
    let (markdown, _json) = result_paths(out_dir.path())?;
    std::fs::write(&markdown, b"keep me\n")?;
    let output = Command::new("bash")
        .arg(repo_root().join("packaging/bench/bench.sh"))
        .args(["--quick", "--binary-dir"])
        .arg(&binary_dir)
        .arg("--out-dir")
        .arg(out_dir.path())
        .env_clear()
        .env("HOME", out_dir.path())
        .env("PATH", "/usr/bin:/bin")
        .output()?;
    assert!(
        !output.status.success(),
        "an existing .md must stop the run before it measures anything"
    );
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        stderr.contains("refusing to overwrite") && stderr.contains(".md"),
        "the refusal names the markdown file: {stderr}"
    );
    assert_eq!(std::fs::read(&markdown)?, b"keep me\n");
    Ok(())
}

/// A one-request-per-connection stub, exactly like the Orca unix protocol:
/// accept, read one frame, reply, close. The client must open a new connection
/// for every call, so `--compare-orcad` would work against the stock runtime.
#[test]
fn the_client_opens_one_connection_per_request() -> Result<()> {
    const CALLS: usize = 5;
    let temp = tempfile::Builder::new()
        .prefix("orca-rs-bench-stub-")
        .tempdir()?;
    let socket_path = temp.path().join("stub.sock");
    let listener = UnixListener::bind(&socket_path)?;
    listener.set_nonblocking(true)?;
    let server = std::thread::spawn(move || -> Result<usize> {
        use std::io::{BufRead, BufReader, Write};

        let deadline = Instant::now() + Duration::from_secs(30);
        let mut served = 0usize;
        while served < CALLS && Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false)?;
                    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
                    let mut reader = BufReader::new(stream.try_clone()?);
                    let mut line = String::new();
                    reader.read_line(&mut line)?;
                    let request: Value = serde_json::from_str(line.trim())?;
                    let reply = serde_json::json!({
                        "id": request["id"],
                        "ok": true,
                        "result": {"runtimeProtocolVersion": 3},
                        "_meta": {"runtimeId": "stub-runtime"},
                    });
                    let mut payload = serde_json::to_string(&reply)?;
                    payload.push('\n');
                    stream.write_all(payload.as_bytes())?;
                    stream.flush()?;
                    // Dropping `stream` closes it: one reply per connection.
                    served += 1;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(error) => return Err(error).context("accept on the stub socket"),
            }
        }
        Ok(served)
    });

    // A stock-shaped runtime file in a fake HOME. Read-only for the client.
    let home = temp.path().join("home");
    let stock = home.join(".config/orca");
    std::fs::create_dir_all(&stock)?;
    let info = serde_json::json!({
        "runtimeId": "stub-runtime",
        "pid": std::process::id(),
        "transports": [{"kind": "unix", "endpoint": socket_path}],
        "authToken": "stub-token",
    });
    std::fs::write(stock.join("orca-runtime.json"), info.to_string())?;

    let bench_dir = repo_root().join("packaging/bench");
    let driver = temp.path().join("driver.py");
    std::fs::write(
        &driver,
        format!(
            "import json, sys\n\
             sys.path.insert(0, {bench:?})\n\
             import bench_client\n\
             summary, error = bench_client.orcad_status_latency({home:?}, {calls})\n\
             print(json.dumps({{\"error\": error, \"summary\": summary}}))\n",
            bench = bench_dir.display().to_string(),
            home = home.display().to_string(),
            calls = CALLS,
        ),
    )?;
    let output = Command::new("python3")
        .arg(&driver)
        .env_clear()
        .env("HOME", home.display().to_string())
        .env("PATH", "/usr/bin:/bin")
        .output()
        .context("run the bench client against the stub")?;
    if !output.status.success() {
        bail!(
            "the client failed against a one-request-per-connection stub:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let reported: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        reported["error"],
        Value::Null,
        "every call must succeed: {}",
        reported["error"]
    );
    assert_eq!(reported["summary"]["count"].as_u64(), Some(CALLS as u64));
    assert!(
        reported["summary"]["p50Ms"].as_f64().is_some(),
        "latency must be measured: {}",
        reported["summary"]
    );
    let served = server
        .join()
        .map_err(|_| anyhow::anyhow!("stub thread panicked"))??;
    assert_eq!(
        served, CALLS,
        "the client must open one connection per request"
    );
    Ok(())
}

#[test]
fn a_sigterm_mid_run_leaves_no_process_and_no_temp_dir() -> Result<()> {
    let binary_dir = daemon_binary()?
        .parent()
        .context("binary directory")?
        .to_path_buf();
    if !require_daemon_or_skip(&binary_dir.join("orca-ptyd"))? {
        return Ok(());
    }
    let scratch = tempfile::Builder::new()
        .prefix("orca-rs-bench-term-")
        .tempdir()?;
    // A private TMPDIR, so the run's own temp folder is visible to us.
    let tmp = scratch.path().join("tmp");
    let out_dir = scratch.path().join("out");
    std::fs::create_dir_all(&tmp)?;
    std::fs::create_dir_all(&out_dir)?;
    let mut child = Command::new("bash")
        .arg(repo_root().join("packaging/bench/bench.sh"))
        .args(["--quick", "--binary-dir"])
        .arg(&binary_dir)
        .arg("--out-dir")
        .arg(&out_dir)
        .env_clear()
        .env("HOME", scratch.path())
        .env("TMPDIR", &tmp)
        .env("PATH", "/usr/bin:/bin")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("start bench.sh --quick")?;
    let pid = child.id();

    // Interrupt only once the run has created its temp folder, so the signal
    // lands mid-run rather than before anything was set up.
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut started = false;
    while Instant::now() < deadline {
        let created = std::fs::read_dir(&tmp)?.flatten().any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("orca-rs-bench-")
        });
        if created {
            started = true;
            break;
        }
        if let Some(status) = child.try_wait()? {
            bail!("bench.sh exited before it could be interrupted: {status}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(started, "the benchmark never created its temp folder");
    std::thread::sleep(Duration::from_millis(300));
    let killed = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()?;
    assert!(killed.success(), "could not signal bench.sh");
    let status = child.wait()?;
    assert!(
        !status.success(),
        "an interrupted run must not report success: {status}"
    );

    // Cleanup runs in the child, so allow it a moment to finish, then require
    // that neither the temp folder nor a process from it survives.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut leftovers: Vec<String> = Vec::new();
    while Instant::now() < deadline {
        leftovers = std::fs::read_dir(&tmp)?
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        if leftovers.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        leftovers.is_empty(),
        "an interrupted run left temp dirs behind: {leftovers:?}"
    );
    let pgrep = Command::new("pgrep")
        .args(["-af", "orca-rs-bench-"])
        .output()?;
    for line in String::from_utf8_lossy(&pgrep.stdout).lines() {
        assert!(
            !line.contains(&tmp.display().to_string())
                && !line.contains(&scratch.path().display().to_string()),
            "an interrupted run left a process behind: {line}"
        );
    }
    Ok(())
}
