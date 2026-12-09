//! A scripted, in-process stand-in for the orca-rs runtime.
//!
//! It speaks the same local transport the stock CLI uses: a unix socket, one
//! NDJSON request per connection, `status.get` answered from the script, and an
//! auth check on every frame.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use serde_json::{json, Value};

use crate::runtime_file::{RuntimeFile, Transport};

/// One scripted answer: either `{"result": ...}` or `{"error": {...}}`.
#[derive(Debug, Clone)]
pub struct ResponseBody {
    pub result: Option<Value>,
    pub error: Option<Value>,
}

impl ResponseBody {
    pub fn result(value: Value) -> Self {
        Self {
            result: Some(value),
            error: None,
        }
    }

    pub fn error(code: &str, message: &str) -> Self {
        Self {
            result: None,
            error: Some(json!({ "code": code, "message": message })),
        }
    }

    pub fn from_json(value: &Value) -> Self {
        if let Some(error) = value.get("error") {
            Self {
                result: None,
                error: Some(error.clone()),
            }
        } else {
            Self {
                result: Some(value.get("result").cloned().unwrap_or(Value::Null)),
                error: None,
            }
        }
    }

    /// Serialise back to the `{"result": ...}` / `{"error": ...}` fixture form.
    pub fn to_json(&self) -> Value {
        match (&self.result, &self.error) {
            (Some(result), _) => json!({ "result": result }),
            (None, Some(error)) => json!({ "error": error }),
            (None, None) => json!({ "result": {} }),
        }
    }
}

/// Method name → scripted answer.
#[derive(Debug, Clone, Default)]
pub struct Script {
    responses: BTreeMap<String, ResponseBody>,
}

impl Script {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&mut self, method: impl Into<String>, body: ResponseBody) {
        self.responses.insert(method.into(), body);
    }

    pub fn get(&self, method: &str) -> Option<&ResponseBody> {
        self.responses.get(method)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &ResponseBody)> {
        self.responses.iter()
    }
}

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub frame: Value,
}

struct Shared {
    runtime_id: String,
    auth_token: String,
    data_dir: String,
    script: Script,
    recorded: Mutex<Vec<RecordedRequest>>,
}

pub struct StubRuntime {
    socket_path: PathBuf,
    shared: Arc<Shared>,
    shutdown: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl StubRuntime {
    /// Bind a socket under `data_dir`, write `orca-runtime.json`, and start
    /// serving in a background thread.
    pub fn start(data_dir: &Path, script: Script) -> std::io::Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        let socket_path = data_dir.join("s.sock");
        // A stale socket from an earlier failed run is the only thing worth
        // clearing; the directory itself is a fresh temp dir.
        if socket_path.exists() {
            let _ = std::fs::remove_file(&socket_path);
        }

        let runtime_id = "rt-conformance-0001".to_owned();
        let auth_token = "tok-conformance-0001".to_owned();
        let shared = Arc::new(Shared {
            runtime_id: runtime_id.clone(),
            auth_token: auth_token.clone(),
            data_dir: data_dir.to_string_lossy().into_owned(),
            script,
            recorded: Mutex::new(Vec::new()),
        });

        let listener = UnixListener::bind(&socket_path)?;
        let runtime = RuntimeFile {
            runtime_id,
            pid: std::process::id(),
            transports: vec![Transport {
                kind: "unix".into(),
                endpoint: socket_path.to_string_lossy().into_owned(),
            }],
            auth_token,
            started_at: "2026-01-01T00:00:00.000Z".into(),
        };
        runtime.write(data_dir)?;

        let shutdown = Arc::new(AtomicBool::new(false));
        let accept = {
            let shared = Arc::clone(&shared);
            let shutdown = Arc::clone(&shutdown);
            listener.set_nonblocking(true)?;
            std::thread::spawn(move || loop {
                if shutdown.load(Ordering::Relaxed) {
                    break;
                }
                match listener.accept() {
                    Ok((stream, _)) => {
                        let shared = Arc::clone(&shared);
                        std::thread::spawn(move || serve_connection(stream, &shared));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            })
        };

        Ok(Self {
            socket_path,
            shared,
            shutdown,
            accept: Some(accept),
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Requests the CLI has sent so far, oldest first.
    pub fn recorded(&self) -> Vec<RecordedRequest> {
        lock(&self.shared.recorded).clone()
    }
}

impl Drop for StubRuntime {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(handle) = self.accept.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

fn serve_connection(stream: UnixStream, shared: &Shared) {
    let reader = match stream.try_clone() {
        Ok(clone) => BufReader::new(clone),
        Err(_) => return,
    };
    let mut writer = stream;

    for line in reader.lines() {
        let Ok(line) = line else { return };
        if line.trim().is_empty() {
            continue;
        }

        // The checks below, their order and their messages mirror
        // `parseAndAuth` in orcad-server.js, so a CLI that validates error
        // strings behaves the same against the stub as against orcad.
        let Ok(frame) = serde_json::from_str::<Value>(&line) else {
            let reply = error_frame(shared, "unknown", "bad_request", "Invalid JSON request");
            let _ = write_frame(&mut writer, &reply);
            continue;
        };

        let Some(id) = frame
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
        else {
            let reply = error_frame(shared, "unknown", "bad_request", "Missing request id");
            let _ = write_frame(&mut writer, &reply);
            continue;
        };

        let method = frame
            .get("method")
            .and_then(Value::as_str)
            .filter(|method| !method.is_empty())
            .map(str::to_owned);
        let Some(method) = method else {
            let reply = error_frame(shared, &id, "bad_request", "Missing RPC method");
            let _ = write_frame(&mut writer, &reply);
            continue;
        };

        match frame.get("authToken").and_then(Value::as_str) {
            None | Some("") => {
                let reply = error_frame(shared, &id, "unauthorized", "Missing auth token");
                let _ = write_frame(&mut writer, &reply);
                // TC-02 requires the connection to be closed after refusing
                // credentials. This is the one place the stub is stricter than
                // orcad, which replies and keeps the socket open.
                return;
            }
            Some(token) if token == shared.auth_token => {}
            Some(_) => {
                let reply = error_frame(shared, &id, "unauthorized", "Invalid auth token");
                let _ = write_frame(&mut writer, &reply);
                return;
            }
        }

        lock(&shared.recorded).push(RecordedRequest {
            method: method.clone(),
            frame: frame.clone(),
        });

        let reply = match shared.script.get(&method) {
            Some(body) => body_frame(shared, &method, &id, body),
            None => body_frame(shared, &method, &id, &ResponseBody::result(json!({}))),
        };
        if write_frame(&mut writer, &reply).is_err() {
            return;
        }
    }
}

fn body_frame(shared: &Shared, method: &str, id: &str, body: &ResponseBody) -> Value {
    let meta = json!({ "runtimeId": shared.runtime_id });
    match (&body.result, &body.error) {
        (Some(result), _) => {
            let mut result = substitute(result, &shared.data_dir);
            if method == "status.get" {
                // The runtime id is the identity of this dummy process, never a
                // fixture value.
                if let Value::Object(map) = &mut result {
                    map.insert("runtimeId".into(), Value::String(shared.runtime_id.clone()));
                }
            }
            json!({ "id": id, "ok": true, "result": result, "_meta": meta })
        }
        (None, Some(error)) => {
            let error = substitute(error, &shared.data_dir);
            json!({ "id": id, "ok": false, "error": error, "_meta": meta })
        }
        (None, None) => json!({ "id": id, "ok": true, "result": {}, "_meta": meta }),
    }
}

/// An error frame in the shape `buildError` produces: `_meta.runtimeId` is
/// always set, even when the credentials were refused.
fn error_frame(shared: &Shared, id: &str, code: &str, message: &str) -> Value {
    json!({
        "id": id,
        "ok": false,
        "error": { "code": code, "message": message },
        "_meta": { "runtimeId": shared.runtime_id }
    })
}

/// Lock a mutex, recovering the data if a previous holder panicked.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write_frame(writer: &mut UnixStream, frame: &Value) -> std::io::Result<()> {
    writer.write_all(frame.to_string().as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()
}

/// Replace the `$DATA` placeholder used in fixtures with the live data dir.
fn substitute(value: &Value, data_dir: &str) -> Value {
    match value {
        Value::String(text) if text.contains("$DATA") => {
            Value::String(text.replace("$DATA", data_dir))
        }
        Value::Array(items) => {
            Value::Array(items.iter().map(|v| substitute(v, data_dir)).collect())
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), substitute(v, data_dir)))
                .collect(),
        ),
        other => other.clone(),
    }
}
