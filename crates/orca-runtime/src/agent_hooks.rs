//! The agent hook listener.
//!
//! Agents report status by running a small shell script that POSTs a JSON
//! payload to this runtime. The listener binds `127.0.0.1:0` on loopback only,
//! and every request must carry the per-session token in
//! `X-Orca-Agent-Hook-Token`. A token identifies exactly one session, so a hook
//! from one agent can never change another agent's status.
//!
//! The transport mirrors stock Orca's hook scripts: form-urlencoded fields
//! (`paneKey`, `launchToken`, `payload`, …) and the stock header name, so a
//! reused stock hook script keeps working.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use orca_store::agents::{self, AgentEventRow};
use serde_json::{json, Value};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use crate::time;

/// Longest request line plus headers this listener will read.
const MAX_HEADER_BYTES: usize = 16 * 1024;
/// Largest hook body this listener will read.
const MAX_BODY_BYTES: usize = 1024 * 1024;
/// How long one connection may stay silent before it is dropped. A hook POST is
/// tiny and immediate; a slow client must not hold a task and a descriptor.
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Most hook connections served at once. Hook scripts are local and short
/// lived, so this is only a guard against a local slowloris.
const MAX_CONNECTIONS: usize = 64;
/// Version string handed to hook scripts, mirroring stock Orca's shape.
pub const HOOK_VERSION: &str = "1.0.0";

/// One session a token may report for.
#[derive(Debug, Clone)]
struct Binding {
    session_id: String,
    pane_key: String,
}

/// The hook listener and the token table it authenticates against.
#[derive(Debug)]
pub struct AgentHooks {
    port: u16,
    data_dir: PathBuf,
    bindings: Arc<Mutex<HashMap<String, Binding>>>,
    connections: Arc<Semaphore>,
}

impl AgentHooks {
    /// Bind loopback on an ephemeral port and serve hook requests in the
    /// background. The port is fixed for the life of the process.
    pub async fn start(data_dir: PathBuf) -> Result<Arc<Self>> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .context("bind the agent hook listener")?;
        let port = listener
            .local_addr()
            .context("read the agent hook listener address")?
            .port();
        let hooks = Arc::new(Self {
            port,
            data_dir,
            bindings: Arc::new(Mutex::new(HashMap::new())),
            connections: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
        });
        let serving = hooks.clone();
        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((mut stream, _)) => {
                        let hooks = serving.clone();
                        let Ok(permit) = hooks.connections.clone().try_acquire_owned() else {
                            tokio::spawn(async move {
                                let _ = stream
                                    .write_all(
                                        b"HTTP/1.1 503 Service Unavailable\r\n\
                                          Content-Length: 0\r\nConnection: close\r\n\r\n",
                                    )
                                    .await;
                            });
                            continue;
                        };
                        tokio::spawn(async move {
                            let _permit = permit;
                            if let Err(error) = hooks.handle_connection(stream).await {
                                tracing::debug!(?error, "agent hook request ended with an error");
                            }
                        });
                    }
                    Err(error) => {
                        tracing::warn!(?error, "agent hook listener stopped accepting");
                        return;
                    }
                }
            }
        });
        Ok(hooks)
    }

    /// A listener-less value for contexts that never launch agents (unit tests).
    pub fn detached() -> Arc<Self> {
        Arc::new(Self {
            port: 0,
            data_dir: PathBuf::new(),
            bindings: Arc::new(Mutex::new(HashMap::new())),
            connections: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Allow `token` to report for `session_id`, bound to `pane_key`.
    pub fn register(&self, token: &str, session_id: &str, pane_key: &str) {
        if let Ok(mut bindings) = self.bindings.lock() {
            bindings.insert(
                token.to_owned(),
                Binding {
                    session_id: session_id.to_owned(),
                    pane_key: pane_key.to_owned(),
                },
            );
        }
    }

    pub fn unregister(&self, token: &str) {
        if let Ok(mut bindings) = self.bindings.lock() {
            bindings.remove(token);
        }
    }

    /// Re-register the tokens of sessions that outlived a runtime restart, and
    /// point their endpoint files at this process's port. A launched agent that
    /// kept running keeps reporting without being restarted.
    ///
    /// Sessions that ended (`done`) or whose terminal exited are skipped: their
    /// `SessionEnd`/exit already unregistered the token, and re-registering it
    /// here would undo that after every restart.
    pub fn restore(&self) {
        if self.port == 0 {
            return;
        }
        let Ok(store) = orca_store::Store::open_in(&self.data_dir) else {
            return;
        };
        let connection = store.connection();
        let Ok(sessions) = agents::list(connection, None, None) else {
            return;
        };
        for row in sessions {
            if matches!(row.status.as_str(), "done" | "exited") {
                continue;
            }
            let Ok(Some(terminal)) = orca_store::terminals::find(connection, &row.terminal_handle)
            else {
                continue;
            };
            self.register(&row.launch_token, &row.id, &terminal.pane_key);
            crate::agent_launch::refresh_endpoint(&self.data_dir, &row.id, self.port);
        }
    }

    async fn handle_connection(&self, mut stream: TcpStream) -> Result<()> {
        let request = match tokio::time::timeout(READ_TIMEOUT, read_request(&mut stream)).await {
            Ok(Ok(ReadOutcome::Request(request))) => request,
            Ok(Ok(ReadOutcome::TooLarge)) => {
                write_response(&mut stream, 413, "hook body is too large").await?;
                return Ok(());
            }
            Ok(Ok(ReadOutcome::Incomplete)) | Ok(Err(_)) | Err(_) => return Ok(()),
        };
        let response = self.dispatch(&request).await;
        match response {
            Ok(()) => write_response(&mut stream, 200, "{}").await?,
            Err(error) => {
                write_response(&mut stream, error.status, &error.message).await?;
            }
        }
        Ok(())
    }

    async fn dispatch(&self, request: &Request) -> std::result::Result<(), HookError> {
        if request.method != "POST" {
            return Err(HookError::bad_request("hook requests must be POST"));
        }
        if !request.path.starts_with("/hook/") {
            return Err(HookError::bad_request("unknown hook path"));
        }
        let token = request
            .header("x-orca-agent-hook-token")
            .ok_or_else(|| HookError::unauthorized("missing hook token"))?;
        let pane_key = request.form_field("paneKey").unwrap_or_default();
        let binding = self
            .binding_for(token, &pane_key)
            .ok_or_else(|| HookError::unauthorized("hook token does not match a session"))?;
        let payload = parse_payload(request);
        self.record(&binding, payload);
        Ok(())
    }

    /// Match a token in constant time, and require the pane key it was issued
    /// for. The caller cannot substitute another session's token because the
    /// comparison walks every binding without an early exit.
    fn binding_for(&self, token: &str, pane_key: &str) -> Option<Binding> {
        let bindings = self.bindings.lock().ok()?;
        let mut matched: Option<Binding> = None;
        for (candidate, binding) in bindings.iter() {
            let equal: bool = candidate.as_bytes().ct_eq(token.as_bytes()).into();
            if equal && (pane_key.is_empty() || binding.pane_key == pane_key) {
                matched = Some(binding.clone());
            }
        }
        matched
    }

    fn record(&self, binding: &Binding, payload: Value) {
        let Some(event) = event_name(&payload) else {
            tracing::debug!(session = %binding.session_id, "hook payload had no event name");
            return;
        };
        let Ok(store) = orca_store::Store::open_in(&self.data_dir) else {
            tracing::warn!(session = %binding.session_id, "could not open the store for a hook");
            return;
        };
        let connection = store.connection();
        let Some(row) = agents::find(connection, &binding.session_id).ok().flatten() else {
            return;
        };
        let now = time::now_millis();
        if let Some(status) = status_for_event(&event, &payload) {
            let _ = agents::set_status(connection, &row.id, status, now);
        }
        if let Some(provider) = payload_str(
            &payload,
            &["session_id", "sessionId", "provider_session_id"],
        ) {
            let transcript = payload_str(&payload, &["transcript_path", "transcriptPath"]);
            let _ =
                agents::set_provider(connection, &row.id, &provider, transcript.as_deref(), now);
        }
        let message = message_for_event(&event, &payload);
        if let Some((role, text)) = &message {
            if role == "assistant" {
                let _ = agents::set_last_assistant_message(connection, &row.id, Some(text), now);
            }
        }
        let session_ended = event == "sessionend";
        let event_row = AgentEventRow {
            event,
            role: message.as_ref().map(|(role, _)| role.clone()),
            text: message.map(|(_, text)| text),
            payload: payload.to_string(),
            created_at: now,
        };
        let _ = agents::append_event(connection, &row.id, &event_row);
        if session_ended {
            // The session is over; its token must not keep a way to report.
            self.unregister(&row.launch_token);
        }
    }
}

/// Write one JSON response and close the connection. A non-200 body carries the
/// error message, matching the hook listener's older single-response shape.
async fn write_response(stream: &mut TcpStream, status: u16, message: &str) -> Result<()> {
    let (reason, body) = match status {
        200 => ("OK", "{}".to_owned()),
        _ => ("Error", json!({ "error": message }).to_string()),
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}

#[derive(Debug)]
struct HookError {
    status: u16,
    message: String,
}

impl HookError {
    fn bad_request(message: &str) -> Self {
        Self {
            status: 400,
            message: message.to_owned(),
        }
    }

    fn unauthorized(message: &str) -> Self {
        Self {
            status: 401,
            message: message.to_owned(),
        }
    }
}

/// A parsed HTTP request, limited to what hook scripts send.
struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn form(&self) -> Vec<(String, String)> {
        let is_form = self
            .header("content-type")
            .is_some_and(|value| value.contains("application/x-www-form-urlencoded"));
        if !is_form {
            return Vec::new();
        }
        let text = String::from_utf8_lossy(&self.body);
        parse_form(&text)
    }

    fn form_field(&self, name: &str) -> Option<String> {
        self.form()
            .into_iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    }
}

/// What one read produced. `TooLarge` is a request whose declared body exceeds
/// [`MAX_BODY_BYTES`]: the listener refuses it with 413 instead of truncating
/// and parsing a partial payload.
enum ReadOutcome {
    Request(Request),
    TooLarge,
    Incomplete,
}

async fn read_request(stream: &mut TcpStream) -> Result<ReadOutcome> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(position) = find_subslice(&buffer, b"\r\n\r\n") {
            break position;
        }
        if buffer.len() > MAX_HEADER_BYTES {
            return Ok(ReadOutcome::Incomplete);
        }
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(ReadOutcome::Incomplete);
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let Some(request_line) = lines.next() else {
        return Ok(ReadOutcome::Incomplete);
    };
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let headers = lines
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            Some((key.trim().to_owned(), value.trim().to_owned()))
        })
        .collect::<Vec<_>>();

    let declared = headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    if declared > MAX_BODY_BYTES {
        return Ok(ReadOutcome::TooLarge);
    }
    let mut body = buffer[header_end + 4..].to_vec();
    if body.len() > MAX_BODY_BYTES {
        return Ok(ReadOutcome::TooLarge);
    }
    while body.len() < declared {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
        if body.len() > MAX_BODY_BYTES {
            return Ok(ReadOutcome::TooLarge);
        }
    }
    body.truncate(declared);
    Ok(ReadOutcome::Request(Request {
        method,
        path,
        headers,
        body,
    }))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Rebuild the payload JSON from a form body. The stock hook script sends a
/// `payload` field holding JSON; a JSON body is accepted as-is too.
fn parse_payload(request: &Request) -> Value {
    if let Some(payload) = request.form_field("payload") {
        if let Ok(value) = serde_json::from_str::<Value>(&payload) {
            return value;
        }
    }
    if request
        .header("content-type")
        .is_some_and(|value| value.contains("application/json"))
    {
        if let Ok(value) = serde_json::from_slice::<Value>(&request.body) {
            return value;
        }
    }
    let object = request
        .form()
        .into_iter()
        .map(|(key, value)| (key, Value::String(value)))
        .collect::<serde_json::Map<_, _>>();
    Value::Object(object)
}

/// `application/x-www-form-urlencoded` decoding, including `+` as space.
fn parse_form(body: &str) -> Vec<(String, String)> {
    body.split('&')
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            Some((percent_decode(key), percent_decode(value)))
        })
        .collect()
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' => {
                // Decode on bytes: a `%` followed by a multibyte character must
                // not slice a `str` at a non-boundary.
                let hex = bytes.get(index + 1..index + 3);
                match hex.and_then(|pair| {
                    let text = std::str::from_utf8(pair).ok()?;
                    u8::from_str_radix(text, 16).ok()
                }) {
                    Some(byte) => {
                        out.push(byte);
                        index += 3;
                    }
                    None => {
                        out.push(bytes[index]);
                        index += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The event name a payload carries, normalised to `snake_case`.
pub fn event_name(payload: &Value) -> Option<String> {
    payload_str(
        payload,
        &[
            "hook_event_name",
            "hookEventName",
            "event_name",
            "eventName",
            "event",
            "type",
        ],
    )
    .map(|value| normalize_event(&value))
}

/// Stock Claude sends `UserPromptSubmit`, codex and our own plugin send
/// `user_prompt_submit`; both become the same case-free key.
fn normalize_event(value: &str) -> String {
    value
        .trim()
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// A status a hook event implies, or `None` when it says nothing about status.
pub fn status_for_event(event: &str, payload: &Value) -> Option<&'static str> {
    match event {
        "sessionstart" | "start" | "agentstart" => Some("idle"),
        "userpromptsubmit" | "prompt" | "promptsubmit" => Some("working"),
        "pretooluse" | "posttooluse" | "posttoolusefailure" | "tool" | "toolcall"
        | "toolresult" | "subagentstart" | "subagentstop" | "turnstart" => Some("working"),
        "permissionrequest" | "elicitation" | "notification" | "needsinput" => Some("waiting"),
        "stop" | "stopfailure" | "turnend" | "idle" | "agentturncomplete" => {
            let done = payload_str(payload, &["status", "state"])
                .is_some_and(|value| value.eq_ignore_ascii_case("done"));
            Some(if done { "done" } else { "idle" })
        }
        "sessionend" | "interrupt" | "exit" | "agentend" => Some("done"),
        _ => None,
    }
}

/// The message text an event carries, as `(role, text)`.
pub fn message_for_event(event: &str, payload: &Value) -> Option<(String, String)> {
    match event {
        "userpromptsubmit" | "prompt" | "promptsubmit" => payload_str(
            payload,
            &["prompt", "user_prompt", "userPrompt", "message", "text"],
        )
        .map(|text| ("user".to_owned(), text)),
        "stop" | "stopfailure" | "turnend" | "agentturncomplete" => payload_str(
            payload,
            &[
                "last_assistant_message",
                "last-assistant-message",
                "lastAssistantMessage",
                "assistant_message",
                "response",
                "text",
            ],
        )
        .map(|text| ("assistant".to_owned(), text)),
        _ => None,
    }
}

fn payload_str(payload: &Value, keys: &[&str]) -> Option<String> {
    let object = payload.as_object()?;
    for key in keys {
        if let Some(Value::String(value)) = object.get(*key) {
            if !value.is_empty() {
                return Some(value.clone());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_and_codex_event_names_map_to_status() {
        assert_eq!(status_for_event("sessionstart", &json!({})), Some("idle"));
        assert_eq!(status_for_event("pretooluse", &json!({})), Some("working"));
        assert_eq!(
            status_for_event("permissionrequest", &json!({})),
            Some("waiting")
        );
        assert_eq!(status_for_event("stop", &json!({})), Some("idle"));
        assert_eq!(
            status_for_event("stop", &json!({ "status": "done" })),
            Some("done")
        );
        assert_eq!(status_for_event("postcompact", &json!({})), None);
    }

    #[test]
    fn event_names_are_normalised_from_stock_shapes() {
        assert_eq!(
            event_name(&json!({ "hook_event_name": "UserPromptSubmit" })).as_deref(),
            Some("userpromptsubmit")
        );
        assert_eq!(
            event_name(&json!({ "hook_event_name": "user-prompt-submit" })).as_deref(),
            Some("userpromptsubmit")
        );
        assert_eq!(
            event_name(&json!({ "event": "agent-turn-complete" })).as_deref(),
            Some("agentturncomplete")
        );
    }

    #[test]
    fn event_name_normalisation_ignores_separators() {
        assert_eq!(normalize_event("SessionStart"), "sessionstart");
        assert_eq!(normalize_event("session_start"), "sessionstart");
    }

    #[test]
    fn a_prompt_and_a_reply_become_messages() {
        let prompt = json!({ "hook_event_name": "UserPromptSubmit", "prompt": "hello" });
        let event = event_name(&prompt).expect("event name");
        assert_eq!(
            message_for_event(&event, &prompt),
            Some(("user".to_owned(), "hello".to_owned()))
        );
        let stop = json!({ "last_assistant_message": "done it" });
        assert_eq!(
            message_for_event("stop", &stop),
            Some(("assistant".to_owned(), "done it".to_owned()))
        );
    }

    #[test]
    fn form_decoding_handles_plus_and_percent() {
        assert_eq!(percent_decode("a+b%20c"), "a b c");
        assert_eq!(
            parse_form("paneKey=pk1&payload=%7B%22a%22%3A1%7D"),
            vec![
                ("paneKey".to_owned(), "pk1".to_owned()),
                ("payload".to_owned(), "{\"a\":1}".to_owned()),
            ]
        );
    }

    #[test]
    fn form_decoding_does_not_panic_on_a_multibyte_after_percent() {
        // The old code sliced `&value[i + 1..i + 3]` on a `str`; the euro sign is
        // three bytes, so that slice was not a char boundary.
        assert_eq!(percent_decode("%€"), "%€");
        assert_eq!(percent_decode("a%€b=1"), "a%€b=1");
        assert_eq!(percent_decode("%"), "%");
        assert_eq!(percent_decode("%4"), "%4");
    }

    #[test]
    fn a_wrong_token_never_matches() {
        let hooks = AgentHooks::detached();
        hooks.register("token-a", "s1", "pk1");
        assert!(hooks.binding_for("token-a", "pk1").is_some());
        assert!(hooks.binding_for("token-b", "pk1").is_none());
        assert!(hooks.binding_for("token-a", "pk2").is_none());
    }

    // -----------------------------------------------------------------------
    // Listener caps: 64 connections, 1 MiB body, 16 KiB header, read timeout
    // -----------------------------------------------------------------------

    /// Serve one connection over loopback and return what the server side read.
    /// The writer keeps the socket open so a partial request can be read.
    async fn request_from_bytes(bytes: Vec<u8>) -> ReadOutcome {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
        let address = listener.local_addr().expect("address");
        let writer = tokio::spawn(async move {
            if let Ok(mut stream) = TcpStream::connect(address).await {
                let _ = stream.write_all(&bytes).await;
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        });
        let (mut stream, _) = listener.accept().await.expect("accept");
        let outcome = read_request(&mut stream).await.expect("read a request");
        writer.abort();
        outcome
    }

    #[tokio::test]
    async fn an_oversized_header_block_is_refused() {
        let mut bytes = b"GET /hook/claude HTTP/1.1\r\n".to_vec();
        for _ in 0..2_000 {
            bytes.extend_from_slice(b"X-Filler: 0123456789abcdef\r\n");
        }
        assert!(
            bytes.len() > MAX_HEADER_BYTES,
            "the test must exceed the header cap"
        );
        // No `\r\n\r\n`: the listener must stop at its header cap, not read on.
        assert!(matches!(
            request_from_bytes(bytes).await,
            ReadOutcome::Incomplete
        ));
    }

    #[tokio::test]
    async fn a_declared_body_larger_than_one_mebibyte_is_refused() {
        let bytes = format!(
            "POST /hook/claude HTTP/1.1\r\nHost: x\r\n\
             Content-Type: application/x-www-form-urlencoded\r\n\
             Content-Length: {}\r\n\r\n",
            MAX_BODY_BYTES * 2
        )
        .into_bytes();
        assert!(matches!(
            request_from_bytes(bytes).await,
            ReadOutcome::TooLarge
        ));
    }

    #[tokio::test]
    async fn an_oversized_hook_body_gets_a_413_response() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hooks = AgentHooks::start(dir.path().to_path_buf())
            .await
            .expect("start the listener");
        let address = (std::net::Ipv4Addr::LOCALHOST, hooks.port());
        let mut stream = TcpStream::connect(address).await.expect("connect");
        let head = format!(
            "POST /hook/claude HTTP/1.1\r\nHost: x\r\n\
             Content-Type: application/x-www-form-urlencoded\r\n\
             Content-Length: {}\r\n\r\n",
            MAX_BODY_BYTES + 1
        );
        stream
            .write_all(head.as_bytes())
            .await
            .expect("write the head");
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut response))
            .await
            .expect("a response before the read timeout")
            .expect("read the refusal");
        let response = String::from_utf8_lossy(&response);
        assert!(
            response.starts_with("HTTP/1.1 413"),
            "an oversized body must be refused, not truncated: {response}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_listener_refuses_more_than_its_connection_cap() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hooks = AgentHooks::start(dir.path().to_path_buf())
            .await
            .expect("start the listener");
        let address = (std::net::Ipv4Addr::LOCALHOST, hooks.port());
        let mut held = Vec::new();
        for _ in 0..MAX_CONNECTIONS {
            held.push(TcpStream::connect(address).await.expect("connect"));
        }
        // Let the accept loop take a permit for each held connection.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut extra = TcpStream::connect(address).await.expect("connect one more");
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), extra.read_to_end(&mut response))
            .await
            .expect("a response before the read timeout")
            .expect("read the refusal");
        assert!(
            String::from_utf8_lossy(&response).contains("503 Service Unavailable"),
            "the 65th connection must be refused: {}",
            String::from_utf8_lossy(&response)
        );
        drop(held);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_silent_connection_is_dropped_at_the_read_timeout() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hooks = AgentHooks::start(dir.path().to_path_buf())
            .await
            .expect("start the listener");
        let address = (std::net::Ipv4Addr::LOCALHOST, hooks.port());
        let mut stream = TcpStream::connect(address).await.expect("connect");
        let mut buffer = [0u8; 16];
        let read = tokio::time::timeout(
            READ_TIMEOUT + Duration::from_secs(5),
            stream.read(&mut buffer),
        )
        .await
        .expect("the listener must close the connection")
        .expect("read");
        assert_eq!(read, 0, "the listener closes a silent connection");
    }
}
