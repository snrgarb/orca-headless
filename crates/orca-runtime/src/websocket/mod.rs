//! The optional WebSocket transport with E2EE v2.
//!
//! Off unless `[websocket]` is configured. Each connection goes through the
//! stock CLI's handshake (hello → ready → sealed auth) before any RPC frame is
//! accepted, and authenticated requests use the same [`Registry`] as the unix
//! socket. Source-address policy (D6) is enforced before the hello is read.

pub mod device_auth;
pub mod e2ee;
pub mod limits;
pub mod source;
pub mod trace;

use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use orca_proto::{codes, envelope::keepalive_frame, Response, RpcError};
use serde_json::Value;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::time::{interval_at, Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{accept_async_with_config, WebSocketStream};
use zeroize::Zeroizing;

use crate::frame::{self, ParsedFrame};
use crate::registry::{CallContext, Registry};
use crate::server::{RuntimeInfo, ServerConfig};

use self::device_auth::DeviceAuth;
use self::e2ee::{
    decode_canonical_base64, Credential, E2eeKeypair, SessionKeys, DIRECTION_DESKTOP_TO_MOBILE,
    DIRECTION_MOBILE_TO_DESKTOP, KIND_BINARY, KIND_TEXT,
};
use self::limits::{AuthFailureLimiter, WebSocketLogs};
use self::source::SourcePolicy;
use self::trace::WireTrace;

/// Close code for an unauthenticated or refused connection.
pub const CLOSE_UNAUTHORIZED: u16 = 4001;
/// Close code after too many undecryptable/replayed frames.
pub const CLOSE_DECRYPT_FAILURES: u16 = 4003;
/// How many decrypt/replay failures are tolerated before closing.
pub const MAX_DECRYPT_FAILURES: u32 = 5;
/// Cap on any frame received before the sealed `e2ee_auth` succeeds.
///
/// tungstenite 0.24's `WebSocketStream` exposes `get_config` but not
/// `set_config` (the wrapped `WebSocket` is private), so the message limit
/// cannot be raised after auth. The wire cap is fixed at
/// [`PRE_AUTH_WIRE_MAX_BYTES`] and this stricter bound is enforced on the
/// received message length.
pub const PRE_AUTH_MAX_BYTES: usize = 16 * 1024;
/// Wire cap for one inbound WebSocket message, set at upgrade time.
///
/// The stock CLI seals **every** request and sends it as a base64 text frame, so
/// the bytes on the wire are `ceil(4/3 × (request + 42))`: a full 1 MiB request
/// becomes about 1.33 MiB, and base64's final padding block plus the sealed
/// header push the real figure to roughly 1.36 MiB. This cap is 1.5 MiB, so a
/// maximum-size request always fits inside the header, whatever framing the
/// client chooses.
///
/// The worst case while unauthenticated is one buffered message of 1.5 MiB per
/// connection, bounded by `max_connections` (64 by default): about 96 MiB,
/// instead of 4 MiB per connection (256 MiB). A message over this cap is a
/// tungstenite protocol error and the connection is closed; the 16 KiB
/// [`PRE_AUTH_MAX_BYTES`] check still bounds a parsed hello or auth frame.
pub const PRE_AUTH_WIRE_MAX_BYTES: usize = 1024 * 1024 + 512 * 1024;
/// Default cap on concurrent WebSocket connections (pre-auth hardening).
pub const DEFAULT_MAX_CONNECTIONS: usize = 64;
/// Concurrent refusal paths allowed at once. Refused peers never take a main
/// permit, so a flood of them cannot starve a permitted client.
pub const DEFAULT_REFUSED_CONNECTIONS: usize = 8;
/// Budget for one refusal: the WebSocket upgrade plus the 4001 close.
pub const REFUSED_TIMEOUT: Duration = Duration::from_secs(2);
/// A send or close may not block a session (and thus its permit) forever.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Default post-auth idle timeout: a session that sends nothing for this long
/// is closed so it does not hold a permit forever.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Default interval at which an open session re-reads its credential.
///
/// Authentication happens once, but revocation, ticket exchange, ticket expiry
/// and offer rotation all invalidate a credential while the socket is open. The
/// `orca-devices.json` file is tiny and re-read per check (the same read that
/// authentication uses), so a short interval keeps a revoked device's idle
/// session from outliving the decision by more than this long.
pub const DEFAULT_REAUTH_INTERVAL: Duration = Duration::from_secs(5);

/// The runtime's WebSocket settings.
#[derive(Debug, Clone)]
pub struct WebSocketSettings {
    pub listen: SocketAddr,
    pub policy: SourcePolicy,
    pub handshake_timeout: Duration,
    pub idle_timeout: Duration,
    pub write_timeout: Duration,
    pub max_connections: usize,
    /// How often an open session re-validates its credential while idle.
    pub reauth_interval: Duration,
    /// Opt-in metadata trace of one connection's wire events.
    pub wire_trace: bool,
}

impl WebSocketSettings {
    /// A direct address with the default policy and limits.
    pub fn new(listen: SocketAddr) -> Self {
        Self {
            listen,
            policy: SourcePolicy::default(),
            handshake_timeout: Duration::from_secs(12),
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            write_timeout: WRITE_TIMEOUT,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            reauth_interval: DEFAULT_REAUTH_INTERVAL,
            wire_trace: false,
        }
    }
}

struct Shared {
    info: RuntimeInfo,
    registry: Registry,
    server: ServerConfig,
    keypair: E2eeKeypair,
    auth: Arc<dyn DeviceAuth>,
    policy: SourcePolicy,
    handshake_timeout: Duration,
    idle_timeout: Duration,
    write_timeout: Duration,
    max_connections: usize,
    /// How often an open session re-validates its credential.
    reauth_interval: Duration,
    /// Failed-authentication budget per source address.
    auth_limits: AuthFailureLimiter,
    /// Opt-in metadata trace (`[logging] wire_trace`).
    wire_trace: bool,
}

/// What authenticated a session, kept so every request can be re-checked.
///
/// The transport re-reads the registry through [`DeviceAuth`] on each request:
/// a revoked device, a rotated token or an expired/exchanged ticket must end an
/// already-open session, not just refuse the next connection.
struct SessionAuth {
    device_id: String,
    credential: Credential,
}

/// The process-wide log gates: a peer that connects in a loop must not be able
/// to write one warning per attempt.
fn logs() -> &'static WebSocketLogs {
    static LOGS: std::sync::OnceLock<WebSocketLogs> = std::sync::OnceLock::new();
    LOGS.get_or_init(WebSocketLogs::default)
}

/// A WebSocket transport sharing the runtime's handler registry.
pub struct WebSocketServer {
    shared: Arc<Shared>,
}

impl WebSocketServer {
    pub fn new(
        info: RuntimeInfo,
        registry: Registry,
        server: ServerConfig,
        keypair: E2eeKeypair,
        auth: Arc<dyn DeviceAuth>,
        settings: WebSocketSettings,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                info,
                registry,
                server,
                keypair,
                auth,
                policy: settings.policy,
                handshake_timeout: settings.handshake_timeout,
                idle_timeout: settings.idle_timeout,
                write_timeout: settings.write_timeout,
                max_connections: settings.max_connections,
                // A zero interval would make `interval_at` panic; keep the
                // revalidation timer harmless if a caller forgets to set one.
                reauth_interval: settings.reauth_interval.max(Duration::from_millis(1)),
                auth_limits: AuthFailureLimiter::default(),
                wire_trace: settings.wire_trace,
            }),
        }
    }

    /// Bind the listener, returning it and the port actually bound (so port 0
    /// works in tests and the discovery file can publish the real endpoint).
    pub async fn bind(addr: SocketAddr) -> io::Result<(TcpListener, SocketAddr)> {
        let listener = TcpListener::bind(addr).await?;
        let local = listener.local_addr()?;
        Ok((listener, local))
    }

    /// Accept connections until `shutdown` resolves.
    pub async fn serve<S>(&self, listener: TcpListener, shutdown: S) -> io::Result<()>
    where
        S: Future<Output = ()>,
    {
        tokio::pin!(shutdown);
        // Two separate budgets: a source the policy refuses never takes a main
        // permit, so a flood of public peers cannot starve a permitted client.
        // `try_acquire` never queues: over a budget the connection is dropped
        // immediately instead of waiting.
        let permits = Arc::new(Semaphore::new(self.shared.max_connections));
        let refused = Arc::new(Semaphore::new(DEFAULT_REFUSED_CONNECTIONS));
        loop {
            tokio::select! {
                biased;
                () = &mut shutdown => return Ok(()),
                accepted = listener.accept() => match accepted {
                    Ok((stream, peer)) => {
                        let shared = Arc::clone(&self.shared);
                        let permits = Arc::clone(&permits);
                        let refused = Arc::clone(&refused);
                        tokio::spawn(async move {
                            serve_connection(stream, peer.ip(), shared, &permits, &refused).await;
                        });
                    }
                    Err(error) if is_transient(&error) => continue,
                    Err(error) => return Err(error),
                },
            }
        }
    }
}

/// Route one accepted socket to the main or the refusal budget.
///
/// The permit lives for the whole session and is released when the task ends,
/// so a session cannot outlive its slot. A refused peer gets a short, small
/// budget instead: this keeps the main permits free even under a public flood.
async fn serve_connection(
    stream: TcpStream,
    peer_ip: IpAddr,
    shared: Arc<Shared>,
    permits: &Arc<Semaphore>,
    refused: &Arc<Semaphore>,
) {
    let trace = WireTrace::new(shared.wire_trace, peer_ip);
    trace.accept();
    // Two reasons to refuse before any hello byte is read: D6's source policy,
    // and a source that already burnt its failed-authentication budget.
    let reason = if shared.policy.refuses(peer_ip) {
        Some("source address refused")
    } else if shared.auth_limits.blocked_for(peer_ip).is_some() {
        Some("too many failed authentication attempts")
    } else {
        None
    };
    if let Some(reason) = reason {
        let Ok(_permit) = Arc::clone(refused).try_acquire_owned() else {
            let (should_log, suppressed) = logs().refused_source.check(std::time::Instant::now());
            if should_log {
                tracing::warn!(
                    suppressed,
                    max = DEFAULT_REFUSED_CONNECTIONS,
                    "refused a WebSocket connection over the refusal budget"
                );
            }
            trace.refused("refusal budget exhausted");
            drop(stream);
            return;
        };
        refuse_connection(stream, peer_ip, reason, &trace).await;
        return;
    }

    let Ok(_permit) = Arc::clone(permits).try_acquire_owned() else {
        let (should_log, suppressed) = logs().over_cap.check(std::time::Instant::now());
        if should_log {
            tracing::warn!(
                suppressed,
                peer = %peer_ip,
                max = shared.max_connections,
                "refused a WebSocket connection over the concurrency cap"
            );
        }
        trace.refused("concurrency cap");
        // Dropping the stream closes it before the upgrade, so nothing is
        // buffered or queued.
        drop(stream);
        return;
    };
    handle_connection(stream, shared, peer_ip, &trace).await;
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

/// Refuse a source the policy rejects, without touching the main permits.
///
/// The upgrade is deliberately done first: the 4001 close code is a WebSocket
/// close frame and cannot be sent on a raw TCP stream. Policy is still
/// evaluated before any hello byte is read or parsed. The whole path is capped
/// by [`REFUSED_TIMEOUT`] so a peer that stalls the upgrade cannot hold the
/// small refusal budget for long.
async fn refuse_connection(
    stream: TcpStream,
    peer_ip: IpAddr,
    reason: &'static str,
    trace: &WireTrace,
) {
    tracing::debug!(%peer_ip, reason, "refused a WebSocket connection");
    let refusal = async {
        let config = WebSocketConfig {
            // A refused peer only needs the upgrade to receive the 4001 close;
            // keep its buffering at the small pre-auth hello cap.
            max_message_size: Some(PRE_AUTH_MAX_BYTES),
            max_frame_size: Some(PRE_AUTH_MAX_BYTES),
            ..WebSocketConfig::default()
        };
        let Ok(mut socket) = accept_async_with_config(stream, Some(config)).await else {
            trace.stage("upgrade", "failed");
            return;
        };
        trace.stage("upgrade", "ok");
        let _ = send_close(
            &mut socket,
            CLOSE_UNAUTHORIZED,
            reason,
            WRITE_TIMEOUT,
            trace,
        )
        .await;
    };
    let _ = tokio::time::timeout(REFUSED_TIMEOUT, refusal).await;
    trace.session_end(false);
}

async fn handle_connection(
    stream: TcpStream,
    shared: Arc<Shared>,
    peer_ip: IpAddr,
    trace: &WireTrace,
) {
    // The handshake timeout also bounds the WebSocket upgrade, so a peer that
    // opens TCP and stalls before completing the upgrade cannot pin a slot.
    // The upgrade-time wire cap is fixed here (tungstenite cannot raise it after
    // auth), so it bounds the pre-auth buffering as well as every later frame.
    let config = WebSocketConfig {
        max_message_size: Some(PRE_AUTH_WIRE_MAX_BYTES),
        max_frame_size: Some(PRE_AUTH_WIRE_MAX_BYTES),
        ..WebSocketConfig::default()
    };
    let upgraded = tokio::time::timeout(
        shared.handshake_timeout,
        accept_async_with_config(stream, Some(config)),
    )
    .await;
    let Ok(Ok(mut socket)) = upgraded else {
        trace.stage("upgrade", "failed");
        trace.session_end(true);
        return;
    };
    trace.stage("upgrade", "ok");

    match run_session(&mut socket, &shared, peer_ip, trace).await {
        Ok(()) => {
            // The peer may already be gone or have stopped reading. A graceful
            // close waits on the peer (and writes into a full send queue), so
            // bound it exactly like a send; otherwise it pins the permit.
            let _ = tokio::time::timeout(shared.write_timeout, socket.close(None)).await;
            trace.session_end(false);
        }
        Err(_) => {
            // A send timed out (or the stream failed): the socket is already in
            // an error state, so a graceful close would block again. Drop it and
            // release the permit immediately.
            drop(socket);
            trace.session_end(true);
        }
    }
}

/// The handshake and the request loop. Returns after sending a close frame.
async fn run_session(
    socket: &mut WebSocketStream<TcpStream>,
    shared: &Shared,
    peer_ip: IpAddr,
    trace: &WireTrace,
) -> io::Result<()> {
    let timeout = shared.write_timeout;
    let Some(message) = receive_message(socket, shared.handshake_timeout).await? else {
        trace.stage_reason("hello", "failed", "handshake timed out");
        send_close(
            socket,
            CLOSE_UNAUTHORIZED,
            "handshake timed out",
            timeout,
            trace,
        )
        .await?;
        return Ok(());
    };
    if message.len() > PRE_AUTH_MAX_BYTES {
        tracing::debug!(bytes = message.len(), "refused an oversized pre-auth hello");
        trace.stage_reason(
            "hello",
            "failed",
            &format!("handshake frame too large: {} bytes", message.len()),
        );
        send_close(
            socket,
            CLOSE_UNAUTHORIZED,
            "handshake frame too large",
            timeout,
            trace,
        )
        .await?;
        return Ok(());
    }
    let hello_bytes = message.len();
    let hello_is_data = matches!(message, Message::Text(_) | Message::Binary(_));
    let Some(hello_value) = control_json(socket, message, timeout).await? else {
        trace.stage_reason(
            "hello",
            "failed",
            if hello_is_data {
                "the hello frame is not valid JSON"
            } else {
                "the hello frame is not text or binary"
            },
        );
        send_close(
            socket,
            CLOSE_UNAUTHORIZED,
            "handshake timed out",
            timeout,
            trace,
        )
        .await?;
        return Ok(());
    };
    trace.hello(&hello_value, hello_bytes);
    let hello = match e2ee::validate_hello(&hello_value) {
        Ok(hello) => hello,
        Err(reason) => {
            tracing::debug!(reason, "refused the E2EE hello");
            trace.stage_reason("hello", "refused", &reason);
            send_close(socket, CLOSE_UNAUTHORIZED, &reason, timeout, trace).await?;
            return Ok(());
        }
    };
    trace.stage("hello", "ok");

    // Refuse a non-contributory key exchange (all-zero or low-order client
    // key) before any key is derived or `e2ee_ready` is sent.
    // `shared_key` returns a `Zeroizing` buffer so the caller's copy is wiped
    // when the schedule is derived (a plain `[u8; 32]` is `Copy`).
    let Some(shared_secret) = shared.keypair.shared_key(&hello.client_public_key) else {
        tracing::debug!("refused a non-contributory client public key");
        trace.stage_reason("hello", "refused", "weak client public key");
        send_close(
            socket,
            CLOSE_UNAUTHORIZED,
            "weak client public key",
            timeout,
            trace,
        )
        .await?;
        return Ok(());
    };

    let desktop_nonce = random_nonce()?;
    let transcript = e2ee::transcript(
        &hello,
        &shared.keypair.public_key(),
        &hello.client_nonce,
        &desktop_nonce,
        &hello.context,
    );
    let keys = e2ee::derive_session_keys(
        shared_secret,
        &hello.client_nonce,
        &desktop_nonce,
        &transcript,
    );
    let ready = e2ee::Ready {
        desktop_public_key: shared.keypair.public_key(),
        client_nonce: hello.client_nonce,
        desktop_nonce,
        context: hello.context.clone(),
    };
    let ready_json = ready.to_json().to_string();
    let ready_bytes = ready_json.len();
    send_message(socket, Message::Text(ready_json), timeout).await?;
    trace.e2ee("e2ee_ready", ready_bytes);
    trace.stage("ready", "sent");

    let mut inbound = 0u64;
    let mut outbound = 0u64;
    let Some(session) =
        authenticate(socket, shared, &keys, &mut inbound, &mut outbound, trace).await?
    else {
        // One source guessing tokens is what the limiter is for: count the
        // attempt, then close. Ten inside a minute and the next connection is
        // refused before the hello.
        shared.auth_limits.record_failure(peer_ip);
        trace.stage("auth", "failed");
        send_close(socket, CLOSE_UNAUTHORIZED, "unauthorized", timeout, trace).await?;
        return Ok(());
    };
    shared.auth_limits.record_success(peer_ip);
    trace.stage("auth", "ok");

    request_loop(
        socket, shared, &keys, inbound, outbound, &session, peer_ip, trace,
    )
    .await
}

/// Read the sealed `e2ee_auth`, verify it, and send the sealed reply.
///
/// Returns `Ok(None)` when the credentials are wrong or the frame never arrived;
/// the caller counts that as a failed attempt and closes with 4001. A frame that
/// cannot be decrypted is treated the same way: the handshake is not yet a
/// session, so there is nothing else to rate-limit.
///
/// On success the credential itself is kept in [`SessionAuth`] so every later
/// request can re-run the same registry read (see [`revalidate_session`]).
async fn authenticate(
    socket: &mut WebSocketStream<TcpStream>,
    shared: &Shared,
    keys: &SessionKeys,
    inbound: &mut u64,
    outbound: &mut u64,
    trace: &WireTrace,
) -> io::Result<Option<SessionAuth>> {
    let Some(message) = receive_message(socket, shared.handshake_timeout).await? else {
        return Ok(None);
    };
    trace.e2ee("e2ee_auth", message.len());
    // The sealed auth frame is also pre-auth: apply the same 16 KiB cap the
    // upgrade-time message limit cannot re-apply mid-stream.
    if message.len() > PRE_AUTH_MAX_BYTES {
        let (should_log, suppressed) = logs().over_cap.check(std::time::Instant::now());
        if should_log {
            tracing::warn!(
                bytes = message.len(),
                suppressed,
                "refused an oversized pre-auth auth frame"
            );
        }
        trace.stage_reason("auth", "refused", "auth frame too large");
        return Ok(None);
    }
    let sealed = match message {
        Message::Text(text) => decode_canonical_base64(&text),
        Message::Binary(bytes) => Some(bytes),
        Message::Ping(payload) => {
            send_message(socket, Message::Pong(payload), shared.write_timeout).await?;
            return Ok(None);
        }
        _ => None,
    };
    let Some(sealed) = sealed else {
        reject_auth(
            socket,
            keys,
            outbound,
            "auth frame is not canonical base64",
            shared.write_timeout,
            trace,
        )
        .await?;
        return Ok(None);
    };
    let Some(payload) = e2ee::open_frame(
        &keys.mobile_to_desktop,
        &keys.session_id,
        DIRECTION_MOBILE_TO_DESKTOP,
        KIND_TEXT,
        *inbound,
        &sealed,
    )
    .map(Zeroizing::new) else {
        reject_auth(
            socket,
            keys,
            outbound,
            "auth frame did not decrypt",
            shared.write_timeout,
            trace,
        )
        .await?;
        return Ok(None);
    };
    *inbound += 1;

    // Parse the decrypted payload straight into the auth struct, and wipe the
    // plaintext buffer when this function returns either way.
    let Ok(auth) = e2ee::parse_auth_bytes(&payload) else {
        reject_auth(
            socket,
            keys,
            outbound,
            "malformed e2ee_auth",
            shared.write_timeout,
            trace,
        )
        .await?;
        return Ok(None);
    };
    if !constant_time_equal(&auth.transcript_hash, &keys.transcript_hash) {
        reject_auth(
            socket,
            keys,
            outbound,
            "transcript mismatch",
            shared.write_timeout,
            trace,
        )
        .await?;
        return Ok(None);
    }

    match verify_credential(shared, keys, auth.credential.clone()).await {
        Some(device_id) => {
            let reply = e2ee::authenticated_reply(&keys.transcript_hash).to_string();
            send_sealed_text(socket, keys, outbound, &reply, shared.write_timeout, trace).await?;
            Ok(Some(SessionAuth {
                device_id,
                credential: auth.credential,
            }))
        }
        None => {
            reject_auth(
                socket,
                keys,
                outbound,
                "unknown device credential",
                shared.write_timeout,
                trace,
            )
            .await?;
            Ok(None)
        }
    }
}

/// Verify a token or proof off the async executor.
///
/// The file-backed registry reads and parses `orca-devices.json` on every
/// attempt (deliberately, so a revoked token is refused on the next attempt),
/// so it must not run on a runtime worker thread.
async fn verify_credential(
    shared: &Shared,
    keys: &SessionKeys,
    credential: Credential,
) -> Option<String> {
    let auth = Arc::clone(&shared.auth);
    let verified = match credential {
        Credential::Token(token) => {
            tokio::task::spawn_blocking(move || auth.verify_token(token.as_str()))
                .await
                .unwrap_or(None)
        }
        Credential::Proof {
            device_id,
            signature,
        } => {
            let message = e2ee::device_proof_message("auth", &keys.transcript_hash);
            tokio::task::spawn_blocking(move || auth.verify_proof(&device_id, &message, &signature))
                .await
                .unwrap_or(None)
        }
    };
    if let Some(device_id) = verified.as_ref() {
        let auth = Arc::clone(&shared.auth);
        let device_id = device_id.clone();
        // Best-effort: a failure to record `lastSeenAt` never denies a session.
        let _ = tokio::task::spawn_blocking(move || auth.note_authentication(&device_id)).await;
    }
    verified
}

/// Re-run the authentication check for an already-open session.
///
/// The registry is re-read (per the [`DeviceAuth`] contract), so this observes a
/// revoke, a rotated token, an exchanged or expired offer ticket, or an offer
/// rotated away with `pairing.createOffer {rotate: true}`. It runs on
/// `spawn_blocking` because it is a file read, exactly like authentication, and
/// is deliberately cheap: `orca-devices.json` is capped at 1 MiB, a token check
/// hashes the presented token once, and a proof session repeats the Ed25519
/// verification it authenticated with.
async fn revalidate_session(shared: &Shared, keys: &SessionKeys, session: &SessionAuth) -> bool {
    let auth = Arc::clone(&shared.auth);
    let expected = session.device_id.clone();
    let verified = match &session.credential {
        Credential::Token(token) => {
            let token = token.clone();
            tokio::task::spawn_blocking(move || auth.verify_token(token.as_str()))
                .await
                .unwrap_or(None)
        }
        Credential::Proof {
            device_id,
            signature,
        } => {
            // The proof is over the original transcript, so replaying the same
            // message is enough to prove the key is still registered on a
            // device that still exists and is not revoked.
            let device_id = device_id.clone();
            let signature = signature.clone();
            let message = e2ee::device_proof_message("auth", &keys.transcript_hash);
            tokio::task::spawn_blocking(move || auth.verify_proof(&device_id, &message, &signature))
                .await
                .unwrap_or(None)
        }
    };
    verified.as_deref() == Some(expected.as_str())
}

async fn reject_auth(
    socket: &mut WebSocketStream<TcpStream>,
    keys: &SessionKeys,
    outbound: &mut u64,
    reason: &str,
    timeout: Duration,
    trace: &WireTrace,
) -> io::Result<()> {
    let (should_log, suppressed) = logs().auth_failure.check(std::time::Instant::now());
    if should_log {
        tracing::info!(reason, suppressed, "rejected E2EE authentication");
    }
    trace.stage_reason("auth", "rejected", reason);
    let reply = e2ee::auth_rejection(codes::UNAUTHORIZED, reason).to_string();
    send_sealed_text(socket, keys, outbound, &reply, timeout, trace).await
}

/// Serve sealed RPC frames until the peer closes or fails too often.
#[allow(clippy::too_many_arguments)] // socket, shared, keys, counters, payload, session, peer, trace
async fn request_loop(
    socket: &mut WebSocketStream<TcpStream>,
    shared: &Shared,
    keys: &SessionKeys,
    mut inbound: u64,
    mut outbound: u64,
    session: &SessionAuth,
    peer_ip: IpAddr,
    trace: &WireTrace,
) -> io::Result<()> {
    let mut failures = 0u32;
    // A quiet session still holds a permit and a live credential, so re-check
    // it on a short timer as well as before every request.
    let mut reauth = interval_at(
        Instant::now() + shared.reauth_interval,
        shared.reauth_interval,
    );
    reauth.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // The idle clock starts when the session goes quiet and is reset by every
    // frame the peer sends — the same thing OR-08b's per-read timeout measured.
    // It is an absolute deadline rather than a fresh `receive_message` timeout,
    // so the re-authentication ticks do not restart it.
    let mut last_activity = Instant::now();
    loop {
        // An authenticated session that goes quiet is closed after the idle
        // timeout instead of pinning a connection permit forever.
        let idle_deadline = last_activity + shared.idle_timeout;
        let message = tokio::select! {
            biased;
            _ = reauth.tick() => {
                if !revalidate_session(shared, keys, session).await {
                    return close_credential_expired(socket, shared.write_timeout, trace).await;
                }
                continue;
            }
            received = socket.next() => match received {
                Some(Ok(message)) => message,
                Some(Err(error)) => return Err(io::Error::other(error)),
                None => {
                    trace.close("client", 1005, "no close frame");
                    return Ok(());
                }
            },
            () = tokio::time::sleep_until(idle_deadline) => {
                trace.close("server", 1000, "idle timeout");
                return Ok(());
            }
        };
        // Only a frame from the peer counts as activity, exactly as before: a
        // Ping/Pong or a control frame that arrived is still a live peer.
        last_activity = Instant::now();
        let payload = match message {
            Message::Text(text) => {
                trace.frame_in("text", text.len());
                let Some(bytes) = decode_canonical_base64(&text) else {
                    trace.frame_note("undecryptable", text.len());
                    failures += 1;
                    if failures >= MAX_DECRYPT_FAILURES {
                        return close_after_failures(socket, shared.write_timeout, trace).await;
                    }
                    continue;
                };
                match e2ee::open_frame(
                    &keys.mobile_to_desktop,
                    &keys.session_id,
                    DIRECTION_MOBILE_TO_DESKTOP,
                    KIND_TEXT,
                    inbound,
                    &bytes,
                ) {
                    Some(payload) => payload,
                    None => {
                        trace.frame_note("undecryptable", text.len());
                        failures += 1;
                        if failures >= MAX_DECRYPT_FAILURES {
                            return close_after_failures(socket, shared.write_timeout, trace).await;
                        }
                        continue;
                    }
                }
            }
            Message::Binary(bytes) => {
                trace.frame_in("binary", bytes.len());
                match e2ee::open_frame(
                    &keys.mobile_to_desktop,
                    &keys.session_id,
                    DIRECTION_MOBILE_TO_DESKTOP,
                    KIND_BINARY,
                    inbound,
                    &bytes,
                ) {
                    Some(payload) => payload,
                    None => {
                        trace.frame_note("undecryptable", bytes.len());
                        failures += 1;
                        if failures >= MAX_DECRYPT_FAILURES {
                            return close_after_failures(socket, shared.write_timeout, trace).await;
                        }
                        continue;
                    }
                }
            }
            Message::Ping(payload) => {
                trace.frame_in("ping", payload.len());
                send_message(socket, Message::Pong(payload), shared.write_timeout).await?;
                continue;
            }
            Message::Pong(payload) => {
                trace.frame_in("pong", payload.len());
                continue;
            }
            Message::Close(frame) => {
                trace.frame_in("close", 0);
                match &frame {
                    Some(frame) => trace.close("client", u16::from(frame.code), &frame.reason),
                    None => trace.close("client", 1005, ""),
                }
                send_message(socket, Message::Close(frame), shared.write_timeout).await?;
                return Ok(());
            }
            Message::Frame(_) => continue,
        };

        // The counter is only consumed by a frame that authenticated.
        inbound += 1;
        // Mirror the unix transport's limit: reply once and stop reading.
        if payload.len() > shared.server.max_request_bytes {
            let reply = Response::failure(
                frame::UNKNOWN_ID,
                RpcError::new(codes::REQUEST_TOO_LARGE, frame::REQUEST_TOO_LARGE),
                &shared.info.runtime_id,
            );
            send_sealed_text(
                socket,
                keys,
                &mut outbound,
                &reply.to_line(),
                shared.write_timeout,
                trace,
            )
            .await?;
            trace.close("server", 1009, "request over the transport limit");
            return Ok(());
        }
        // Authentication is not a one-time decision: the same registry read is
        // repeated before every dispatched request, so a credential that was
        // revoked, exchanged, expired or rotated away cannot answer even once
        // after the change.
        if !revalidate_session(shared, keys, session).await {
            return close_credential_expired(socket, shared.write_timeout, trace).await;
        }
        dispatch(
            socket,
            shared,
            keys,
            &mut outbound,
            &payload,
            session,
            peer_ip,
            trace,
        )
        .await?;
        // A handler can legitimately run longer than `idle_timeout` (`check
        // --wait` is exactly that). The frame that started it is activity, and
        // the session is active again once the handler returns, so restart the
        // idle clock instead of closing on the next loop turn.
        last_activity = Instant::now();
    }
}

/// Close a session whose credential stopped being valid after authentication.
async fn close_credential_expired(
    socket: &mut WebSocketStream<TcpStream>,
    timeout: Duration,
    trace: &WireTrace,
) -> io::Result<()> {
    send_close(
        socket,
        CLOSE_UNAUTHORIZED,
        "the device credential is no longer valid",
        timeout,
        trace,
    )
    .await
}

async fn close_after_failures(
    socket: &mut WebSocketStream<TcpStream>,
    timeout: Duration,
    trace: &WireTrace,
) -> io::Result<()> {
    let (should_log, suppressed) = logs().bad_frame.check(std::time::Instant::now());
    if should_log {
        tracing::warn!(
            suppressed,
            "closing a WebSocket session after too many bad frames"
        );
    }
    send_close(
        socket,
        CLOSE_DECRYPT_FAILURES,
        "too many undecryptable frames",
        timeout,
        trace,
    )
    .await
}

/// Run one decrypted request through the shared registry, sealing the reply.
#[allow(clippy::too_many_arguments)] // socket, shared, keys, counters, payload, session, peer, trace
async fn dispatch(
    socket: &mut WebSocketStream<TcpStream>,
    shared: &Shared,
    keys: &SessionKeys,
    outbound: &mut u64,
    payload: &[u8],
    session: &SessionAuth,
    peer_ip: IpAddr,
    trace: &WireTrace,
) -> io::Result<()> {
    match frame::parse_frame(payload) {
        ParsedFrame::Reject { id, error } => {
            trace.rejected_frame(&id, &error.code);
            let reply = Response::failure(id, error, &shared.info.runtime_id);
            send_sealed_text(
                socket,
                keys,
                outbound,
                &reply.to_line(),
                shared.write_timeout,
                trace,
            )
            .await
        }
        ParsedFrame::Request(request) => {
            // `authToken` in the envelope is ignored here: the device is
            // authenticated by the E2EE session, not by the local token.
            let envelope = crate::registry::OrchestrationEnvelope::from_extra(&request.extra);
            let context = CallContext::remote(&session.device_id).with_orchestration(envelope);
            let method = request.method;
            trace.request(&request.id, &method, request.params.as_ref());
            let Some(handler) = shared.registry.call_from(&context, &method, request.params) else {
                trace.unsupported(&request.id, &method);
                let error = RpcError::new(
                    codes::METHOD_NOT_FOUND,
                    format!("Method {method} is not supported by orca-rs"),
                );
                let reply = Response::failure(request.id, error, &shared.info.runtime_id);
                return send_sealed_text(
                    socket,
                    keys,
                    outbound,
                    &reply.to_line(),
                    shared.write_timeout,
                    trace,
                )
                .await;
            };

            let started = Instant::now();
            let subscription = subscription_state(&method);
            let mut task = tokio::spawn(handler);
            let interval = shared.server.keepalive_interval;
            let mut ticker = interval_at(Instant::now() + interval, interval);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
            // Re-check the credential while the handler runs, so a revoke or a
            // ticket rotation cancels a long call instead of waiting for it to
            // return and answer its queue of requests.
            let mut reauth = interval_at(
                Instant::now() + shared.reauth_interval,
                shared.reauth_interval,
            );
            reauth.set_missed_tick_behavior(MissedTickBehavior::Delay);
            // Set when a revalidation tick fails while a ticket exchange runs.
            // The exchange is allowed to finish so its registry write and its
            // reply stay atomic; the session is closed right after the reply.
            let mut reauth_failed = false;
            loop {
                tokio::select! {
                    joined = &mut task => {
                        let result = match joined {
                            Ok(result) => result,
                            Err(_) => Err(RpcError::new(codes::INTERNAL_ERROR, frame::INTERNAL_FAILURE)),
                        };
                        // A refused ticket exchange is a credential-guessing
                        // attempt: count it against the source's budget like a
                        // failed authentication, so "already registered" cannot
                        // be used as a free oracle.
                        if method == "pairing.exchangeTicket"
                            && result
                                .as_ref()
                                .err()
                                .is_some_and(|error| error.code == codes::UNAUTHORIZED)
                        {
                            shared.auth_limits.record_failure(peer_ip);
                        }
                        if reauth_failed && result.is_err() {
                            // The exchange's own locked read refused a spent or
                            // revoked ticket. Nothing was registered, so do not
                            // answer on the dead session.
                            trace.response(
                                &request.id,
                                &method,
                                &result,
                                started.elapsed().as_millis(),
                            );
                            return close_credential_expired(socket, shared.write_timeout, trace)
                                .await;
                        }
                        trace.response(
                            &request.id,
                            &method,
                            &result,
                            started.elapsed().as_millis(),
                        );
                        if let (Some(state), Ok(_)) = (subscription, &result) {
                            trace.subscription(state, &method, &request.id);
                        }
                        let reply = match result {
                            Ok(result) => Response::success(request.id, result, &shared.info.runtime_id),
                            Err(error) => Response::failure(request.id, error, &shared.info.runtime_id),
                        };
                        send_sealed_text(
                            socket,
                            keys,
                            outbound,
                            &reply.to_line(),
                            shared.write_timeout,
                            trace,
                        )
                        .await?;
                        if reauth_failed {
                            // The reply above carries the committed exchange
                            // result; the old ticket is spent, so the session
                            // ends now and the client reconnects with the new
                            // token.
                            return close_credential_expired(socket, shared.write_timeout, trace)
                                .await;
                        }
                        return Ok(());
                    }
                    _ = ticker.tick() => {
                        let keepalive = keepalive_frame().to_string();
                        send_sealed_text(
                            socket,
                            keys,
                            outbound,
                            &keepalive,
                            shared.write_timeout,
                            trace,
                        )
                        .await?;
                    }
                    _ = reauth.tick() => {
                        if !revalidate_session(shared, keys, session).await {
                            // A ticket exchange commits its registry write on a
                            // blocking thread under the registry lock, so
                            // aborting here could drop the reply after the
                            // device is already registered: the client would
                            // cache a lasting token while being told 4001.
                            // Let the exchange finish and answer; the session is
                            // closed right after its reply (or immediately when
                            // its own locked read refused the ticket).
                            #[cfg(test)]
                            if method == "pairing.exchangeTicket" {
                                crate::pairing::registry::exchange_gate::record_failure(
                                    &session.device_id,
                                );
                            }
                            if method == "pairing.exchangeTicket" {
                                reauth_failed = true;
                                continue;
                            }
                            // Cancel any other in-flight handler: its result
                            // must not be sent on a session whose credential is
                            // gone.
                            task.abort();
                            return close_credential_expired(socket, shared.write_timeout, trace)
                                .await;
                        }
                    }
                }
            }
        }
    }
}

async fn send_sealed_text(
    socket: &mut WebSocketStream<TcpStream>,
    keys: &SessionKeys,
    outbound: &mut u64,
    text: &str,
    timeout: Duration,
    trace: &WireTrace,
) -> io::Result<()> {
    let frame = e2ee::seal_frame(
        &keys.desktop_to_mobile,
        &keys.session_id,
        DIRECTION_DESKTOP_TO_MOBILE,
        KIND_TEXT,
        *outbound,
        text.as_bytes(),
    );
    let Some(frame) = frame else {
        return Err(io::Error::other("could not seal an E2EE frame"));
    };
    *outbound += 1;
    let sealed = STANDARD.encode(frame);
    let bytes = sealed.len();
    send_message(socket, Message::Text(sealed), timeout).await?;
    trace.frame_out("text", bytes);
    Ok(())
}

/// Classify a method that opens or closes a subscription, for the trace.
fn subscription_state(method: &str) -> Option<&'static str> {
    let lower = method.to_ascii_lowercase();
    if lower.ends_with("unsubscribe") || lower.ends_with("unsubscribeall") {
        Some("closed")
    } else if lower.ends_with("subscribe") || lower.ends_with("subscribeall") {
        Some("opened")
    } else {
        None
    }
}

async fn send_message(
    socket: &mut WebSocketStream<TcpStream>,
    message: Message,
    timeout: Duration,
) -> io::Result<()> {
    match tokio::time::timeout(timeout, socket.send(message)).await {
        Ok(result) => result.map_err(io::Error::other),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "WebSocket write timed out",
        )),
    }
}

async fn send_close(
    socket: &mut WebSocketStream<TcpStream>,
    code: u16,
    reason: &str,
    timeout: Duration,
    trace: &WireTrace,
) -> io::Result<()> {
    trace.close("server", code, reason);
    // A close frame's reason is capped at 123 bytes by the RFC; truncate on a
    // character boundary so a long validation message cannot break the close.
    let mut limit = reason.len().min(120);
    while limit > 0 && !reason.is_char_boundary(limit) {
        limit -= 1;
    }
    let frame = Message::Close(Some(CloseFrame {
        code: CloseCode::Library(code),
        reason: reason[..limit].to_owned().into(),
    }));
    // A peer that stops reading must not hold the task (and its permit) in a
    // blocking write forever. Report a timeout as an error so the caller drops
    // the socket instead of trying a second, graceful close on a dead stream.
    tokio::time::timeout(timeout, socket.send(frame))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "WebSocket close timed out"))?
        .map_err(io::Error::other)?;
    tokio::time::timeout(timeout, socket.flush())
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "WebSocket flush timed out"))?
        .map_err(io::Error::other)
}

async fn receive_message(
    socket: &mut WebSocketStream<TcpStream>,
    timeout: Duration,
) -> io::Result<Option<Message>> {
    match tokio::time::timeout(timeout, socket.next()).await {
        Ok(Some(Ok(message))) => Ok(Some(message)),
        Ok(Some(Err(error))) => Err(io::Error::other(error)),
        Ok(None) => Ok(None),
        Err(_) => Ok(None),
    }
}

/// Parse one plain JSON control frame (the hello). Anything else is a
/// handshake failure, not a request.
async fn control_json(
    socket: &mut WebSocketStream<TcpStream>,
    message: Message,
    timeout: Duration,
) -> io::Result<Option<Value>> {
    match message {
        Message::Text(text) => Ok(serde_json::from_str(&text).ok()),
        Message::Binary(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
        Message::Ping(payload) => {
            send_message(socket, Message::Pong(payload), timeout).await?;
            Ok(None)
        }
        _ => Ok(None),
    }
}

fn random_nonce() -> io::Result<[u8; e2ee::KEY_LEN]> {
    let mut nonce = [0u8; e2ee::KEY_LEN];
    getrandom::fill(&mut nonce).map_err(|error| io::Error::other(error.to_string()))?;
    Ok(nonce)
}

fn constant_time_equal(left: &[u8], right: &[u8]) -> bool {
    use subtle::ConstantTimeEq;
    left.ct_eq(right).into()
}

#[cfg(test)]
mod tests;
