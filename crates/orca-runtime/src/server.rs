//! The unix-socket NDJSON server.
//!
//! One connection carries one request (the CLI's habit), but the frame rules in
//! matrix §3 mean a refused bad frame keeps the connection open, so the loop
//! serves frames until EOF or a fatal auth/size failure.

use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use orca_proto::{codes, envelope::keepalive_frame, Response, RpcError};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::time::{interval_at, Instant, MissedTickBehavior};

use crate::auth::token_matches;
use crate::frame::{self, ParsedFrame};
use crate::registry::{CallContext, HandlerFuture, Registry};

/// Everything a handler and every reply needs to know about this process.
#[derive(Debug, Clone)]
pub struct RuntimeInfo {
    pub runtime_id: String,
    pub auth_token: String,
    pub machine_name: String,
    pub app_version: String,
    pub capabilities: Vec<String>,
}

/// Transport-level limits.
#[derive(Debug, Clone, Copy)]
pub struct ServerConfig {
    pub keepalive_interval: Duration,
    pub max_request_bytes: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            keepalive_interval: Duration::from_secs(crate::config::DEFAULT_KEEPALIVE_SECONDS),
            max_request_bytes: crate::config::DEFAULT_MAX_REQUEST_BYTES,
        }
    }
}

struct Shared {
    info: RuntimeInfo,
    registry: Registry,
    config: ServerConfig,
}

pub struct Server {
    shared: Arc<Shared>,
}

impl Server {
    pub fn new(info: RuntimeInfo, registry: Registry, config: ServerConfig) -> Self {
        Self {
            shared: Arc::new(Shared {
                info,
                registry,
                config,
            }),
        }
    }

    /// Accept connections until `shutdown` resolves.
    pub async fn serve<S>(&self, listener: UnixListener, shutdown: S) -> io::Result<()>
    where
        S: Future<Output = ()>,
    {
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                biased;
                () = &mut shutdown => return Ok(()),
                accepted = listener.accept() => match accepted {
                    Ok((stream, _peer)) => {
                        let shared = Arc::clone(&self.shared);
                        tokio::spawn(async move { handle_connection(stream, shared).await });
                    }
                    Err(error) if is_transient(&error) => continue,
                    Err(error) => return Err(error),
                },
            }
        }
    }
}

fn is_transient(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock
            | io::ErrorKind::Interrupted
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

async fn handle_connection(stream: UnixStream, shared: Arc<Shared>) {
    let (read_half, mut writer) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    loop {
        match read_frame(&mut reader, shared.config.max_request_bytes).await {
            Ok(FrameRead::Eof) | Err(_) => return,
            Ok(FrameRead::TooLarge) => {
                let reply = Response::failure(
                    frame::UNKNOWN_ID,
                    RpcError::new(codes::REQUEST_TOO_LARGE, frame::REQUEST_TOO_LARGE),
                    &shared.info.runtime_id,
                );
                let _ = write_response(&mut writer, &reply).await;
                return;
            }
            Ok(FrameRead::Line(line)) => {
                if line.iter().all(|byte| byte.is_ascii_whitespace()) {
                    continue;
                }
                if handle_line(&shared, &line, &mut writer).await == Flow::Close {
                    return;
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    Continue,
    Close,
}

async fn handle_line(shared: &Shared, line: &[u8], writer: &mut OwnedWriteHalf) -> Flow {
    match frame::parse_frame(line) {
        ParsedFrame::Reject { id, error } => {
            let reply = Response::failure(id, error, &shared.info.runtime_id);
            if write_response(writer, &reply).await.is_err() {
                return Flow::Close;
            }
            Flow::Continue
        }
        ParsedFrame::Request(request) => {
            match request.auth_token.as_deref() {
                None | Some("") => {
                    return refuse(writer, shared, &request.id, frame::MISSING_TOKEN).await
                }
                Some(token) if !token_matches(&shared.info.auth_token, token) => {
                    return refuse(writer, shared, &request.id, frame::INVALID_TOKEN).await
                }
                Some(_) => {}
            }

            let envelope = crate::registry::OrchestrationEnvelope::from_extra(&request.extra);
            let caller = CallContext::local().with_orchestration(envelope);
            let Some(handler) = shared
                .registry
                .call_from(&caller, &request.method, request.params)
            else {
                // The CLI treats `method_not_found` as "feature absent" (matrix
                // §4.1), so an unimplemented family is a clean refusal, never a
                // hang or a panic.
                let error = RpcError::new(
                    codes::METHOD_NOT_FOUND,
                    format!("Method {} is not supported by orca-rs", request.method),
                );
                let reply = Response::failure(request.id, error, &shared.info.runtime_id);
                return match write_response(writer, &reply).await {
                    Ok(()) => Flow::Continue,
                    Err(_) => Flow::Close,
                };
            };

            match call_with_keepalive(handler, writer, shared.config.keepalive_interval).await {
                CallOutcome::Lost => Flow::Close,
                CallOutcome::Done(Ok(result)) => {
                    let reply = Response::success(request.id, result, &shared.info.runtime_id);
                    match write_response(writer, &reply).await {
                        Ok(()) => Flow::Continue,
                        Err(_) => Flow::Close,
                    }
                }
                CallOutcome::Done(Err(error)) => {
                    let reply = Response::failure(request.id, error, &shared.info.runtime_id);
                    match write_response(writer, &reply).await {
                        Ok(()) => Flow::Continue,
                        Err(_) => Flow::Close,
                    }
                }
            }
        }
    }
}

/// Reply `unauthorized` and drop the connection (the TC-02 divergence).
async fn refuse(writer: &mut OwnedWriteHalf, shared: &Shared, id: &str, message: &str) -> Flow {
    let reply = Response::failure(
        id,
        RpcError::new(codes::UNAUTHORIZED, message),
        &shared.info.runtime_id,
    );
    let _ = write_response(writer, &reply).await;
    Flow::Close
}

enum CallOutcome {
    Done(Result<Value, RpcError>),
    Lost,
}

/// Await a handler, writing a keepalive line on every tick until it finishes.
///
/// The handler runs in its own task so a panicking method becomes an
/// `internal_error` reply instead of taking the connection down.
async fn call_with_keepalive(
    future: HandlerFuture,
    writer: &mut OwnedWriteHalf,
    interval: Duration,
) -> CallOutcome {
    let mut task = tokio::spawn(future);
    let mut ticker = interval_at(Instant::now() + interval, interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            joined = &mut task => {
                let result = match joined {
                    Ok(result) => result,
                    Err(_) => Err(RpcError::new(codes::INTERNAL_ERROR, frame::INTERNAL_FAILURE)),
                };
                return CallOutcome::Done(result);
            }
            _ = ticker.tick() => {
                let keepalive = keepalive_frame();
                if write_json(writer, &keepalive).await.is_err() {
                    task.abort();
                    return CallOutcome::Lost;
                }
            }
        }
    }
}

enum FrameRead {
    Line(Vec<u8>),
    TooLarge,
    Eof,
}

/// Read one newline-terminated frame without buffering more than `cap` bytes.
async fn read_frame<R>(reader: &mut R, cap: usize) -> io::Result<FrameRead>
where
    R: AsyncBufRead + Unpin,
{
    let mut buffer = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(if buffer.is_empty() {
                FrameRead::Eof
            } else {
                FrameRead::Line(buffer)
            });
        }
        if let Some(newline) = available.iter().position(|byte| *byte == b'\n') {
            if buffer.len() + newline > cap {
                return Ok(FrameRead::TooLarge);
            }
            buffer.extend_from_slice(&available[..newline]);
            reader.consume(newline + 1);
            return Ok(FrameRead::Line(buffer));
        }
        let taken = available.len();
        if buffer.len() + taken > cap {
            return Ok(FrameRead::TooLarge);
        }
        buffer.extend_from_slice(available);
        reader.consume(taken);
    }
}

async fn write_json(writer: &mut OwnedWriteHalf, value: &Value) -> io::Result<()> {
    write_line(writer, &value.to_string()).await
}

async fn write_response(writer: &mut OwnedWriteHalf, response: &Response) -> io::Result<()> {
    write_line(writer, &response.to_line()).await
}

async fn write_line(writer: &mut OwnedWriteHalf, line: &str) -> io::Result<()> {
    writer.write_all(line.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::json;
    use tokio::io::AsyncWriteExt;
    use tokio::net::unix::OwnedReadHalf;

    use super::*;
    use crate::registry::HandlerContext;

    struct TestServer {
        _dir: tempfile::TempDir,
        socket: PathBuf,
        task: tokio::task::JoinHandle<io::Result<()>>,
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn start(registry: Registry, info: RuntimeInfo, config: ServerConfig) -> TestServer {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("s.sock");
        let listener = UnixListener::bind(&socket).expect("bind test socket");
        let server = Server::new(info, registry, config);
        let task =
            tokio::spawn(async move { server.serve(listener, std::future::pending::<()>()).await });
        TestServer {
            _dir: dir,
            socket,
            task,
        }
    }

    fn info(token: &str) -> RuntimeInfo {
        RuntimeInfo {
            runtime_id: "rt-test".into(),
            auth_token: token.into(),
            machine_name: "testhost".into(),
            app_version: orca_proto::APP_VERSION.into(),
            capabilities: Vec::new(),
        }
    }

    fn builtin_registry(info: &RuntimeInfo) -> Registry {
        // These server tests only exercise transport methods such as
        // `status.get`; handlers that need the store are not called, so a
        // stable path is enough for the context.
        let data_dir = std::env::temp_dir().join("orca-rs-server-tests");
        Registry::with_builtin(&HandlerContext {
            runtime_id: info.runtime_id.clone(),
            machine_name: info.machine_name.clone(),
            app_version: info.app_version.clone(),
            capabilities: info.capabilities.clone(),
            workspaces_dir: data_dir.join("workspaces"),
            hooks: crate::agent_hooks::AgentHooks::detached(),
            orchestration: std::sync::Arc::new(crate::orchestration::Hub::new()),
            ptyd_systemd_scope: false,
            data_dir,
        })
    }

    async fn connect(server: &TestServer) -> (BufReader<OwnedReadHalf>, OwnedWriteHalf) {
        let stream = UnixStream::connect(&server.socket).await.expect("connect");
        let (read, write) = stream.into_split();
        (BufReader::new(read), write)
    }

    async fn send(writer: &mut OwnedWriteHalf, value: &Value) {
        writer
            .write_all(value.to_string().as_bytes())
            .await
            .expect("write request");
        writer.write_all(b"\n").await.expect("write newline");
        writer.flush().await.expect("flush request");
    }

    async fn read_value(reader: &mut BufReader<OwnedReadHalf>) -> Option<Value> {
        let mut line = String::new();
        let read = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("reply timeout");
        match read {
            Ok(0) => None,
            Ok(_) => Some(serde_json::from_str(line.trim()).expect("reply is JSON")),
            Err(error) => panic!("read reply: {error}"),
        }
    }

    #[tokio::test]
    async fn status_get_reports_the_runtime_identity() {
        let server_info = info("secret");
        let server = start(
            builtin_registry(&server_info),
            server_info.clone(),
            ServerConfig::default(),
        )
        .await;
        let (mut reader, mut writer) = connect(&server).await;
        send(
            &mut writer,
            &json!({"id": "s1", "authToken": "secret", "method": "status.get"}),
        )
        .await;

        let reply = read_value(&mut reader).await.expect("status reply");
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["result"]["runtimeId"], "rt-test");
        assert_eq!(reply["result"]["graphStatus"], "ready");
        assert_eq!(reply["result"]["runtimeProtocolVersion"], 3);
        assert_eq!(reply["result"]["minCompatibleRuntimeClientVersion"], 2);
        assert_eq!(reply["result"]["appVersion"], "1.4.279");
        assert_eq!(reply["result"]["machineName"], "testhost");
        assert_eq!(reply["result"]["capabilities"], json!([]));
        assert_eq!(reply["_meta"]["runtimeId"], "rt-test");
    }

    #[tokio::test]
    async fn unknown_methods_get_method_not_found_and_the_connection_stays_usable() {
        let server_info = info("secret");
        let server = start(
            builtin_registry(&server_info),
            server_info.clone(),
            ServerConfig::default(),
        )
        .await;
        let (mut reader, mut writer) = connect(&server).await;

        send(
            &mut writer,
            &json!({"id": "u1", "authToken": "secret", "method": "terminal.split"}),
        )
        .await;
        let reply = read_value(&mut reader).await.expect("error reply");
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["error"]["code"], "method_not_found");
        assert!(reply["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("not supported by orca-rs")));
        assert_eq!(reply["_meta"]["runtimeId"], "rt-test");

        // A second frame on the same connection is still served.
        send(
            &mut writer,
            &json!({"id": "u2", "authToken": "secret", "method": "status.get"}),
        )
        .await;
        assert_eq!(read_value(&mut reader).await.expect("status")["ok"], true);
    }

    #[tokio::test]
    async fn bad_frames_are_rejected_in_the_documented_order_and_keep_the_connection() {
        let server_info = info("secret");
        let server = start(
            builtin_registry(&server_info),
            server_info.clone(),
            ServerConfig::default(),
        )
        .await;
        let (mut reader, mut writer) = connect(&server).await;

        writer.write_all(b"{oops\n").await.expect("write");
        let reply = read_value(&mut reader).await.expect("bad json reply");
        assert_eq!(reply["id"], "unknown");
        assert_eq!(reply["error"]["code"], "bad_request");
        assert_eq!(reply["error"]["message"], "Invalid JSON request");

        send(&mut writer, &json!({"method": "status.get"})).await;
        let reply = read_value(&mut reader).await.expect("missing id reply");
        assert_eq!(reply["id"], "unknown");
        assert_eq!(reply["error"]["message"], "Missing request id");

        send(&mut writer, &json!({"id": "n1", "authToken": "secret"})).await;
        let reply = read_value(&mut reader).await.expect("missing method reply");
        assert_eq!(reply["id"], "n1");
        assert_eq!(reply["error"]["message"], "Missing RPC method");

        // The connection survived all three.
        send(
            &mut writer,
            &json!({"id": "n2", "authToken": "secret", "method": "status.get"}),
        )
        .await;
        assert_eq!(read_value(&mut reader).await.expect("status")["ok"], true);
    }

    #[tokio::test]
    async fn missing_and_wrong_tokens_are_refused_and_close_the_connection() {
        for (frame, expected) in [
            (
                json!({"id": "a1", "method": "status.get"}),
                "Missing auth token",
            ),
            (
                json!({"id": "a2", "authToken": "", "method": "status.get"}),
                "Missing auth token",
            ),
            (
                json!({"id": "a3", "authToken": "wrong", "method": "status.get"}),
                "Invalid auth token",
            ),
        ] {
            let server_info = info("secret");
            let server = start(
                builtin_registry(&server_info),
                server_info.clone(),
                ServerConfig::default(),
            )
            .await;
            let (mut reader, mut writer) = connect(&server).await;
            send(&mut writer, &frame).await;

            let reply = read_value(&mut reader).await.expect("unauthorized reply");
            assert_eq!(reply["ok"], false);
            assert_eq!(reply["error"]["code"], "unauthorized");
            assert_eq!(reply["error"]["message"], expected);
            assert_eq!(reply["_meta"]["runtimeId"], "rt-test");
            assert!(
                read_value(&mut reader).await.is_none(),
                "the runtime must close after refusing credentials"
            );
        }
    }

    #[tokio::test]
    async fn oversized_frames_get_request_too_large_then_close() {
        let server_info = info("secret");
        let server = start(
            builtin_registry(&server_info),
            server_info.clone(),
            ServerConfig {
                keepalive_interval: Duration::from_secs(15),
                max_request_bytes: 64,
            },
        )
        .await;
        let (mut reader, mut writer) = connect(&server).await;

        let big = format!("{{\"id\":\"big\",\"pad\":\"{}\"}}", "x".repeat(128));
        writer.write_all(big.as_bytes()).await.expect("write big");
        writer.write_all(b"\n").await.expect("newline");

        let reply = read_value(&mut reader).await.expect("too-large reply");
        assert_eq!(reply["error"]["code"], "request_too_large");
        assert_eq!(reply["_meta"]["runtimeId"], "rt-test");
        assert!(read_value(&mut reader).await.is_none(), "connection closes");
    }

    #[test]
    fn the_default_cap_is_one_mebibyte() {
        assert_eq!(ServerConfig::default().max_request_bytes, 1024 * 1024);
    }

    #[tokio::test]
    async fn slow_handlers_emit_keepalives_before_the_reply() {
        let mut registry = Registry::new();
        registry.register("test.slow", |_params| async {
            tokio::time::sleep(Duration::from_millis(250)).await;
            Ok(json!({"done": true}))
        });
        let server_info = info("secret");
        let server = start(
            registry,
            server_info.clone(),
            ServerConfig {
                keepalive_interval: Duration::from_millis(40),
                max_request_bytes: 1024 * 1024,
            },
        )
        .await;
        let (mut reader, mut writer) = connect(&server).await;
        send(
            &mut writer,
            &json!({"id": "k1", "authToken": "secret", "method": "test.slow"}),
        )
        .await;

        let mut keepalives = 0;
        let reply = loop {
            let frame = read_value(&mut reader).await.expect("reply");
            if frame["_keepalive"] == true {
                keepalives += 1;
                assert_eq!(frame.as_object().map(serde_json::Map::len), Some(1));
                continue;
            }
            break frame;
        };
        assert!(keepalives >= 1, "expected at least one keepalive line");
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["result"]["done"], true);
    }

    #[tokio::test]
    async fn a_panicking_handler_becomes_internal_error() {
        let mut registry = Registry::new();
        registry.register("test.panic", |_params| async {
            panic!("handler bug");
        });
        let server_info = info("secret");
        let server = start(registry, server_info.clone(), ServerConfig::default()).await;
        let (mut reader, mut writer) = connect(&server).await;
        send(
            &mut writer,
            &json!({"id": "p1", "authToken": "secret", "method": "test.panic"}),
        )
        .await;

        let reply = read_value(&mut reader).await.expect("error reply");
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["error"]["code"], "internal_error");
    }
}
