//! A tiny NDJSON client for the runtime's unix socket.
//!
//! The CLI is the runtime's local caller: it reads `orca-runtime.json`, connects
//! to the advertised socket and presents the file's `authToken`. It never talks
//! to `orca-devices.json` directly, so pairing and revocation always go through
//! the one process that owns the registry lock.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use orca_proto::RuntimeFile;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

const CALL_TIMEOUT: Duration = Duration::from_secs(15);

/// A connected local runtime.
pub struct Client {
    stream: BufReader<UnixStream>,
    token: String,
    next_id: u64,
}

impl Client {
    /// Connect to the runtime for the current data folder.
    pub async fn connect() -> Result<Self> {
        let config = orca_runtime::Config::load(None, None).context("resolve the data folder")?;
        let runtime_file = RuntimeFile::read(&config.data_dir).with_context(|| {
            format!(
                "no running orca-rs runtime in {} (is `orca-rs serve` running?)",
                config.data_dir.display()
            )
        })?;
        let endpoint = socket_endpoint(&runtime_file).with_context(|| {
            format!(
                "{} does not advertise a unix socket",
                RuntimeFile::path(&config.data_dir).display()
            )
        })?;
        let stream = UnixStream::connect(&endpoint)
            .await
            .with_context(|| format!("connect to {}", endpoint.display()))?;
        Ok(Self {
            stream: BufReader::new(stream),
            token: runtime_file.auth_token,
            next_id: 0,
        })
    }

    /// Call one method and return its `result`.
    pub async fn call(&mut self, method: &str, params: Option<Value>) -> Result<Value> {
        self.next_id = self.next_id.saturating_add(1);
        let id = format!("orca-rs-cli-{}", self.next_id);
        let mut request = json!({
            "id": id,
            "method": method,
            "authToken": self.token,
        });
        if let Some(params) = params {
            request["params"] = params;
        }
        let mut line = serde_json::to_string(&request).context("serialise the request")?;
        line.push('\n');
        tokio::time::timeout(
            CALL_TIMEOUT,
            self.stream.get_mut().write_all(line.as_bytes()),
        )
        .await
        .context("the runtime did not accept the request in time")?
        .context("write the request")?;

        loop {
            let mut reply = String::new();
            let read = tokio::time::timeout(CALL_TIMEOUT, self.stream.read_line(&mut reply))
                .await
                .context("the runtime did not answer in time")?
                .context("read the reply")?;
            if read == 0 {
                bail!("the runtime closed the connection before replying");
            }
            let value: Value =
                serde_json::from_str(&reply).context("the runtime sent an invalid reply")?;
            if value.get("_keepalive").is_some() {
                continue;
            }
            if value.get("id").and_then(Value::as_str) != Some(id.as_str()) {
                continue;
            }
            if value.get("ok").and_then(Value::as_bool) == Some(true) {
                return Ok(value.get("result").cloned().unwrap_or(Value::Null));
            }
            let code = value
                .pointer("/error/code")
                .and_then(Value::as_str)
                .unwrap_or("internal_error");
            let message = value
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("the runtime refused the request");
            bail!("{method} failed ({code}): {message}");
        }
    }
}

fn socket_endpoint(file: &RuntimeFile) -> Option<PathBuf> {
    file.transports
        .iter()
        .find(|transport| transport.kind == "unix")
        .map(|transport| PathBuf::from(&transport.endpoint))
}
