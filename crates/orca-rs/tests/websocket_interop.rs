//! Stock-CLI interop over the WebSocket + E2EE v2 transport.
//!
//! This is the end-to-end proof that the Rust handshake is byte-compatible with
//! Orbit 1.4.279: the **installed** CLI performs the whole E2EE v2 handshake
//! against `orca-rs serve`, then runs a normal `status --json` request inside the
//! sealed channel. Nothing here reimplements the client, so a swapped tag, a
//! wrong HKDF label or a nonce mistake fails this test.
//!
//! The runtime computes every value the CLI needs from its own files: the host
//! key comes from `orca-e2ee-keypair.json` and the token from the seeded
//! `orca-devices.json`, exactly as a pairing offer would supply them. The
//! listener binds `127.0.0.1:0` so no fixed port is ever taken.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use orca_conformance::{Harness, RuntimeFile};
use serde_json::json;

fn write_websocket_config(dir: &Path) -> Result<std::path::PathBuf> {
    let path = dir.join("orca-websocket.toml");
    std::fs::write(
        &path,
        "[websocket]\nbind = \"127.0.0.1\"\nport = 0\nrefuse_public = true\n\n[logging]\nlevel = \"debug\"\n",
    )
    .with_context(|| format!("write {}", path.display()))?;
    Ok(path)
}

/// Wait for the runtime file to advertise the WebSocket endpoint.
fn wait_for_websocket(harness: &Harness, timeout: Duration) -> Result<String> {
    let deadline = Instant::now() + timeout;
    loop {
        if Instant::now() > deadline {
            bail!("the runtime never published a websocket transport");
        }
        if let Ok(file) = harness.runtime_file() {
            if let Some(endpoint) = websocket_endpoint(&file) {
                return Ok(endpoint.to_owned());
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn websocket_endpoint(file: &RuntimeFile) -> Option<&str> {
    file.transports
        .iter()
        .find(|transport| transport.kind == "websocket")
        .map(|transport| transport.endpoint.as_str())
}

/// Seed the real device registry with one lasting token.
///
/// The registry stores only a digest, so this goes through the same
/// ticket-then-exchange path pairing uses instead of writing a token file.
fn seed_device_token(dir: &Path, device_id: &str, token: &str) -> Result<()> {
    let registry = orca_runtime::pairing::DeviceRegistry::new(dir);
    let ticket = registry
        .issue_ticket(None, 600)
        .context("issue a seed ticket")?;
    // The ticket's own id is what the client would exchange; use it so the
    // seeded record really is `device_id`-shaped.
    registry
        .exchange_ticket(&ticket.device_id, token)
        .context("seed exchange")?
        .map_err(|error| anyhow::anyhow!("seed exchange refused: {error}"))?;
    let _ = device_id;
    Ok(())
}

/// Read the persisted host public key (the value a pairing offer pins).
fn host_public_key(dir: &Path) -> Result<String> {
    let raw =
        std::fs::read(dir.join("orca-e2ee-keypair.json")).context("read orca-e2ee-keypair.json")?;
    let value: serde_json::Value = serde_json::from_slice(&raw)?;
    value["publicKeyB64"]
        .as_str()
        .map(str::to_owned)
        .context("orca-e2ee-keypair.json has no publicKeyB64")
}

/// Encode the pairing offer exactly as the CLI expects it.
fn pairing_code(endpoint: &str, token: &str, public_key_b64: &str) -> String {
    let offer = json!({
        "v": 2,
        "endpoint": endpoint,
        "deviceToken": token,
        "publicKeyB64": public_key_b64,
        "scope": "runtime",
    });
    format!(
        "orca://pair?code={}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&offer).expect("serialize the pairing offer"))
    )
}

#[test]
fn stock_cli_completes_the_e2ee_v2_handshake_and_reads_status() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        eprintln!("skipping: {}", harness.cli().unavailable_reason());
        return Ok(());
    }

    let config = write_websocket_config(harness.data_dir())?;
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_orca-rs"));
    command.arg("serve").arg("--config").arg(&config);
    harness.spawn_runtime(&mut command)?;

    let endpoint = wait_for_websocket(&harness, Duration::from_secs(20))?;
    assert!(
        endpoint.starts_with("ws://127.0.0.1:"),
        "unexpected endpoint {endpoint}"
    );

    let token = "interop-device-token";
    seed_device_token(harness.data_dir(), "interop-device", token)?;
    // The runtime re-reads the registry per authentication, so seeding after
    // startup is the supported path.
    let public_key = host_public_key(harness.data_dir())?;
    let code = pairing_code(&endpoint, token, &public_key);

    let output = harness.run_cli_with_env(
        &["status".to_string(), "--json".to_string()],
        &[("ORCA_PAIRING_CODE".to_string(), code)],
    )?;
    let envelope = output.json().with_context(|| {
        format!(
            "CLI produced no JSON (exit {:?}):\n{}",
            output.exit_code(),
            output.combined()
        )
    })?;
    assert_eq!(
        envelope["ok"],
        true,
        "CLI status failed: {}",
        output.combined()
    );
    let runtime = harness.runtime_file()?;
    assert_eq!(
        envelope["result"]["runtime"]["runtimeId"].as_str(),
        Some(runtime.runtime_id.as_str()),
        "the CLI answered from a different runtime (envelope: {envelope})"
    );
    Ok(())
}

#[test]
fn stock_cli_is_rejected_with_an_unknown_device_token() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        eprintln!("skipping: {}", harness.cli().unavailable_reason());
        return Ok(());
    }

    let config = write_websocket_config(harness.data_dir())?;
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_orca-rs"));
    command.arg("serve").arg("--config").arg(&config);
    harness.spawn_runtime(&mut command)?;

    let endpoint = wait_for_websocket(&harness, Duration::from_secs(20))?;
    seed_device_token(harness.data_dir(), "interop-device", "the-real-token")?;
    let public_key = host_public_key(harness.data_dir())?;
    let code = pairing_code(&endpoint, "a-wrong-token", &public_key);

    let output = harness.run_cli_with_env(
        &["status".to_string(), "--json".to_string()],
        &[("ORCA_PAIRING_CODE".to_string(), code.clone())],
    )?;
    let combined = output.combined();
    assert_ne!(output.exit_code(), Some(0), "the CLI should have failed");
    assert!(
        combined.contains("unauthorized")
            || combined.contains("rejected the pairing token")
            || combined.contains("4001"),
        "unexpected rejection output: {combined}"
    );
    // The token itself must never be echoed back.
    assert!(
        !combined.contains("a-wrong-token"),
        "output leaked the token"
    );
    Ok(())
}

/// The single-host TC-10: `orca-rs pair` mints the link, the stock CLI accepts
/// it, exchanges the ticket and then answers `status --json` from this runtime.
#[test]
fn stock_cli_saves_a_pairing_code_and_reconnects_with_the_exchanged_token() -> Result<()> {
    let mut harness = Harness::new()?;
    if !harness.cli_available() {
        eprintln!("skipping: {}", harness.cli().unavailable_reason());
        return Ok(());
    }

    let config = write_websocket_config(harness.data_dir())?;
    // Keep the runtime's own logging, so a failed run can print the log tail.
    let log_path = harness.data_dir().join("runtime.log");
    let log_file = std::fs::File::create(&log_path).context("create the runtime log")?;
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_orca-rs"));
    command.arg("serve").arg("--config").arg(&config);
    command.stdout(log_file.try_clone()?);
    command.stderr(log_file);
    harness.spawn_runtime(&mut command)?;
    let mut diagnostics = Tc10Diagnostics {
        data_dir: harness.data_dir().to_path_buf(),
        log_path: log_path.clone(),
        cli_outputs: Vec::new(),
        armed: true,
    };
    wait_for_websocket(&harness, Duration::from_secs(20))?;

    // `orca-rs pair` must go through the local socket, not write the registry.
    let mut pair = std::process::Command::new(env!("CARGO_BIN_EXE_orca-rs"));
    pair.arg("pair")
        .arg("--scope")
        .arg("runtime")
        .arg("--address")
        .arg("127.0.0.1");
    orca_conformance::cli::apply_isolated_env(&mut pair, harness.data_dir());
    let paired = pair.output().context("run orca-rs pair")?;
    let stdout = String::from_utf8_lossy(&paired.stdout);
    let stderr = String::from_utf8_lossy(&paired.stderr);
    assert!(
        paired.status.success(),
        "orca-rs pair failed: {stderr}\n{stdout}"
    );
    let code = stdout
        .lines()
        .find(|line| line.starts_with("orca://pair?code="))
        .with_context(|| format!("no pairing link in output: {stdout}"))?
        .to_owned();

    // The client has its own data folder, as on a second machine: sharing the
    // runtime's folder would make the CLI refuse the code as "this Orca
    // itself" (it recognises its own E2EE keypair).
    let client_dir = harness.data_dir().join("client");
    std::fs::create_dir_all(&client_dir)?;

    // The stock CLI validates the code, exchanges the ticket and stores the
    // resulting device token in the client's data folder.
    let add = run_stock_cli(
        &harness,
        &client_dir,
        &[
            "environment",
            "add",
            "--name",
            "tc10",
            "--pairing-code",
            &code,
        ],
    )?;
    diagnostics.record("orca environment add", &add.1);
    assert_eq!(add.0, Some(0), "environment add failed:\n{}", add.1);
    assert!(
        client_dir.join("orca-environments.json").exists(),
        "the CLI must store the environment inside its isolated data folder"
    );

    let status = run_stock_cli(
        &harness,
        &client_dir,
        &["--environment", "tc10", "status", "--json"],
    )?;
    diagnostics.record("orca --environment tc10 status", &status.1);
    assert_eq!(status.0, Some(0), "paired status failed:\n{}", status.1);
    let envelope: serde_json::Value = serde_json::from_str(&status.1)
        .with_context(|| format!("no JSON from the paired status:\n{}", status.1))?;
    let runtime = harness.runtime_file()?;
    assert_eq!(envelope["ok"], true, "{}", status.1);
    assert_eq!(
        envelope["result"]["runtime"]["runtimeId"].as_str(),
        Some(runtime.runtime_id.as_str()),
        "the CLI answered from the seeded runtime"
    );

    // The device really landed in the registry, and the ticket is gone.
    let mut devices = std::process::Command::new(env!("CARGO_BIN_EXE_orca-rs"));
    devices.arg("devices").arg("list");
    orca_conformance::cli::apply_isolated_env(&mut devices, harness.data_dir());
    let listed = devices.output().context("run orca-rs devices list")?;
    let listed = String::from_utf8_lossy(&listed.stdout);
    let active = listed
        .lines()
        .find(|line| line.contains("\tactive\t"))
        .with_context(|| format!("the exchanged device must be listed as active: {listed}"))?;
    let device_id = active
        .split('\t')
        .next()
        .context("a listed device has an id")?
        .to_owned();

    // TC-10b: revoke it and run the very same CLI command again. The registry
    // is re-read per authentication, so no restart is involved.
    let mut revoke = std::process::Command::new(env!("CARGO_BIN_EXE_orca-rs"));
    revoke.arg("devices").arg("revoke").arg(&device_id);
    orca_conformance::cli::apply_isolated_env(&mut revoke, harness.data_dir());
    let revoked = revoke.output().context("run orca-rs devices revoke")?;
    assert!(
        revoked.status.success(),
        "revoke failed: {}",
        String::from_utf8_lossy(&revoked.stderr)
    );

    let refused = run_stock_cli(
        &harness,
        &client_dir,
        &["--environment", "tc10", "status", "--json"],
    )?;
    diagnostics.record("orca --environment tc10 status (revoked)", &refused.1);
    assert_ne!(refused.0, Some(0), "a revoked device must be refused");
    assert!(
        refused.1.contains("rejected the pairing token")
            || refused.1.contains("unauthorized")
            || refused.1.contains("4001"),
        "unexpected refusal output: {}",
        refused.1
    );
    diagnostics.armed = false;
    Ok(())
}

/// Print everything needed to diagnose a TC-10 failure, including the stock
/// CLI's full output, a redacted registry (no token digests) and the runtime
/// log tail. Disarmed on success; runs on a panic and on an `Err` return.
struct Tc10Diagnostics {
    data_dir: std::path::PathBuf,
    log_path: std::path::PathBuf,
    cli_outputs: Vec<(String, String)>,
    armed: bool,
}

impl Tc10Diagnostics {
    fn record(&mut self, label: &str, output: &str) {
        self.cli_outputs.push((label.to_owned(), output.to_owned()));
    }
}

impl Drop for Tc10Diagnostics {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        eprintln!("\n===== OR-09 TC-10 diagnostics (the test failed) =====");
        for (label, output) in &self.cli_outputs {
            eprintln!("--- stock CLI: {label} ---\n{output}");
        }
        eprintln!("--- redacted device registry ---");
        match orca_runtime::pairing::DeviceRegistry::new(&self.data_dir).list() {
            Ok(devices) if devices.is_empty() => eprintln!("(empty)"),
            Ok(devices) => {
                for device in devices {
                    eprintln!(
                        "id={} name={:?} revoked={} pendingTicket={} ticketExpiresAt={:?} created={} lastSeen={:?} hasPublicKey={}",
                        device.device_id,
                        device.name,
                        device.is_revoked(),
                        device.is_ticket() && !device.ticket_expired(orca_runtime::time::now_millis()),
                        device.ticket_expires_at,
                        device.created_at,
                        device.last_seen_at,
                        device.public_key_b64.is_some(),
                    );
                }
            }
            Err(error) => eprintln!("(registry unreadable: {error})"),
        }
        eprintln!("--- runtime log tail ---");
        match std::fs::read_to_string(&self.log_path) {
            Ok(text) => {
                let mut lines = text.lines().rev().take(80).collect::<Vec<_>>();
                lines.reverse();
                for line in lines {
                    eprintln!("{line}");
                }
            }
            Err(error) => eprintln!("(no runtime log: {error})"),
        }
        eprintln!("===== end TC-10 diagnostics =====\n");
    }
}

/// D5: `orca-rs pair --scope mobile` is refused before it connects anywhere.
#[test]
fn orca_rs_refuses_mobile_scope() -> Result<()> {
    let harness = Harness::new()?;
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_orca-rs"));
    command.arg("pair").arg("--scope").arg("mobile");
    orca_conformance::cli::apply_isolated_env(&mut command, harness.data_dir());
    let output = command.output().context("run orca-rs pair")?;
    assert!(!output.status.success(), "mobile scope must fail");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("mobile pairing is not available"),
        "unexpected output: {combined}"
    );
    Ok(())
}

/// Run the installed stock CLI against a selected (isolated) client data folder.
fn run_stock_cli(
    harness: &Harness,
    data_dir: &Path,
    args: &[&str],
) -> Result<(Option<i32>, String)> {
    let cli = harness.cli();
    let mut command = std::process::Command::new(&cli.node);
    command.arg(&cli.js).args(args);
    command.current_dir(harness.cwd());
    orca_conformance::cli::apply_isolated_env(&mut command, data_dir);
    let output = command.output().context("run the stock orca CLI")?;
    let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));
    Ok((output.status.code(), combined))
}
