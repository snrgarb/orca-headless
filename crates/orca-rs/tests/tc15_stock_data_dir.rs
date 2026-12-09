//! TC-15: with a sentinel `~/.config/orca` tree in a fake HOME, a full serve,
//! pair and terminal session must leave that tree untouched.
//!
//! The flows go through orca-rs itself: the runtime's unix socket for status,
//! repo/worktree/terminal, and the `orca-rs pair` CLI. The tree's paths,
//! contents, modes and mtimes are compared before and after.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use orca_conformance::Harness;
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// Sentinel snapshot
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq, Clone)]
struct Entry {
    mode: u32,
    mtime_sec: i64,
    mtime_nsec: i64,
    len: u64,
    contents: Vec<u8>,
}

fn snapshot(root: &Path) -> Result<BTreeMap<String, Entry>> {
    let mut entries = BTreeMap::new();
    walk(root, root, &mut entries)?;
    Ok(entries)
}

fn walk(root: &Path, path: &Path, entries: &mut BTreeMap<String, Entry>) -> Result<()> {
    let metadata =
        std::fs::symlink_metadata(path).with_context(|| format!("stat {}", path.display()))?;
    let relative = path
        .strip_prefix(root)
        .with_context(|| format!("{} is under {}", path.display(), root.display()))?
        .display()
        .to_string();
    entries.insert(
        relative,
        Entry {
            mode: metadata.mode(),
            mtime_sec: metadata.mtime(),
            mtime_nsec: metadata.mtime_nsec(),
            len: metadata.len(),
            contents: if metadata.is_file() {
                std::fs::read(path)?
            } else {
                Vec::new()
            },
        },
    );
    if metadata.is_dir() {
        for child in std::fs::read_dir(path)? {
            walk(root, &child?.path(), entries)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Raw runtime client
// ---------------------------------------------------------------------------

struct Client {
    stream: BufReader<UnixStream>,
    token: String,
    next_id: u64,
}

impl Client {
    fn connect(harness: &Harness) -> Result<Self> {
        let runtime_file = harness.runtime_file()?;
        let endpoint = runtime_file
            .transports
            .iter()
            .find(|transport| transport.kind == "unix")
            .map(|transport| PathBuf::from(&transport.endpoint))
            .context("the runtime advertises no unix socket")?;
        let stream = UnixStream::connect(&endpoint)
            .with_context(|| format!("connect to {}", endpoint.display()))?;
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        Ok(Self {
            stream: BufReader::new(stream),
            token: runtime_file.auth_token,
            next_id: 0,
        })
    }

    fn call(&mut self, method: &str, params: Option<Value>) -> Result<Value> {
        self.next_id += 1;
        let id = format!("tc15-{}", self.next_id);
        let mut request = json!({ "id": id, "method": method, "authToken": self.token });
        if let Some(params) = params {
            request["params"] = params;
        }
        let mut line = serde_json::to_string(&request)?;
        line.push('\n');
        self.stream.get_mut().write_all(line.as_bytes())?;
        loop {
            let mut reply = String::new();
            let read = self.stream.read_line(&mut reply)?;
            if read == 0 {
                bail!("{method}: the runtime closed the connection");
            }
            let value: Value = serde_json::from_str(&reply)?;
            if value.get("_keepalive").is_some() {
                continue;
            }
            if value.get("id").and_then(Value::as_str) != Some(id.as_str()) {
                continue;
            }
            if value.get("ok").and_then(Value::as_bool) == Some(true) {
                return Ok(value.get("result").cloned().unwrap_or(Value::Null));
            }
            bail!("{method} failed: {:?}", value.get("error"));
        }
    }
}

/// Kill this run's PTY daemon on drop, including after a panic.
struct PtydGuard {
    data_dir: PathBuf,
}

impl Drop for PtydGuard {
    fn drop(&mut self) {
        for pid in ptyd_pids(&self.data_dir) {
            let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
        }
    }
}

fn ptyd_pids(data_dir: &Path) -> Vec<i32> {
    let needle = data_dir.display().to_string();
    let mut pids = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return pids;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        let Ok(raw) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let args: Vec<&[u8]> = raw.split(|byte| *byte == 0).collect();
        let is_ptyd = args
            .first()
            .is_some_and(|arg| String::from_utf8_lossy(arg).ends_with("orca-ptyd"));
        let for_us = args
            .iter()
            .any(|arg| String::from_utf8_lossy(arg) == needle);
        if is_ptyd && for_us {
            pids.push(pid);
        }
    }
    pids
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn init_repo(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)?;
    let git = |args: &[&str]| -> Result<()> {
        let output = Command::new("git")
            .args(args)
            .current_dir(path)
            .env("GIT_AUTHOR_NAME", "orca-rs tests")
            .env("GIT_AUTHOR_EMAIL", "tests@example.invalid")
            .env("GIT_COMMITTER_NAME", "orca-rs tests")
            .env("GIT_COMMITTER_EMAIL", "tests@example.invalid")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .with_context(|| format!("run git {args:?}"))?;
        if !output.status.success() {
            bail!(
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    };
    git(&["init", "-b", "main"])?;
    git(&["commit", "--allow-empty", "-m", "init"])
}

/// A fake HOME with a sentinel stock-Orca tree the runtime must never open.
fn sentinel_home(harness: &Harness) -> Result<PathBuf> {
    let home = harness.data_dir().join("fake-home");
    let stock = home.join(".config/orca");
    std::fs::create_dir_all(stock.join("cli/bin"))?;
    std::fs::create_dir_all(stock.join("state/cache"))?;
    std::fs::write(
        stock.join("orca-runtime.json"),
        r#"{"runtimeId":"stock-runtime","pid":999999,"transports":[]}"#,
    )?;
    std::fs::write(stock.join("sentinel.txt"), b"do not touch\n")?;
    std::fs::write(
        stock.join("state/cache/blob.bin"),
        [0u8, 1, 2, 3, 0xff, 0xfe, b'\n'],
    )?;
    // A valid-looking stock wrapper and bundle: the cutover switch reads these
    // (it never runs them), so the enable/disable flow is exercised for real.
    let node = stock.join("cli/node");
    std::fs::write(&node, "#!/bin/sh\nexit 0\n")?;
    std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o755))?;
    let bundle = stock.join("cli/index.js");
    std::fs::write(&bundle, "// sentinel stock CLI bundle\n")?;
    std::fs::write(
        stock.join("cli/bin/orca"),
        format!(
            "#!/usr/bin/env sh\n# sentinel stock wrapper\nexport ORCA_USER_DATA_PATH='{}'\nexec '{}' '{}' \"$@\"\n",
            stock.display(),
            node.display(),
            bundle.display()
        ),
    )?;
    std::fs::set_permissions(
        stock.join("cli/bin/orca"),
        std::fs::Permissions::from_mode(0o755),
    )?;
    Ok(home)
}

// ---------------------------------------------------------------------------
// The test
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn orca_rs_never_touches_the_stock_config_tree() -> Result<()> {
    let mut harness = Harness::new()?;
    let home = sentinel_home(&harness)?;
    let stock = home.join(".config/orca");
    let before = snapshot(&stock)?;

    let config = harness.data_dir().join("tc15-config.toml");
    std::fs::write(&config, "[websocket]\nbind = \"127.0.0.1\"\nport = 0\n")?;

    let mut command = Command::new(env!("CARGO_BIN_EXE_orca-rs"));
    command.arg("serve").arg("--config").arg(&config);
    let ptyd = Path::new(env!("CARGO_BIN_EXE_orca-rs")).with_file_name("orca-ptyd");
    let mut env = vec![
        ("HOME".to_string(), home.display().to_string()),
        ("TMPDIR".to_string(), home.join("tmp").display().to_string()),
    ];
    if ptyd.is_file() {
        env.push(("ORCA_PTYD_BIN".to_string(), ptyd.display().to_string()));
    }
    std::fs::create_dir_all(home.join("tmp"))?;
    harness.spawn_runtime_with_env(&mut command, &env)?;
    let _guard = PtydGuard {
        data_dir: harness.data_dir().to_path_buf(),
    };

    let mut client = Client::connect(&harness)?;
    let status = client.call("status.get", None)?;
    assert_eq!(
        status["runtimeId"].as_str(),
        Some(harness.runtime_file()?.runtime_id.as_str())
    );

    let repo_path = harness.data_dir().join("tc15-repo");
    init_repo(&repo_path)?;
    let repo = client.call("repo.add", Some(json!({ "path": repo_path })))?;
    let worktree = client.call(
        "worktree.create",
        Some(json!({ "repo": format!("name:{}", repo["repo"]["name"].as_str().unwrap()), "name": "tc15", "branch": "tc15" })),
    )?;
    let worktree_id = worktree["worktree"]["id"].as_str().context("worktree id")?;
    let terminal = client.call(
        "terminal.create",
        Some(json!({ "worktree": format!("id:{worktree_id}"), "title": "tc15" })),
    )?;
    let handle = terminal["terminal"]["handle"]
        .as_str()
        .context("terminal handle")?
        .to_owned();
    client.call(
        "terminal.send",
        Some(json!({ "terminal": handle, "text": "echo TC15-OK", "enter": true })),
    )?;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let page = client.call(
            "terminal.read",
            Some(json!({ "terminal": handle, "limit": 200 })),
        )?;
        if page["output"]
            .as_str()
            .unwrap_or_default()
            .contains("TC15-OK")
        {
            break;
        }
        if Instant::now() > deadline {
            bail!("the terminal never echoed TC15-OK: {page}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    // Pairing goes through the orca-rs CLI against the same data folder.
    let mut pair = Command::new(env!("CARGO_BIN_EXE_orca-rs"));
    pair.args(["pair", "--scope", "runtime"]);
    pair.env_clear();
    pair.env("HOME", &home);
    pair.env("PATH", "/usr/bin:/bin");
    pair.env("ORCA_USER_DATA_PATH", harness.data_dir());
    let paired = pair.output().context("run orca-rs pair")?;
    if !paired.status.success() {
        bail!(
            "pairing failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&paired.stdout),
            String::from_utf8_lossy(&paired.stderr)
        );
    }
    assert!(
        String::from_utf8_lossy(&paired.stdout).contains("orca://")
            || String::from_utf8_lossy(&paired.stdout).contains("http"),
        "the pair command printed no link: {}",
        String::from_utf8_lossy(&paired.stdout)
    );

    // The cutover switch also reads the stock wrapper (and writes only under
    // ~/.config/orca-rs): enable, status and disable must leave the tree alone.
    for args in [
        ["cutover", "--enable"],
        ["cutover", "--status"],
        ["cutover", "--disable"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_orca-rs"))
            .args(args)
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .output()
            .with_context(|| format!("run orca-rs {args:?}"))?;
        if !output.status.success() {
            bail!(
                "orca-rs {args:?} failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
    assert!(
        !home.join(".config/orca-rs/cutover/bin/orca").exists()
            && !home.join(".config/orca-rs/cutover/state.json").exists(),
        "cutover --disable removed what --enable wrote"
    );
    drop(client);
    harness.stop_runtime();

    let after = snapshot(&stock)?;
    assert_eq!(
        after.keys().collect::<Vec<_>>(),
        before.keys().collect::<Vec<_>>(),
        "no file may be created in or removed from ~/.config/orca"
    );
    for (path, entry) in &before {
        assert_eq!(
            after.get(path),
            Some(entry),
            "{} changed (content, mode or mtime)",
            path
        );
    }
    Ok(())
}
