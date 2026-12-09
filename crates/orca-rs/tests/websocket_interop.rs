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
        "[websocket]\nbind = \"127.0.0.1\"\nport = 0\nrefuse_public = true\n",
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

/// Seed the file-backed device registry with one token.
fn seed_device_token(dir: &Path, device_id: &str, token: &str) -> Result<()> {
    let file = json!({
        "devices": [{
            "deviceId": device_id,
            "deviceToken": token,
        }],
    });
    std::fs::write(
        dir.join("orca-devices.json"),
        serde_json::to_vec_pretty(&file)?,
    )
    .context("seed orca-devices.json")?;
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
    // The runtime reads the device file per authentication, so seeding after
    // startup is the supported path (OR-09 will replace this with its registry).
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
