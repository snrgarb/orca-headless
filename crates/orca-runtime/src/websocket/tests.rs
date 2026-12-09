//! End-to-end tests for the WebSocket + E2EE v2 transport.
//!
//! The client half is a small implementation of the stock CLI's handshake built
//! from the same primitives, so a byte-layout mistake shows up here as a
//! decryption failure rather than a false pass.

use std::net::Ipv4Addr;

use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Value};
use tokio_tungstenite::{connect_async, MaybeTlsStream};

use super::*;
use crate::pairing::registry::exchange_gate;
use crate::pairing::registry::{seed_device, DeviceRegistry};
use crate::registry::HandlerContext;
use crate::websocket::device_auth::SeededDeviceAuth;
use crate::websocket::limits::AuthFailureLimiter;

type ClientSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn keypair() -> E2eeKeypair {
    E2eeKeypair::from_secret([9u8; 32])
}

fn runtime_info() -> RuntimeInfo {
    RuntimeInfo {
        runtime_id: "rt-ws-test".into(),
        auth_token: "unused-local-token".into(),
        machine_name: "testhost".into(),
        app_version: orca_proto::APP_VERSION.into(),
        capabilities: Vec::new(),
    }
}

fn registry() -> Registry {
    // Transport tests never call store-backed handlers; a stable path is enough.
    let data_dir = std::env::temp_dir().join("orca-rs-ws-tests");
    Registry::with_builtin(&HandlerContext {
        runtime_id: "rt-ws-test".into(),
        machine_name: "testhost".into(),
        app_version: orca_proto::APP_VERSION.into(),
        capabilities: Vec::new(),
        workspaces_dir: data_dir.join("workspaces"),
        hooks: crate::agent_hooks::AgentHooks::detached(),
        orchestration: std::sync::Arc::new(crate::orchestration::Hub::new()),
        ptyd_systemd_scope: false,
        data_dir,
    })
}

fn shared(auth: Arc<dyn DeviceAuth>, policy: SourcePolicy) -> Arc<Shared> {
    shared_with_limit(auth, policy, 1024 * 1024)
}

/// Shared state whose handler registry uses a test-owned data folder, so
/// pairing handlers read and write only that folder.
fn shared_with_data(auth: Arc<dyn DeviceAuth>, data_dir: &std::path::Path) -> Arc<Shared> {
    shared_with_data_and_reauth(auth, data_dir, DEFAULT_REAUTH_INTERVAL)
}

/// Like [`shared_with_data`], with a short credential-revalidation interval.
fn shared_with_data_and_reauth(
    auth: Arc<dyn DeviceAuth>,
    data_dir: &std::path::Path,
    reauth_interval: Duration,
) -> Arc<Shared> {
    let data_dir = data_dir.to_path_buf();
    Arc::new(Shared {
        info: runtime_info(),
        registry: Registry::with_builtin(&HandlerContext {
            runtime_id: "rt-ws-test".into(),
            machine_name: "testhost".into(),
            app_version: orca_proto::APP_VERSION.into(),
            capabilities: Vec::new(),
            workspaces_dir: data_dir.join("workspaces"),
            data_dir,
            hooks: crate::agent_hooks::AgentHooks::detached(),
            orchestration: std::sync::Arc::new(crate::orchestration::Hub::new()),
            ptyd_systemd_scope: false,
        }),
        server: ServerConfig {
            keepalive_interval: Duration::from_secs(3600),
            max_request_bytes: 1024 * 1024,
        },
        keypair: keypair(),
        auth,
        policy: SourcePolicy::default(),
        handshake_timeout: Duration::from_secs(5),
        idle_timeout: DEFAULT_IDLE_TIMEOUT,
        write_timeout: WRITE_TIMEOUT,
        max_connections: DEFAULT_MAX_CONNECTIONS,
        reauth_interval,
        auth_limits: AuthFailureLimiter::default(),
        wire_trace: false,
    })
}

/// The same state with the wire trace switched on for one test.
fn with_wire_trace(shared: Arc<Shared>) -> Arc<Shared> {
    let inner = Arc::try_unwrap(shared).unwrap_or_else(|_| unreachable!("a freshly built Shared"));
    Arc::new(Shared {
        wire_trace: true,
        ..inner
    })
}

fn shared_with_limit(
    auth: Arc<dyn DeviceAuth>,
    policy: SourcePolicy,
    max_request_bytes: usize,
) -> Arc<Shared> {
    Arc::new(Shared {
        info: runtime_info(),
        registry: registry(),
        server: ServerConfig {
            keepalive_interval: Duration::from_secs(3600),
            max_request_bytes,
        },
        keypair: keypair(),
        auth,
        policy,
        handshake_timeout: Duration::from_secs(5),
        idle_timeout: DEFAULT_IDLE_TIMEOUT,
        write_timeout: WRITE_TIMEOUT,
        max_connections: DEFAULT_MAX_CONNECTIONS,
        reauth_interval: DEFAULT_REAUTH_INTERVAL,
        auth_limits: AuthFailureLimiter::default(),
        wire_trace: false,
    })
}

/// Shared state with an explicit connection cap, for the concurrency test.
fn shared_with_cap(auth: Arc<dyn DeviceAuth>, max_connections: usize) -> Arc<Shared> {
    Arc::new(Shared {
        info: runtime_info(),
        registry: registry(),
        server: ServerConfig {
            keepalive_interval: Duration::from_secs(3600),
            max_request_bytes: 1024 * 1024,
        },
        keypair: keypair(),
        auth,
        policy: SourcePolicy::default(),
        handshake_timeout: Duration::from_secs(5),
        idle_timeout: DEFAULT_IDLE_TIMEOUT,
        write_timeout: WRITE_TIMEOUT,
        max_connections,
        reauth_interval: DEFAULT_REAUTH_INTERVAL,
        auth_limits: AuthFailureLimiter::default(),
        wire_trace: false,
    })
}

/// Shared state with a short idle timeout, for the idle-session test.
fn shared_with_idle(auth: Arc<dyn DeviceAuth>, idle_timeout: Duration) -> Arc<Shared> {
    Arc::new(Shared {
        info: runtime_info(),
        registry: registry(),
        server: ServerConfig {
            keepalive_interval: Duration::from_secs(3600),
            max_request_bytes: 1024 * 1024,
        },
        keypair: keypair(),
        auth,
        policy: SourcePolicy::default(),
        handshake_timeout: Duration::from_secs(5),
        idle_timeout,
        write_timeout: WRITE_TIMEOUT,
        max_connections: DEFAULT_MAX_CONNECTIONS,
        reauth_interval: DEFAULT_REAUTH_INTERVAL,
        auth_limits: AuthFailureLimiter::default(),
        wire_trace: false,
    })
}

/// Shared state with a short write timeout, for the never-reading-peer test.
fn shared_with_write_timeout(auth: Arc<dyn DeviceAuth>, write_timeout: Duration) -> Arc<Shared> {
    Arc::new(Shared {
        info: runtime_info(),
        registry: registry(),
        server: ServerConfig {
            keepalive_interval: Duration::from_secs(3600),
            max_request_bytes: 1024 * 1024,
        },
        keypair: keypair(),
        auth,
        policy: SourcePolicy::default(),
        handshake_timeout: Duration::from_secs(5),
        idle_timeout: DEFAULT_IDLE_TIMEOUT,
        write_timeout,
        max_connections: DEFAULT_MAX_CONNECTIONS,
        reauth_interval: DEFAULT_REAUTH_INTERVAL,
        auth_limits: AuthFailureLimiter::default(),
        wire_trace: false,
    })
}

/// Shared state with both a short idle timeout and a short re-validation
/// interval, so a test can prove the two timers are independent.
fn shared_with_idle_and_reauth(
    auth: Arc<dyn DeviceAuth>,
    idle_timeout: Duration,
    reauth_interval: Duration,
) -> Arc<Shared> {
    Arc::new(Shared {
        info: runtime_info(),
        registry: registry(),
        server: ServerConfig {
            keepalive_interval: Duration::from_secs(3600),
            max_request_bytes: 1024 * 1024,
        },
        keypair: keypair(),
        auth,
        policy: SourcePolicy::default(),
        handshake_timeout: Duration::from_secs(5),
        idle_timeout,
        write_timeout: WRITE_TIMEOUT,
        max_connections: DEFAULT_MAX_CONNECTIONS,
        reauth_interval,
        auth_limits: AuthFailureLimiter::default(),
        wire_trace: false,
    })
}

/// Shared state around a caller-supplied registry, for a test-only handler.
fn shared_with_registry(
    auth: Arc<dyn DeviceAuth>,
    registry: Registry,
    reauth_interval: Duration,
) -> Arc<Shared> {
    shared_with_registry_idle(auth, registry, DEFAULT_IDLE_TIMEOUT, reauth_interval)
}

/// The same, with an explicit idle timeout so a test can shorten it.
fn shared_with_registry_idle(
    auth: Arc<dyn DeviceAuth>,
    registry: Registry,
    idle_timeout: Duration,
    reauth_interval: Duration,
) -> Arc<Shared> {
    Arc::new(Shared {
        info: runtime_info(),
        registry,
        server: ServerConfig {
            keepalive_interval: Duration::from_secs(3600),
            max_request_bytes: 1024 * 1024,
        },
        keypair: keypair(),
        auth,
        policy: SourcePolicy::default(),
        handshake_timeout: Duration::from_secs(5),
        idle_timeout,
        write_timeout: WRITE_TIMEOUT,
        max_connections: DEFAULT_MAX_CONNECTIONS,
        reauth_interval,
        auth_limits: AuthFailureLimiter::default(),
        wire_trace: false,
    })
}

/// A registry with a `test.slow` method that signals when it starts and then
/// sleeps, so a test can revoke the credential while the handler is running.
fn slow_registry(
    data_dir: &std::path::Path,
    delay: Duration,
) -> (Registry, Arc<tokio::sync::Notify>) {
    let data_dir = data_dir.to_path_buf();
    let mut registry = Registry::with_builtin(&HandlerContext {
        runtime_id: "rt-ws-test".into(),
        machine_name: "testhost".into(),
        app_version: orca_proto::APP_VERSION.into(),
        capabilities: Vec::new(),
        workspaces_dir: data_dir.join("workspaces"),
        data_dir,
        hooks: crate::agent_hooks::AgentHooks::detached(),
        orchestration: std::sync::Arc::new(crate::orchestration::Hub::new()),
        ptyd_systemd_scope: false,
    });
    let started = Arc::new(tokio::sync::Notify::new());
    let started_in_handler = Arc::clone(&started);
    registry.register("test.slow", move |_params| {
        let started = Arc::clone(&started_in_handler);
        async move {
            started.notify_one();
            tokio::time::sleep(delay).await;
            Ok(json!({"slept": true}))
        }
    });
    (registry, started)
}

async fn serve(shared: Arc<Shared>) -> (SocketAddr, tokio::task::JoinHandle<io::Result<()>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let server = WebSocketServer { shared };
    let task =
        tokio::spawn(async move { server.serve(listener, std::future::pending::<()>()).await });
    (addr, task)
}

async fn next_message(socket: &mut ClientSocket) -> Message {
    tokio::time::timeout(Duration::from_secs(5), socket.next())
        .await
        .expect("a frame within the timeout")
        .expect("the socket is open")
        .expect("the frame is valid")
}

fn close_code(message: &Message) -> Option<u16> {
    match message {
        Message::Close(Some(frame)) => match frame.code {
            CloseCode::Library(code) => Some(code),
            _ => None,
        },
        _ => None,
    }
}

fn hello_json(client: &E2eeKeypair, nonce: &[u8; 32]) -> Value {
    json!({
        "type": "e2ee_hello",
        "v": 2,
        "clientPublicKeyB64": client.public_key_b64(),
        "clientNonceB64": STANDARD.encode(nonce),
        "capabilities": {"framing": [2], "payloadKinds": ["text", "binary"]},
        "context": {
            "protocol": e2ee::PROTOCOL,
            "initiator": "mobile",
            "responder": "desktop",
            "transport": "direct",
        },
    })
}

struct TestClient {
    socket: ClientSocket,
    keys: SessionKeys,
    outbound: u64,
    inbound: u64,
}

impl TestClient {
    /// Complete hello → ready → sealed auth. `make_auth` receives the transcript
    /// hash and returns the `e2ee_auth` object to seal.
    async fn connect(
        addr: SocketAddr,
        make_auth: impl FnOnce(&[u8; 32]) -> Value,
    ) -> Result<(Self, Value), String> {
        let (mut socket, _) = connect_async(format!("ws://{addr}"))
            .await
            .map_err(|error| error.to_string())?;
        let client = E2eeKeypair::from_secret([4u8; 32]);
        let nonce = [5u8; 32];
        let hello = hello_json(&client, &nonce);
        socket
            .send(Message::Text(hello.to_string()))
            .await
            .map_err(|error| error.to_string())?;

        let ready_message = next_message(&mut socket).await;
        let Message::Text(ready_text) = ready_message else {
            return Err("expected a text e2ee_ready".into());
        };
        let ready: Value = serde_json::from_str(&ready_text).map_err(|error| error.to_string())?;
        if ready["type"] != "e2ee_ready" {
            return Err(format!("expected e2ee_ready, got {ready}"));
        }
        let desktop_public: [u8; 32] =
            decode_canonical_base64(ready["desktopPublicKeyB64"].as_str().expect("key"))
                .and_then(|bytes| bytes.try_into().ok())
                .ok_or("bad desktop key")?;
        let desktop_nonce: [u8; 32] =
            decode_canonical_base64(ready["desktopNonceB64"].as_str().expect("nonce"))
                .and_then(|bytes| bytes.try_into().ok())
                .ok_or("bad desktop nonce")?;

        let hello_parsed = e2ee::validate_hello(&hello)?;
        let transcript = e2ee::transcript(
            &hello_parsed,
            &desktop_public,
            &nonce,
            &desktop_nonce,
            &hello_parsed.context,
        );
        let shared_key = client.shared_key(&desktop_public).ok_or("shared key")?;
        let keys = e2ee::derive_session_keys(shared_key, &nonce, &desktop_nonce, &transcript);

        let auth = make_auth(&keys.transcript_hash);
        let frame = e2ee::seal_frame(
            &keys.mobile_to_desktop,
            &keys.session_id,
            DIRECTION_MOBILE_TO_DESKTOP,
            KIND_TEXT,
            0,
            auth.to_string().as_bytes(),
        )
        .ok_or("seal auth")?;
        socket
            .send(Message::Text(STANDARD.encode(frame)))
            .await
            .map_err(|error| error.to_string())?;

        let reply_message = next_message(&mut socket).await;
        let Message::Text(reply_text) = reply_message else {
            return Err("expected a sealed auth reply".into());
        };
        let sealed = decode_canonical_base64(&reply_text).ok_or("auth reply is not base64")?;
        let payload = e2ee::open_frame(
            &keys.desktop_to_mobile,
            &keys.session_id,
            DIRECTION_DESKTOP_TO_MOBILE,
            KIND_TEXT,
            0,
            &sealed,
        )
        .ok_or("auth reply did not open")?;
        let reply: Value = serde_json::from_slice(&payload).map_err(|error| error.to_string())?;
        Ok((
            Self {
                socket,
                keys,
                outbound: 1,
                inbound: 1,
            },
            reply,
        ))
    }

    async fn send_request(&mut self, id: &str) {
        let request = json!({"id": id, "method": "status.get"});
        let frame = e2ee::seal_frame(
            &self.keys.mobile_to_desktop,
            &self.keys.session_id,
            DIRECTION_MOBILE_TO_DESKTOP,
            KIND_TEXT,
            self.outbound,
            request.to_string().as_bytes(),
        )
        .expect("seal request");
        self.outbound += 1;
        self.socket
            .send(Message::Text(STANDARD.encode(frame)))
            .await
            .expect("send request");
    }

    async fn read_reply(&mut self) -> Value {
        loop {
            let message = next_message(&mut self.socket).await;
            let Message::Text(text) = message else {
                panic!("expected a sealed reply, got {message:?}");
            };
            let sealed = decode_canonical_base64(&text).expect("reply base64");
            let payload = e2ee::open_frame(
                &self.keys.desktop_to_mobile,
                &self.keys.session_id,
                DIRECTION_DESKTOP_TO_MOBILE,
                KIND_TEXT,
                self.inbound,
                &sealed,
            )
            .expect("reply opens at the expected counter");
            self.inbound += 1;
            let value: Value = serde_json::from_slice(&payload).expect("reply JSON");
            if value.get("_keepalive").is_none() {
                return value;
            }
        }
    }
}

fn token_auth(token: &str) -> impl FnOnce(&[u8; 32]) -> Value + '_ {
    move |hash| {
        json!({
            "type": "e2ee_auth",
            "v": 2,
            "transcriptHashB64": STANDARD.encode(hash),
            "deviceToken": token,
        })
    }
}

#[tokio::test]
async fn token_handshake_and_rpc_counters_in_both_directions() {
    let auth: Arc<dyn DeviceAuth> = Arc::new(SeededDeviceAuth::with_token("tok-abc"));
    let (addr, task) = serve(shared(auth, SourcePolicy::default())).await;

    let (mut client, reply) = TestClient::connect(addr, token_auth("tok-abc"))
        .await
        .expect("handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");
    assert_eq!(reply["v"], 2);

    client.send_request("status-1").await;
    let first = client.read_reply().await;
    assert_eq!(first["ok"], true, "reply: {first}");
    assert_eq!(first["id"], "status-1");
    assert_eq!(first["result"]["runtimeId"], "rt-ws-test");

    client.send_request("status-2").await;
    let second = client.read_reply().await;
    assert_eq!(second["id"], "status-2");
    task.abort();
}

#[tokio::test]
async fn ed25519_device_proof_authenticates() {
    let signing = SigningKey::from_bytes(&[21u8; 32]);
    let public = STANDARD.encode(signing.verifying_key().to_bytes());
    let auth: Arc<dyn DeviceAuth> = Arc::new(SeededDeviceAuth::with_key("dev-key", &public));
    let (addr, task) = serve(shared(auth, SourcePolicy::default())).await;

    let (mut client, reply) = TestClient::connect(addr, |hash| {
        let message = e2ee::device_proof_message("auth", hash);
        let signature = signing.sign(&message);
        json!({
            "type": "e2ee_auth",
            "v": 2,
            "transcriptHashB64": STANDARD.encode(hash),
            "deviceId": "dev-key",
            "deviceProofB64": STANDARD.encode(signature.to_bytes()),
        })
    })
    .await
    .expect("handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");

    client.send_request("proof-status").await;
    assert_eq!(client.read_reply().await["ok"], true);
    task.abort();
}

#[tokio::test]
async fn a_bad_proof_is_rejected_with_4001() {
    let signing = SigningKey::from_bytes(&[22u8; 32]);
    let other = SigningKey::from_bytes(&[23u8; 32]);
    let public = STANDARD.encode(signing.verifying_key().to_bytes());
    let auth: Arc<dyn DeviceAuth> = Arc::new(SeededDeviceAuth::with_key("dev-key", &public));
    let (addr, task) = serve(shared(auth, SourcePolicy::default())).await;

    let (mut client, reply) = TestClient::connect(addr, |hash| {
        let message = e2ee::device_proof_message("auth", hash);
        let signature = other.sign(&message);
        json!({
            "type": "e2ee_auth",
            "v": 2,
            "transcriptHashB64": STANDARD.encode(hash),
            "deviceId": "dev-key",
            "deviceProofB64": STANDARD.encode(signature.to_bytes()),
        })
    })
    .await
    .expect("handshake completes with a rejection frame");
    assert_eq!(reply["error"]["code"], "unauthorized");
    let close = next_message(&mut client.socket).await;
    assert_eq!(close_code(&close), Some(CLOSE_UNAUTHORIZED));
    task.abort();
}

#[tokio::test]
async fn a_wrong_token_is_rejected_with_4001() {
    let auth: Arc<dyn DeviceAuth> = Arc::new(SeededDeviceAuth::with_token("tok-abc"));
    let (addr, task) = serve(shared(auth, SourcePolicy::default())).await;

    let (mut client, reply) = TestClient::connect(addr, token_auth("wrong"))
        .await
        .expect("handshake completes with a rejection frame");
    assert_eq!(reply["error"]["code"], "unauthorized");
    let close = next_message(&mut client.socket).await;
    assert_eq!(close_code(&close), Some(CLOSE_UNAUTHORIZED));
    task.abort();
}

#[tokio::test]
async fn a_legacy_v1_hello_is_refused() {
    let auth: Arc<dyn DeviceAuth> = Arc::new(SeededDeviceAuth::with_token("tok-abc"));
    let (addr, task) = serve(shared(auth, SourcePolicy::default())).await;

    let (mut socket, _) = connect_async(format!("ws://{addr}"))
        .await
        .expect("connect");
    socket
        .send(Message::Text(
            json!({"type": "e2ee_hello", "publicKeyB64": STANDARD.encode([1u8; 32])}).to_string(),
        ))
        .await
        .expect("send legacy hello");
    let close = next_message(&mut socket).await;
    assert_eq!(close_code(&close), Some(CLOSE_UNAUTHORIZED));
    task.abort();
}

#[tokio::test]
async fn five_tampered_frames_close_with_4003() {
    let auth: Arc<dyn DeviceAuth> = Arc::new(SeededDeviceAuth::with_token("tok-abc"));
    let (addr, task) = serve(shared(auth, SourcePolicy::default())).await;
    let (mut client, reply) = TestClient::connect(addr, token_auth("tok-abc"))
        .await
        .expect("handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");

    // Five frames that are valid base64 but not authentic.
    for _ in 0..MAX_DECRYPT_FAILURES {
        client
            .socket
            .send(Message::Text(STANDARD.encode([0u8; 96])))
            .await
            .expect("send a bad frame");
    }
    let close = next_message(&mut client.socket).await;
    assert_eq!(close_code(&close), Some(CLOSE_DECRYPT_FAILURES));
    task.abort();
}

#[tokio::test]
async fn a_replayed_frame_is_rejected_and_counts_toward_4003() {
    let auth: Arc<dyn DeviceAuth> = Arc::new(SeededDeviceAuth::with_token("tok-abc"));
    let (addr, task) = serve(shared(auth, SourcePolicy::default())).await;
    let (mut client, reply) = TestClient::connect(addr, token_auth("tok-abc"))
        .await
        .expect("handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");

    // Capture the exact wire frame for a valid request.
    let request = json!({"id": "replayed", "method": "status.get"});
    let frame = e2ee::seal_frame(
        &client.keys.mobile_to_desktop,
        &client.keys.session_id,
        DIRECTION_MOBILE_TO_DESKTOP,
        KIND_TEXT,
        client.outbound,
        request.to_string().as_bytes(),
    )
    .expect("seal");
    client.outbound += 1;
    let wire = STANDARD.encode(&frame);
    client
        .socket
        .send(Message::Text(wire.clone()))
        .await
        .expect("send");
    assert_eq!(client.read_reply().await["ok"], true);

    // Replaying the same counter must not answer again; it is a failure.
    client
        .socket
        .send(Message::Text(wire))
        .await
        .expect("replay");
    for _ in 1..MAX_DECRYPT_FAILURES {
        client
            .socket
            .send(Message::Text(STANDARD.encode([1u8; 96])))
            .await
            .expect("send a bad frame");
    }
    let close = next_message(&mut client.socket).await;
    assert_eq!(close_code(&close), Some(CLOSE_DECRYPT_FAILURES));
    task.abort();
}

#[tokio::test]
async fn a_request_over_the_transport_limit_is_refused() {
    let auth: Arc<dyn DeviceAuth> = Arc::new(SeededDeviceAuth::with_token("tok-abc"));
    let (addr, task) = serve(shared_with_limit(auth, SourcePolicy::default(), 64)).await;
    let (mut client, reply) = TestClient::connect(addr, token_auth("tok-abc"))
        .await
        .expect("handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");

    let request = json!({
        "id": "too-big",
        "method": "status.get",
        "params": {"pad": "x".repeat(256)},
    });
    let frame = e2ee::seal_frame(
        &client.keys.mobile_to_desktop,
        &client.keys.session_id,
        DIRECTION_MOBILE_TO_DESKTOP,
        KIND_TEXT,
        client.outbound,
        request.to_string().as_bytes(),
    )
    .expect("seal");
    client.outbound += 1;
    client
        .socket
        .send(Message::Text(STANDARD.encode(frame)))
        .await
        .expect("send");

    let reply = client.read_reply().await;
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"]["code"], "request_too_large");
    task.abort();
}

#[tokio::test]
async fn an_all_zero_client_key_is_refused_before_e2ee_ready() {
    let auth: Arc<dyn DeviceAuth> = Arc::new(SeededDeviceAuth::with_token("tok-abc"));
    let (addr, task) = serve(shared(auth, SourcePolicy::default())).await;

    let (mut socket, _) = connect_async(format!("ws://{addr}"))
        .await
        .expect("connect");
    let hello = json!({
        "type": "e2ee_hello",
        "v": 2,
        "clientPublicKeyB64": STANDARD.encode([0u8; 32]),
        "clientNonceB64": STANDARD.encode([5u8; 32]),
        "capabilities": {"framing": [2], "payloadKinds": ["text", "binary"]},
        "context": {
            "protocol": e2ee::PROTOCOL,
            "initiator": "mobile",
            "responder": "desktop",
            "transport": "direct",
        },
    });
    socket
        .send(Message::Text(hello.to_string()))
        .await
        .expect("send an all-zero hello");

    let first = next_message(&mut socket).await;
    assert!(
        matches!(first, Message::Close(_)),
        "a weak key must never get e2ee_ready, got {first:?}"
    );
    assert_eq!(close_code(&first), Some(CLOSE_UNAUTHORIZED));
    task.abort();
}

#[tokio::test]
async fn an_oversized_pre_auth_hello_is_refused() {
    let auth: Arc<dyn DeviceAuth> = Arc::new(SeededDeviceAuth::with_token("tok-abc"));
    let (addr, task) = serve(shared(auth, SourcePolicy::default())).await;

    let (mut socket, _) = connect_async(format!("ws://{addr}"))
        .await
        .expect("connect");
    // A valid hello padded with JSON whitespace: it parses, so only the 16 KiB
    // pre-auth cap can reject it.
    let hello = format!(
        "{}{}",
        hello_json(&E2eeKeypair::from_secret([4u8; 32]), &[5u8; 32]),
        " ".repeat(PRE_AUTH_MAX_BYTES + 1)
    );
    socket
        .send(Message::Text(hello))
        .await
        .expect("send an oversized hello");

    let close = next_message(&mut socket).await;
    assert_eq!(close_code(&close), Some(CLOSE_UNAUTHORIZED));
    task.abort();
}

#[tokio::test]
async fn connections_over_the_cap_are_refused() {
    let auth: Arc<dyn DeviceAuth> = Arc::new(SeededDeviceAuth::with_token("tok-abc"));
    let (addr, task) = serve(shared_with_cap(auth, 1)).await;

    // The first session holds the only permit for its lifetime.
    let (_client, reply) = TestClient::connect(addr, token_auth("tok-abc"))
        .await
        .expect("first handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");

    // The second connection must not complete the WebSocket handshake: the
    // server drops the TCP stream before the upgrade rather than queueing.
    assert!(
        connect_async(format!("ws://{addr}")).await.is_err(),
        "the connection over the cap must be refused"
    );

    task.abort();
}

#[tokio::test]
async fn an_empty_token_is_rejected_even_when_a_record_is_empty() {
    let dir = tempfile::tempdir().expect("temp dir");
    seed_device(dir.path(), "empty-device", Some(""), None).expect("seed");
    let auth: Arc<dyn DeviceAuth> = Arc::new(DeviceRegistry::new(dir.path()));
    let (addr, task) = serve(shared(auth, SourcePolicy::default())).await;

    let (_client, reply) = TestClient::connect(addr, token_auth(""))
        .await
        .expect("handshake completes with a rejection frame");
    assert_eq!(reply["error"]["code"], "unauthorized");
    task.abort();
}

#[tokio::test]
async fn a_public_peer_is_refused_before_the_hello() {
    let auth: Arc<dyn DeviceAuth> = Arc::new(SeededDeviceAuth::with_token("tok-abc"));
    let shared = shared(auth, SourcePolicy::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    // Inject a public peer address: 8.8.8.8 is never the real peer in a test.
    let injected = IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8));
    let task = tokio::spawn(async move {
        let permits = Arc::new(Semaphore::new(DEFAULT_MAX_CONNECTIONS));
        let refused = Arc::new(Semaphore::new(DEFAULT_REFUSED_CONNECTIONS));
        let (stream, _) = listener.accept().await.expect("accept");
        serve_connection(stream, injected, shared, &permits, &refused).await;
    });

    let (mut socket, _) = connect_async(format!("ws://{addr}"))
        .await
        .expect("connect");
    let close = next_message(&mut socket).await;
    assert_eq!(close_code(&close), Some(CLOSE_UNAUTHORIZED));
    task.abort();
}

#[tokio::test]
async fn allow_public_lets_the_same_injected_peer_handshake() {
    let auth: Arc<dyn DeviceAuth> = Arc::new(SeededDeviceAuth::with_token("tok-abc"));
    let shared = shared(
        auth,
        SourcePolicy {
            refuse_public: false,
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let injected = IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8));
    let task = tokio::spawn(async move {
        let permits = Arc::new(Semaphore::new(DEFAULT_MAX_CONNECTIONS));
        let refused = Arc::new(Semaphore::new(DEFAULT_REFUSED_CONNECTIONS));
        let (stream, _) = listener.accept().await.expect("accept");
        serve_connection(stream, injected, shared, &permits, &refused).await;
    });

    let (_client, reply) = TestClient::connect(addr, token_auth("tok-abc"))
        .await
        .expect("handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");
    task.abort();
}

#[tokio::test]
async fn refused_public_peers_do_not_block_a_permitted_client() {
    let auth: Arc<dyn DeviceAuth> = Arc::new(SeededDeviceAuth::with_token("tok-abc"));
    // One main permit: a single refused peer taking a main slot would starve
    // the permitted client below.
    let shared = shared_with_cap(auth, 1);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let permits = Arc::new(Semaphore::new(1));
    let refused = Arc::new(Semaphore::new(DEFAULT_REFUSED_CONNECTIONS));
    let public = IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8));

    // 64 peers open TCP but never upgrade. Each is classified public, so it can
    // only consume a refusal permit; at most `DEFAULT_REFUSED_CONNECTIONS`
    // stall in the refusal path and the rest are dropped.
    let mut clients = Vec::new();
    for _ in 0..64 {
        clients.push(
            tokio::net::TcpStream::connect(addr)
                .await
                .expect("refused client connects"),
        );
    }
    let mut refused_tasks = Vec::new();
    for _ in 0..64 {
        let (stream, _) = listener.accept().await.expect("accept a refused peer");
        let shared = Arc::clone(&shared);
        let permits = Arc::clone(&permits);
        let refused = Arc::clone(&refused);
        refused_tasks.push(tokio::spawn(async move {
            serve_connection(stream, public, shared, &permits, &refused).await;
        }));
    }

    // The main permit is untouched: a loopback client still handshakes while
    // the refusal path is full.
    let client =
        tokio::spawn(async move { TestClient::connect(addr, token_auth("tok-abc")).await });
    let (stream, _) = listener.accept().await.expect("accept the permitted peer");
    let permitted_shared = Arc::clone(&shared);
    let permitted_permits = Arc::clone(&permits);
    let permitted_refused = Arc::clone(&refused);
    let permitted = tokio::spawn(async move {
        serve_connection(
            stream,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            permitted_shared,
            &permitted_permits,
            &permitted_refused,
        )
        .await;
    });

    let (_client, reply) = client
        .await
        .expect("join the client")
        .expect("the permitted client must handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");

    for task in refused_tasks {
        task.abort();
    }
    permitted.abort();
    drop(clients);
}

#[tokio::test]
async fn an_idle_authenticated_session_is_closed_after_the_timeout() {
    let auth: Arc<dyn DeviceAuth> = Arc::new(SeededDeviceAuth::with_token("tok-abc"));
    let (addr, task) = serve(shared_with_idle(auth, Duration::from_millis(150))).await;

    let (mut client, reply) = TestClient::connect(addr, token_auth("tok-abc"))
        .await
        .expect("handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");

    // Send nothing: the server must release the session after the idle timeout.
    let message = next_message(&mut client.socket).await;
    assert!(
        matches!(message, Message::Close(_)),
        "an idle session must be closed, got {message:?}"
    );
    task.abort();
}

/// Serve like [`serve`], but hand back the main permit pool so a test can see
/// when a session releases its slot.
async fn serve_with_permits(
    shared: Arc<Shared>,
    permits: Arc<Semaphore>,
) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let task = tokio::spawn(async move {
        let refused = Arc::new(Semaphore::new(DEFAULT_REFUSED_CONNECTIONS));
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let shared = Arc::clone(&shared);
            let permits = Arc::clone(&permits);
            let refused = Arc::clone(&refused);
            tokio::spawn(async move {
                serve_connection(
                    stream,
                    IpAddr::V4(Ipv4Addr::LOCALHOST),
                    shared,
                    &permits,
                    &refused,
                )
                .await;
            });
        }
    });
    (addr, task)
}

/// Send requests as fast as the socket accepts them and never read a reply.
async fn flood_requests(mut client: TestClient) {
    for counter in (client.outbound..).take(200_000) {
        let request = json!({"id": format!("flood-{counter}"), "method": "status.get"});
        let Some(frame) = e2ee::seal_frame(
            &client.keys.mobile_to_desktop,
            &client.keys.session_id,
            DIRECTION_MOBILE_TO_DESKTOP,
            KIND_TEXT,
            counter,
            request.to_string().as_bytes(),
        ) else {
            return;
        };
        if client
            .socket
            .send(Message::Text(STANDARD.encode(frame)))
            .await
            .is_err()
        {
            return;
        }
    }
}

/// The blocking regression: a peer that floods requests and never reads fills
/// the server's send queue. The send times out, the socket is dropped without a
/// graceful close, and the permit returns so a new client can connect.
#[tokio::test]
async fn a_peer_that_never_reads_releases_its_permit() {
    let auth: Arc<dyn DeviceAuth> = Arc::new(SeededDeviceAuth::with_token("tok-abc"));
    let shared = shared_with_write_timeout(auth, Duration::from_millis(200));
    let permits = Arc::new(Semaphore::new(1));
    let (addr, task) = serve_with_permits(shared, Arc::clone(&permits)).await;

    let (client, reply) = TestClient::connect(addr, token_auth("tok-abc"))
        .await
        .expect("handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");
    assert_eq!(
        permits.available_permits(),
        0,
        "the authenticated session holds the only permit"
    );

    let flood = tokio::spawn(flood_requests(client));

    // The server must time out the blocked send and release the permit well
    // inside this deadline; the old unbounded close held it for 30 s+.
    let deadline = Instant::now() + Duration::from_secs(10);
    while permits.available_permits() == 0 {
        assert!(
            Instant::now() < deadline,
            "the server never released the permit of a peer that stopped reading"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // The freed permit is usable again: a fresh client completes the handshake.
    let (_second, reply) = TestClient::connect(addr, token_auth("tok-abc"))
        .await
        .expect("a new client must connect after the flooded session is dropped");
    assert_eq!(reply["type"], "e2ee_authenticated");

    flood.abort();
    task.abort();
}

/// Seal one request and send it with the given payload kind. Text frames carry
/// canonical base64 of the sealed frame; binary frames carry the raw frame.
async fn send_sealed_request(client: &mut TestClient, request: &Value, kind: u8) {
    let counter = client.outbound;
    let frame = e2ee::seal_frame(
        &client.keys.mobile_to_desktop,
        &client.keys.session_id,
        DIRECTION_MOBILE_TO_DESKTOP,
        kind,
        counter,
        request.to_string().as_bytes(),
    )
    .expect("seal");
    client.outbound += 1;
    let message = if kind == KIND_TEXT {
        Message::Text(STANDARD.encode(frame))
    } else {
        Message::Binary(frame)
    };
    client.socket.send(message).await.expect("send request");
}

/// A maximum-size request, in either framing, must dispatch after auth: the
/// upgrade-time wire cap (1.5 MiB) has to cover base64 of a 1 MiB plaintext.
#[tokio::test]
async fn maximum_size_requests_still_fit_the_upgrade_cap() {
    let auth: Arc<dyn DeviceAuth> = Arc::new(SeededDeviceAuth::with_token("tok-abc"));
    let (addr, task) = serve(shared(auth, SourcePolicy::default())).await;
    let (mut client, reply) = TestClient::connect(addr, token_auth("tok-abc"))
        .await
        .expect("handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");

    // The stock CLI's text framing: a full 1 MiB request is sealed and base64
    // encoded, so the frame on the wire is about 1.4 MiB. The wire cap must be
    // large enough for that, or a legitimate maximum-size request is refused
    // before the runtime can answer `request_too_large`.
    let request = json!({
        "id": "full-size-text",
        "method": "status.get",
        "params": {"pad": "x".repeat(1_047_000)},
    });
    assert!(request.to_string().len() <= 1024 * 1024);
    let plaintext = request.to_string().len();
    let wire = (plaintext + 42).div_ceil(3) * 4;
    assert!(
        wire <= PRE_AUTH_WIRE_MAX_BYTES,
        "a {plaintext} byte request needs {wire} wire bytes, cap is {PRE_AUTH_WIRE_MAX_BYTES}"
    );
    send_sealed_request(&mut client, &request, KIND_TEXT).await;
    assert_eq!(client.read_reply().await["ok"], true);

    // A full 1 MiB plaintext request as a binary frame: it avoids the base64
    // expansion, so the request cap is fully usable under the smaller wire cap.
    let request = json!({
        "id": "full-size-binary",
        "method": "status.get",
        "params": {"pad": "y".repeat(1_047_000)},
    });
    assert!(request.to_string().len() <= 1024 * 1024);
    assert!(request.to_string().len() + 82 <= PRE_AUTH_WIRE_MAX_BYTES);
    send_sealed_request(&mut client, &request, KIND_BINARY).await;
    assert_eq!(client.read_reply().await["ok"], true);

    task.abort();
}

/// The pairing admin surface is local-only: a paired device must not learn it
/// exists, so it answers exactly like an unimplemented method.
#[tokio::test]
async fn pairing_admin_methods_are_hidden_from_a_paired_device() {
    let dir = tempfile::tempdir().expect("temp");
    let auth: Arc<dyn DeviceAuth> = Arc::new(SeededDeviceAuth::with_token("tok-abc"));
    let (addr, task) = serve(shared_with_data(auth, dir.path())).await;
    let (mut client, reply) = TestClient::connect(addr, token_auth("tok-abc"))
        .await
        .expect("handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");

    for method in [
        "pairing.createOffer",
        "orcaRs.devices.list",
        "orcaRs.devices.revoke",
    ] {
        let request = json!({"id": method, "method": method, "params": {}});
        send_sealed_request(&mut client, &request, KIND_TEXT).await;
        let reply = client.read_reply().await;
        assert_eq!(reply["ok"], false, "{method} must be hidden");
        assert_eq!(reply["error"]["code"], "method_not_found");
    }
    task.abort();
}

/// The whole ticket flow over the real transport: authenticate with the
/// ticket, exchange it for a lasting token, then connect with the new token.
/// The old ticket must be dead immediately, and a second exchange refused.
#[tokio::test]
async fn a_ticket_can_be_exchanged_over_websocket_exactly_once() {
    let dir = tempfile::tempdir().expect("temp");
    let registry = DeviceRegistry::new(dir.path());
    let ticket = registry.issue_ticket(None, 600).expect("issue");
    let auth: Arc<dyn DeviceAuth> = Arc::new(registry.clone());
    let (addr, task) = serve(shared_with_data(auth, dir.path())).await;

    let (mut client, reply) = TestClient::connect(addr, token_auth(ticket.token.as_str()))
        .await
        .expect("handshake with the ticket");
    assert_eq!(reply["type"], "e2ee_authenticated");

    let request = json!({
        "id": "exchange",
        "method": "pairing.exchangeTicket",
        "params": {"deviceToken": "lasting-token-0001-abcdefghijklmnop"},
    });
    send_sealed_request(&mut client, &request, KIND_TEXT).await;
    let reply = client.read_reply().await;
    assert_eq!(reply["ok"], true, "{reply}");

    // A second exchange on the same session is refused, as is reconnecting
    // with the spent ticket.
    let request = json!({
        "id": "again",
        "method": "pairing.exchangeTicket",
        "params": {"deviceToken": "lasting-token-0002-abcdefghijklmnop"},
    });
    // The first exchange replaced this session's offer credential with the
    // lasting token, so the offer token is now spent: the next request is
    // refused at revalidation and the session is closed instead of dispatched.
    send_sealed_request(&mut client, &request, KIND_TEXT).await;
    expect_close(&mut client.socket, CLOSE_UNAUTHORIZED).await;

    let (mut second, reply) =
        TestClient::connect(addr, token_auth("lasting-token-0001-abcdefghijklmnop"))
            .await
            .expect("handshake with the lasting token");
    assert_eq!(reply["type"], "e2ee_authenticated");

    let request = json!({"id": "status", "method": "status.get"});
    send_sealed_request(&mut second, &request, KIND_TEXT).await;
    assert_eq!(second.read_reply().await["ok"], true);

    let (_, refused) = TestClient::connect(addr, token_auth(ticket.token.as_str()))
        .await
        .expect("a refused handshake still answers");
    assert_eq!(
        refused["type"], "e2ee_auth_error",
        "the spent ticket must not authenticate"
    );
    task.abort();
}

#[tokio::test]
async fn the_wire_trace_names_methods_and_never_leaks_secrets() {
    const EXCHANGE_SECRET: &str = "lasting-token-SECRET-9f4c2a-do-not-log";
    const HANDLE_SECRET: &str = "terminal-handle-SECRET-1b7e55";
    const TEXT_SECRET: &str = "prompt-text-SECRET-3d90ff";
    const UNKNOWN_METHOD: &str = "orcaRs.notARealMethod";

    let capture = crate::logging::capture::logs();
    let start = capture
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .len();

    let dir = tempfile::tempdir().expect("temp");
    let registry = DeviceRegistry::new(dir.path());
    let ticket = registry.issue_ticket(None, 600).expect("issue");
    let auth: Arc<dyn DeviceAuth> = Arc::new(registry.clone());
    let shared = with_wire_trace(shared_with_data(auth, dir.path()));
    let (addr, task) = serve(shared).await;

    // Pairing: the ticket proves the access grant; the exchange registers a
    // lasting token that is a secret in the request params.
    let (mut client, reply) = TestClient::connect(addr, token_auth(ticket.token.as_str()))
        .await
        .expect("handshake with the ticket");
    assert_eq!(reply["type"], "e2ee_authenticated");
    let exchange = json!({
        "id": "exchange-trace",
        "method": "pairing.exchangeTicket",
        "params": {"deviceToken": EXCHANGE_SECRET},
    });
    send_sealed_request(&mut client, &exchange, KIND_TEXT).await;
    assert_eq!(client.read_reply().await["ok"], true);

    // A call whose params are secrets, and a method the runtime does not
    // implement, on a session authenticated with the lasting token.
    let (mut second, reply) = TestClient::connect(addr, token_auth(EXCHANGE_SECRET))
        .await
        .expect("handshake with the lasting token");
    assert_eq!(reply["type"], "e2ee_authenticated");
    let call = json!({
        "id": "call-trace-7c1d",
        "method": "terminal.send",
        "params": {"terminal": HANDLE_SECRET, "text": TEXT_SECRET, "enter": true},
    });
    send_sealed_request(&mut second, &call, KIND_TEXT).await;
    let reply = second.read_reply().await;
    assert!(reply.get("ok").is_some(), "{reply}");

    let unknown = json!({"id": "unknown-trace", "method": UNKNOWN_METHOD});
    send_sealed_request(&mut second, &unknown, KIND_TEXT).await;
    let reply = second.read_reply().await;
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(reply["error"]["code"], "method_not_found", "{reply}");

    // Close from the client so the trace also shows which side closed.
    second.socket.close(None).await.expect("client close");
    let _ = tokio::time::timeout(Duration::from_secs(5), second.socket.next()).await;

    let text = {
        let buffer = capture
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        String::from_utf8_lossy(&buffer[start..]).into_owned()
    };

    // The methods, the ids and the params *key names* are in the trace.
    for expected in [
        "event=accept",
        "class=loopback",
        "event=hello msg=e2ee_hello",
        "event=e2ee msg=e2ee_auth",
        "event=stage stage=auth outcome=ok",
        "event=request id=exchange-trace method=pairing.exchangeTicket params=[deviceToken]",
        "event=request id=call-trace-7c1d method=terminal.send params=[enter,terminal,text]",
        "event=response id=call-trace-7c1d method=terminal.send",
        "event=unsupported id=unknown-trace method=orcaRs.notARealMethod",
        "event=frame dir=in kind=text",
        "event=close",
    ] {
        assert!(
            text.contains(expected),
            "the trace must contain {expected:?}"
        );
    }

    // No secret value is anywhere in the captured log.
    for secret in [
        ticket.token.as_str(),
        EXCHANGE_SECRET,
        HANDLE_SECRET,
        TEXT_SECRET,
        "lasting-token",
    ] {
        assert!(
            !text.contains(secret),
            "the trace leaked a secret: {secret:?}"
        );
    }

    task.abort();
}

/// A revalidation tick that lands while the exchange waits on its registry
/// write must not abort the exchange: the write commits on a blocking thread,/// so dropping the reply would leave a registered device behind a 4001. The
/// success receipt is delivered, then the spent session is closed.
///
/// The exchange is really in flight: it pauses after its registry write until
/// the test has observed a failed revalidation tick, so the tick is not a race
/// against a one-millisecond timer.
#[tokio::test]
async fn an_exchange_reply_survives_the_revalidation_tick() {
    let dir = tempfile::tempdir().expect("temp");
    let registry = DeviceRegistry::new(dir.path());
    let ticket = registry.issue_ticket(None, 600).expect("issue");
    let device_id = ticket.device_id.clone();
    let auth: Arc<dyn DeviceAuth> = Arc::new(registry.clone());
    let (addr, task) = serve(shared_with_data_and_reauth(
        auth,
        dir.path(),
        Duration::from_millis(1),
    ))
    .await;

    let (mut client, reply) = TestClient::connect(addr, token_auth(ticket.token.as_str()))
        .await
        .expect("handshake with the ticket");
    assert_eq!(reply["type"], "e2ee_authenticated");

    let failures = exchange_gate::watch_failures(&ticket.device_id);
    let gate = exchange_gate::install(
        dir.path(),
        &ticket.device_id,
        exchange_gate::Stage::AfterCommit,
    );
    let token = "lasting-token-0001-abcdefghijklmnop";
    let request = json!({
        "id": "exchange",
        "method": "pairing.exchangeTicket",
        "params": {"deviceToken": token},
    });
    send_sealed_request(&mut client, &request, KIND_TEXT).await;

    // The write committed and the handler is paused before its reply. Tick
    // until revalidation has seen the spent ticket and failed.
    gate.entered.notified().await;
    expect_exchange_reauth_failure(&failures).await;
    gate.release.notify_one();

    // The success receipt still arrives, carrying the committed exchange.
    let reply = client.read_reply().await;
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["result"]["exchanged"], true, "{reply}");
    assert_eq!(
        registry.verify_token(token).as_deref(),
        Some(device_id.as_str())
    );
    // Only then is the spent session closed.
    expect_close(&mut client.socket, CLOSE_UNAUTHORIZED).await;
    task.abort();
}

/// The negative half: when the exchange's own locked read refuses a revoked
/// ticket and a revalidation tick has already failed, the session is closed
/// without ever answering the exchange.
#[tokio::test]
async fn an_exchange_after_a_failed_tick_is_closed_without_a_reply() {
    let dir = tempfile::tempdir().expect("temp");
    let registry = DeviceRegistry::new(dir.path());
    let ticket = registry.issue_ticket(None, 600).expect("issue");
    let auth: Arc<dyn DeviceAuth> = Arc::new(registry.clone());
    let (addr, task) = serve(shared_with_data_and_reauth(
        auth,
        dir.path(),
        Duration::from_millis(1),
    ))
    .await;

    let (mut client, reply) = TestClient::connect(addr, token_auth(ticket.token.as_str()))
        .await
        .expect("handshake with the ticket");
    assert_eq!(reply["type"], "e2ee_authenticated");

    let failures = exchange_gate::watch_failures(&ticket.device_id);
    let gate = exchange_gate::install(
        dir.path(),
        &ticket.device_id,
        exchange_gate::Stage::BeforeRead,
    );
    let request = json!({
        "id": "exchange",
        "method": "pairing.exchangeTicket",
        "params": {"deviceToken": "lasting-token-0002-abcdefghijklmnop"},
    });
    send_sealed_request(&mut client, &request, KIND_TEXT).await;

    // The exchange is paused before its locked read; revoke the device and
    // wait until the tick refuses the dead credential.
    gate.entered.notified().await;
    assert!(registry.revoke(&ticket.device_id).expect("revoke"));
    expect_exchange_reauth_failure(&failures).await;
    gate.release.notify_one();

    // The locked read now refuses the ticket; a dead session must not answer.
    expect_close(&mut client.socket, CLOSE_UNAUTHORIZED).await;
    task.abort();
}

/// Ten failed authentications inside one minute block the source before the
/// next hello is read, so guessing costs the server nothing after the budget.
#[tokio::test]
async fn a_source_that_guesses_tokens_is_blocked_after_the_budget() {
    use crate::websocket::limits::AUTH_FAILURE_LIMIT;

    let auth: Arc<dyn DeviceAuth> = Arc::new(SeededDeviceAuth::with_token("tok-abc"));
    let (addr, task) = serve(shared(auth, SourcePolicy::default())).await;
    for _ in 0..AUTH_FAILURE_LIMIT {
        let (_, reply) = TestClient::connect(addr, token_auth("wrong-token"))
            .await
            .expect("the server answers a wrong credential");
        assert_eq!(reply["type"], "e2ee_auth_error");
    }
    let refused = TestClient::connect(addr, token_auth("tok-abc")).await;
    assert!(
        refused.is_err(),
        "a blocked source must be closed before the handshake"
    );
    task.abort();
}

/// Register a device key through the RPC, then authenticate with the Ed25519
/// proof path OR-08 implemented: the key really round-trips through the
/// registry file.
#[tokio::test]
async fn registering_a_device_key_enables_the_proof_handshake() {
    use ed25519_dalek::SigningKey;

    let dir = tempfile::tempdir().expect("temp");
    let registry = DeviceRegistry::new(dir.path());
    let ticket = registry.issue_ticket(None, 600).expect("issue");
    let signing = SigningKey::from_bytes(&[31u8; 32]);
    let public = STANDARD.encode(signing.verifying_key().to_bytes());
    let auth: Arc<dyn DeviceAuth> = Arc::new(registry.clone());
    let (addr, task) = serve(shared_with_data(auth, dir.path())).await;

    let (mut client, reply) = TestClient::connect(addr, token_auth(ticket.token.as_str()))
        .await
        .expect("handshake with the ticket");
    assert_eq!(reply["type"], "e2ee_authenticated");
    let request = json!({
        "id": "register-key",
        "method": "pairing.registerDeviceKey",
        "params": {"publicKeyB64": public},
    });
    send_sealed_request(&mut client, &request, KIND_TEXT).await;
    let reply = client.read_reply().await;
    assert_eq!(reply["ok"], true, "{reply}");

    let (mut proof_client, reply) = TestClient::connect(addr, |hash| {
        let message = e2ee::device_proof_message("auth", hash);
        let signature = signing.sign(&message);
        json!({
            "type": "e2ee_auth",
            "v": 2,
            "transcriptHashB64": STANDARD.encode(hash),
            "deviceId": ticket.device_id,
            "deviceProofB64": STANDARD.encode(signature.to_bytes()),
        })
    })
    .await
    .expect("proof handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");
    proof_client.send_request("proof-status").await;
    assert_eq!(proof_client.read_reply().await["ok"], true);
    task.abort();
}

/// Seed a lasting device credential from a ticket, exactly as pairing does.
fn seed_lasting_device(dir: &std::path::Path, token: &str) -> (DeviceRegistry, String) {
    let registry = DeviceRegistry::new(dir);
    let ticket = registry.issue_ticket(None, 600).expect("issue");
    registry
        .exchange_ticket(&ticket.device_id, token)
        .expect("exchange")
        .expect("consumed");
    (registry, ticket.device_id)
}

async fn expect_close(socket: &mut ClientSocket, code: u16) {
    let message = next_message(socket).await;
    assert_eq!(
        close_code(&message),
        Some(code),
        "expected close {code}, got {message:?}"
    );
}

/// Wait until the revalidation timer has failed while this device's exchange
/// was in flight. The exchange is held by [`exchange_gate`], so the only way
/// the counter can move is a real tick.
async fn expect_exchange_reauth_failure(counter: &std::sync::atomic::AtomicUsize) {
    use std::sync::atomic::Ordering;

    let wait = async {
        while counter.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .expect("the revalidation tick must fail while the exchange is in flight");
}

/// (a) A revoked device's already-open session is refused on its next request.
#[tokio::test]
async fn a_revoked_device_is_closed_on_its_next_request() {
    let dir = tempfile::tempdir().expect("temp");
    let token = "lasting-token-revoke-abcdefghijklmnop";
    let (registry, device_id) = seed_lasting_device(dir.path(), token);
    let auth: Arc<dyn DeviceAuth> = Arc::new(registry.clone());
    let (addr, task) = serve(shared_with_data(auth, dir.path())).await;

    let (mut client, reply) = TestClient::connect(addr, token_auth(token))
        .await
        .expect("handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");
    // The session works before the revoke.
    client.send_request("before").await;
    assert_eq!(client.read_reply().await["ok"], true);

    assert!(registry.revoke(&device_id).expect("revoke"));
    client.send_request("after").await;
    expect_close(&mut client.socket, CLOSE_UNAUTHORIZED).await;
    task.abort();
}

/// (b) An idle-but-open session of a revoked device is closed by the timer.
#[tokio::test]
async fn a_revoked_device_is_closed_by_the_revalidation_timer() {
    let dir = tempfile::tempdir().expect("temp");
    let token = "lasting-token-idle-abcdefghijklmnop";
    let (registry, device_id) = seed_lasting_device(dir.path(), token);
    let auth: Arc<dyn DeviceAuth> = Arc::new(registry.clone());
    let (addr, task) = serve(shared_with_data_and_reauth(
        auth,
        dir.path(),
        Duration::from_millis(100),
    ))
    .await;

    let (mut client, reply) = TestClient::connect(addr, token_auth(token))
        .await
        .expect("handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");
    assert!(registry.revoke(&device_id).expect("revoke"));

    // Send nothing: only the timer can close this session.
    let message = next_message(&mut client.socket).await;
    assert_eq!(
        close_code(&message),
        Some(CLOSE_UNAUTHORIZED),
        "an idle revoked session must be closed, got {message:?}"
    );
    task.abort();
}

/// (c) A session on an offer token dies when another session exchanges it.
#[tokio::test]
async fn an_exchanged_offer_token_closes_the_other_open_session() {
    let dir = tempfile::tempdir().expect("temp");
    let registry = DeviceRegistry::new(dir.path());
    let ticket = registry.issue_ticket(None, 600).expect("issue");
    let auth: Arc<dyn DeviceAuth> = Arc::new(registry.clone());
    let (addr, task) = serve(shared_with_data(auth, dir.path())).await;

    let (mut first, reply) = TestClient::connect(addr, token_auth(ticket.token.as_str()))
        .await
        .expect("first handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");
    let (mut second, reply) = TestClient::connect(addr, token_auth(ticket.token.as_str()))
        .await
        .expect("second handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");

    let request = json!({
        "id": "exchange",
        "method": "pairing.exchangeTicket",
        "params": {"deviceToken": "lasting-token-exchanged-abcdefghijklmnop"},
    });
    send_sealed_request(&mut second, &request, KIND_TEXT).await;
    assert_eq!(second.read_reply().await["ok"], true);

    // The first session still holds the offer credential, which is now spent.
    first.send_request("after-exchange").await;
    expect_close(&mut first.socket, CLOSE_UNAUTHORIZED).await;
    task.abort();
}

/// (d) A session on an offer token dies when the ticket expires.
#[tokio::test]
async fn an_expired_offer_token_closes_an_open_session() {
    let dir = tempfile::tempdir().expect("temp");
    let registry = DeviceRegistry::new(dir.path());
    let ticket = registry.issue_ticket(None, 1).expect("issue with a 1s TTL");
    let auth: Arc<dyn DeviceAuth> = Arc::new(registry.clone());
    let (addr, task) = serve(shared_with_data(auth, dir.path())).await;

    let (mut client, reply) = TestClient::connect(addr, token_auth(ticket.token.as_str()))
        .await
        .expect("handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");
    tokio::time::sleep(Duration::from_millis(1_100)).await;

    client.send_request("after-expiry").await;
    expect_close(&mut client.socket, CLOSE_UNAUTHORIZED).await;
    task.abort();
}

/// The idle timeout is an absolute deadline, not a per-read timeout: the
/// re-validation timer firing every 100 ms must not restart it. With a 700 ms
/// idle timeout and no traffic the session has to close inside about a second.
#[tokio::test]
async fn the_idle_timeout_is_not_restarted_by_revalidation_ticks() {
    let auth: Arc<dyn DeviceAuth> = Arc::new(SeededDeviceAuth::with_token("tok-abc"));
    let (addr, task) = serve(shared_with_idle_and_reauth(
        auth,
        Duration::from_millis(700),
        Duration::from_millis(100),
    ))
    .await;

    let (mut client, reply) = TestClient::connect(addr, token_auth("tok-abc"))
        .await
        .expect("handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");

    let started = Instant::now();
    let message = next_message(&mut client.socket).await;
    assert!(
        matches!(message, Message::Close(_)),
        "an idle session must be closed, got {message:?}"
    );
    assert!(
        started.elapsed() < Duration::from_millis(1_200),
        "the idle timeout must fire despite the re-auth ticks, took {:?}",
        started.elapsed()
    );
    task.abort();
}

/// Frames from the peer keep resetting the idle clock: with the same 700 ms
/// idle / 100 ms re-auth timings, a request every 300 ms leaves the session
/// open well past two seconds.
#[tokio::test]
async fn steady_requests_keep_an_idle_session_open() {
    let auth: Arc<dyn DeviceAuth> = Arc::new(SeededDeviceAuth::with_token("tok-abc"));
    let (addr, task) = serve(shared_with_idle_and_reauth(
        auth,
        Duration::from_millis(700),
        Duration::from_millis(100),
    ))
    .await;

    let (mut client, reply) = TestClient::connect(addr, token_auth("tok-abc"))
        .await
        .expect("handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");

    // Seven rounds at 300 ms keep the session alive for 2.1 s, three times the
    // idle timeout.
    for round in 0..7 {
        tokio::time::sleep(Duration::from_millis(300)).await;
        client.send_request(&format!("keep-{round}")).await;
        assert_eq!(client.read_reply().await["ok"], true);
    }
    client.send_request("still-open").await;
    assert_eq!(client.read_reply().await["ok"], true);
    task.abort();
}

/// A handler that runs longer than the idle timeout is not a timed-out peer:
/// the frame that started it is activity, and the reply must still arrive.
/// `check --wait` is the real case; this is its transport-level regression.
#[tokio::test]
async fn a_slow_handler_does_not_trip_the_idle_timeout() {
    let dir = tempfile::tempdir().expect("temp");
    let (registry, _started) = slow_registry(dir.path(), Duration::from_millis(300));
    let auth: Arc<dyn DeviceAuth> = Arc::new(SeededDeviceAuth::with_token("tok-abc"));
    let (addr, task) = serve(shared_with_registry_idle(
        auth,
        registry,
        Duration::from_millis(100),
        Duration::from_secs(3600),
    ))
    .await;

    let (mut client, reply) = TestClient::connect(addr, token_auth("tok-abc"))
        .await
        .expect("handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");

    // The handler sleeps three times the idle timeout. Before the fix the
    // reply was still sealed, but the next loop turn closed the session.
    let request = json!({"id": "slow", "method": "test.slow"});
    send_sealed_request(&mut client, &request, KIND_TEXT).await;
    let reply = client.read_reply().await;
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["result"]["slept"], true);

    // The session must still be usable right after the slow handler.
    client.send_request("after-slow").await;
    assert_eq!(client.read_reply().await["ok"], true);
    task.abort();
}

/// A handler that runs longer than the re-validation interval is not a safe
/// place for a revoked credential to hide: the dispatch loop re-checks on the
/// timer, cancels the handler and closes with 4001.
#[tokio::test]
async fn a_long_handler_is_cancelled_when_its_credential_is_revoked() {
    let dir = tempfile::tempdir().expect("temp");
    let token = "lasting-token-slow-handler-abcdefghijklmnop";
    let (registry, device_id) = seed_lasting_device(dir.path(), token);
    let (slow, started) = slow_registry(dir.path(), Duration::from_secs(2));
    let auth: Arc<dyn DeviceAuth> = Arc::new(registry.clone());
    let (addr, task) = serve(shared_with_registry(auth, slow, Duration::from_millis(100))).await;

    let (mut client, reply) = TestClient::connect(addr, token_auth(token))
        .await
        .expect("handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");

    let request = json!({"id": "slow", "method": "test.slow"});
    send_sealed_request(&mut client, &request, KIND_TEXT).await;
    // Wait until the handler really is running, then revoke under it.
    tokio::time::timeout(Duration::from_secs(1), started.notified())
        .await
        .expect("the slow handler must start");
    assert!(registry.revoke(&device_id).expect("revoke"));

    expect_close(&mut client.socket, CLOSE_UNAUTHORIZED).await;
    task.abort();
}

/// Rotating an offer (`clear_pending_tickets`) must also end a session that is
/// already connected on an offer token: the ticket no longer exists.
#[tokio::test]
async fn rotating_offers_closes_an_open_offer_session() {
    let dir = tempfile::tempdir().expect("temp");
    let registry = DeviceRegistry::new(dir.path());
    let ticket = registry.issue_ticket(None, 600).expect("issue");
    let auth: Arc<dyn DeviceAuth> = Arc::new(registry.clone());
    let (addr, task) = serve(shared_with_data(auth, dir.path())).await;

    let (mut client, reply) = TestClient::connect(addr, token_auth(ticket.token.as_str()))
        .await
        .expect("handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");
    assert_eq!(registry.clear_pending_tickets().expect("rotate"), 1);

    client.send_request("after-rotate").await;
    expect_close(&mut client.socket, CLOSE_UNAUTHORIZED).await;
    task.abort();
}

/// A proof session re-verifies its key on the timer, so revoking the device
/// closes it even when it never sends another request.
#[tokio::test]
async fn a_revoked_proof_session_is_closed_by_the_timer() {
    let dir = tempfile::tempdir().expect("temp");
    let registry = DeviceRegistry::new(dir.path());
    let ticket = registry.issue_ticket(None, 600).expect("issue");
    let signing = SigningKey::from_bytes(&[41u8; 32]);
    let public = STANDARD.encode(signing.verifying_key().to_bytes());
    assert!(registry
        .set_public_key(&ticket.device_id, &public)
        .expect("register the key"));
    let auth: Arc<dyn DeviceAuth> = Arc::new(registry.clone());
    let (addr, task) = serve(shared_with_data_and_reauth(
        auth,
        dir.path(),
        Duration::from_millis(100),
    ))
    .await;

    let (mut client, reply) = TestClient::connect(addr, |hash| {
        let message = e2ee::device_proof_message("auth", hash);
        let signature = signing.sign(&message);
        json!({
            "type": "e2ee_auth",
            "v": 2,
            "transcriptHashB64": STANDARD.encode(hash),
            "deviceId": ticket.device_id,
            "deviceProofB64": STANDARD.encode(signature.to_bytes()),
        })
    })
    .await
    .expect("proof handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");

    assert!(registry.revoke(&ticket.device_id).expect("revoke"));
    // Send nothing: only the re-validation timer can close this session.
    let message = next_message(&mut client.socket).await;
    assert_eq!(
        close_code(&message),
        Some(CLOSE_UNAUTHORIZED),
        "a revoked proof session must be closed, got {message:?}"
    );
    task.abort();
}

/// A proof session whose registered key is replaced no longer verifies and is
/// closed by the timer.
#[tokio::test]
async fn a_replaced_proof_key_closes_the_session_by_the_timer() {
    let dir = tempfile::tempdir().expect("temp");
    let registry = DeviceRegistry::new(dir.path());
    let ticket = registry.issue_ticket(None, 600).expect("issue");
    let signing = SigningKey::from_bytes(&[43u8; 32]);
    let public = STANDARD.encode(signing.verifying_key().to_bytes());
    assert!(registry
        .set_public_key(&ticket.device_id, &public)
        .expect("register the key"));
    let auth: Arc<dyn DeviceAuth> = Arc::new(registry.clone());
    let (addr, task) = serve(shared_with_data_and_reauth(
        auth,
        dir.path(),
        Duration::from_millis(100),
    ))
    .await;

    let (mut client, reply) = TestClient::connect(addr, |hash| {
        let message = e2ee::device_proof_message("auth", hash);
        let signature = signing.sign(&message);
        json!({
            "type": "e2ee_auth",
            "v": 2,
            "transcriptHashB64": STANDARD.encode(hash),
            "deviceId": ticket.device_id,
            "deviceProofB64": STANDARD.encode(signature.to_bytes()),
        })
    })
    .await
    .expect("proof handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");

    let replacement = SigningKey::from_bytes(&[44u8; 32]);
    let replacement_public = STANDARD.encode(replacement.verifying_key().to_bytes());
    assert!(registry
        .set_public_key(&ticket.device_id, &replacement_public)
        .expect("replace the key"));

    let message = next_message(&mut client.socket).await;
    assert_eq!(
        close_code(&message),
        Some(CLOSE_UNAUTHORIZED),
        "a proof session with a replaced key must be closed, got {message:?}"
    );
    task.abort();
}

/// A registry file that becomes unreadable mid-session fails closed: the
/// credential can no longer be verified, so the timer closes the session.
#[tokio::test]
async fn a_corrupt_registry_file_closes_an_open_session() {
    let dir = tempfile::tempdir().expect("temp");
    let token = "lasting-token-corrupt-registry-abcdefghijkl";
    let (registry, _) = seed_lasting_device(dir.path(), token);
    let auth: Arc<dyn DeviceAuth> = Arc::new(registry.clone());
    let (addr, task) = serve(shared_with_data_and_reauth(
        auth,
        dir.path(),
        Duration::from_millis(100),
    ))
    .await;

    let (mut client, reply) = TestClient::connect(addr, token_auth(token))
        .await
        .expect("handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");

    std::fs::write(registry.path(), b"not json").expect("corrupt the registry");
    // Send nothing: only the re-validation timer can notice.
    let message = next_message(&mut client.socket).await;
    assert_eq!(
        close_code(&message),
        Some(CLOSE_UNAUTHORIZED),
        "a corrupt registry must close the session, got {message:?}"
    );
    task.abort();
}

/// A registry file that disappears mid-session also fails closed.
#[tokio::test]
async fn a_deleted_registry_file_closes_an_open_session() {
    let dir = tempfile::tempdir().expect("temp");
    let token = "lasting-token-deleted-registry-abcdefghijkl";
    let (registry, _) = seed_lasting_device(dir.path(), token);
    let auth: Arc<dyn DeviceAuth> = Arc::new(registry.clone());
    let (addr, task) = serve(shared_with_data_and_reauth(
        auth,
        dir.path(),
        Duration::from_millis(100),
    ))
    .await;

    let (mut client, reply) = TestClient::connect(addr, token_auth(token))
        .await
        .expect("handshake");
    assert_eq!(reply["type"], "e2ee_authenticated");

    std::fs::remove_file(registry.path()).expect("delete the registry");
    let message = next_message(&mut client.socket).await;
    assert_eq!(
        close_code(&message),
        Some(CLOSE_UNAUTHORIZED),
        "a deleted registry must close the session, got {message:?}"
    );
    task.abort();
}
