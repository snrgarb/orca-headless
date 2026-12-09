//! Pairing RPCs: offer creation, ticket exchange and the device registry admin.
//!
//! Two permissions keep the surface honest:
//!
//! - [`Visibility::LocalOnly`] — `pairing.createOffer` and the
//!   `orcaRs.devices.*` methods — reachable only from the unix socket, whose
//!   caller holds the runtime's local `authToken`. A paired device must not be
//!   able to mint pairing links or revoke other devices.
//! - [`Visibility::Any`] — `pairing.exchangeTicket` and
//!   `pairing.registerDeviceKey` — only meaningful after `e2ee_auth`, so the
//!   handler refuses a caller that has no device id.

use orca_proto::{codes, RpcError, RuntimeFile};
use serde_json::{json, Value};

use crate::pairing::offer::{endpoint_with_address, SCOPE_RUNTIME};
use crate::pairing::registry::{
    DeviceRegistry, ExchangeError, DEFAULT_TICKET_TTL_SECONDS, MAX_TOKEN_CHARS,
};
use crate::pairing::{build_offer, pairing_url};
use crate::registry::{CallContext, HandlerContext, Registry, Visibility};
use crate::websocket::e2ee::E2eeKeypair;

/// Shortest device token accepted by `pairing.exchangeTicket`.
///
/// The stock CLI generates 24 random bytes as 48 hex characters. 32 characters
/// is at least 128 bits of base64url (or 128 bits of hex), the floor for a
/// credential that is about to live in a config file indefinitely.
const MIN_TOKEN_CHARS: usize = 32;
/// Longest pairing ticket lifetime accepted from a caller.
const MAX_TICKET_TTL_SECONDS: u64 = 60 * 60;
/// Longest stored device name, in characters, after control characters are
/// stripped.
const MAX_DEVICE_NAME_CHARS: usize = 64;

/// Register every pairing method.
pub fn register(registry: &mut Registry, context: &HandlerContext) {
    let create = context.clone();
    registry.register_scoped(
        "pairing.createOffer",
        Visibility::LocalOnly,
        move |_call, params| create_offer(create.clone(), params),
    );
    let exchange = context.clone();
    registry.register_scoped(
        "pairing.exchangeTicket",
        Visibility::Any,
        move |call, params| exchange_ticket(exchange.clone(), call, params),
    );
    let key = context.clone();
    registry.register_scoped(
        "pairing.registerDeviceKey",
        Visibility::Any,
        move |call, params| register_device_key(key.clone(), call, params),
    );
    let list = context.clone();
    registry.register_scoped(
        "orcaRs.devices.list",
        Visibility::LocalOnly,
        move |_call, _params| {
            let list = list.clone();
            async move { list_devices(list).await }
        },
    );
    let revoke = context.clone();
    registry.register_scoped(
        "orcaRs.devices.revoke",
        Visibility::LocalOnly,
        move |_call, params| {
            let revoke = revoke.clone();
            async move { revoke_device(revoke, params).await }
        },
    );
}

async fn create_offer(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let params = params.unwrap_or_else(|| json!({}));
    let scope = params
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or(SCOPE_RUNTIME);
    if scope == "mobile" {
        return Err(invalid_argument(
            "mobile pairing is not available in orca-rs; use --scope runtime",
        ));
    }
    if scope != SCOPE_RUNTIME {
        return Err(invalid_argument(format!(
            "unknown pairing scope {scope:?}; orca-rs supports runtime scope only"
        )));
    }
    if params.get("relay").and_then(Value::as_bool) == Some(true) {
        return Err(invalid_argument(
            "relay pairing is not available in orca-rs",
        ));
    }
    if params.get("grantDesktopControl").and_then(Value::as_bool) == Some(true) {
        return Err(invalid_argument(
            "granting desktop control is not available in orca-rs",
        ));
    }
    let address = params
        .get("address")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let rotate = params.get("rotate").and_then(Value::as_bool) == Some(true);
    let ttl_seconds = params
        .get("ticketTtlSeconds")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_TICKET_TTL_SECONDS);
    if ttl_seconds == 0 || ttl_seconds > MAX_TICKET_TTL_SECONDS {
        return Err(invalid_argument(format!(
            "ticketTtlSeconds must be between 1 and {MAX_TICKET_TTL_SECONDS}"
        )));
    }

    // The published endpoint is the one the runtime really bound (a port of 0
    // is resolved by then), and the host key is the one the WebSocket
    // transport loaded. Both come from the data folder so this handler needs no
    // extra startup wiring.
    let Some(published) = websocket_endpoint(&context)? else {
        return Ok(unavailable(
            "websocket-disabled",
            "The WebSocket transport is not enabled on this runtime. Add a [websocket] section to the orca-rs config and restart it.",
        ));
    };
    let endpoint = endpoint_with_address(&published, address)
        .map_err(|error| invalid_argument(error.to_string()))?;
    let keypair = E2eeKeypair::load_or_create(&context.data_dir).map_err(|error| {
        RpcError::new(
            codes::INTERNAL_ERROR,
            format!("could not load the host E2EE keypair: {error}"),
        )
    })?;
    // The registry is file-backed (flock, fsync, rename), so it runs on the
    // blocking pool rather than stalling a runtime worker.
    let data_dir = context.data_dir.clone();
    if rotate {
        tokio::task::spawn_blocking(move || DeviceRegistry::new(&data_dir).clear_pending_tickets())
            .await
            .map_err(|error| state_error("clear pending pairing tickets", error))?
            .map_err(|error| state_error("clear pending pairing tickets", error))?;
    }
    let data_dir = context.data_dir.clone();
    let ticket = tokio::task::spawn_blocking(move || {
        DeviceRegistry::new(&data_dir).issue_ticket(None, ttl_seconds)
    })
    .await
    .map_err(|error| state_error("issue a pairing ticket", error))?
    .map_err(|error| state_error("issue a pairing ticket", error))?;
    let offer = build_offer(
        &endpoint,
        ticket.token.as_str(),
        &keypair.public_key_b64(),
        Some(&ticket.device_id),
    );
    let url =
        pairing_url(&offer).map_err(|error| state_error("encode the pairing offer", error))?;

    Ok(json!({
        "available": true,
        "scope": SCOPE_RUNTIME,
        "pairingUrl": url,
        "endpoint": endpoint,
        "guidance": "Paste this link into the Orca client, or scan the QR code with `orca-rs pair`.",
        "pairedDeviceId": ticket.device_id,
        "expiresAt": ticket.expires_at,
    }))
}

async fn exchange_ticket(
    context: HandlerContext,
    call: CallContext,
    params: Option<Value>,
) -> Result<Value, RpcError> {
    let Some(device_id) = call.device_id.as_deref() else {
        return Err(unauthorized(
            "pairing.exchangeTicket is only available to an authenticated device",
        ));
    };
    let params = params.ok_or_else(|| invalid_argument("pairing.exchangeTicket needs params"))?;
    let token = params
        .get("deviceToken")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_argument("pairing.exchangeTicket needs a deviceToken"))?;
    if token.len() < MIN_TOKEN_CHARS || token.len() > MAX_TOKEN_CHARS {
        return Err(invalid_argument(format!(
            "deviceToken must be {MIN_TOKEN_CHARS} to {MAX_TOKEN_CHARS} characters"
        )));
    }
    // A device name is attacker-chosen and later printed by `devices list`, so
    // strip control characters (including ANSI and newlines) before storing it,
    // and cap its length.
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .map(sanitize_device_name)
        .filter(|name| !name.is_empty());
    let data_dir = context.data_dir.clone();
    let device_id = device_id.to_owned();
    let token = token.to_owned();
    #[cfg(test)]
    {
        use crate::pairing::registry::exchange_gate;
        exchange_gate::pause(&data_dir, &device_id, exchange_gate::Stage::BeforeRead).await;
    }
    #[cfg(test)]
    let after_commit = (data_dir.clone(), device_id.clone());
    let outcome = tokio::task::spawn_blocking(move || {
        DeviceRegistry::new(&data_dir).exchange_ticket_named(&device_id, &token, name)
    })
    .await
    .map_err(|error| state_error("exchange a pairing ticket", error))?
    .map_err(|error| state_error("exchange a pairing ticket", error))?;
    #[cfg(test)]
    {
        use crate::pairing::registry::exchange_gate;
        exchange_gate::pause(
            &after_commit.0,
            &after_commit.1,
            exchange_gate::Stage::AfterCommit,
        )
        .await;
    }
    match outcome {
        Ok((device_id, _name)) => Ok(json!({ "deviceId": device_id, "exchanged": true })),
        // Every refusal looks like an unknown credential rather than describing
        // the internal ticket state: the caller already proved it holds the
        // ticket, and "that token is already registered" must not be an oracle
        // for another device's credential.
        Err(ExchangeError::UnknownDevice)
        | Err(ExchangeError::Expired)
        | Err(ExchangeError::AlreadyConsumed)
        | Err(ExchangeError::TokenInUse) => Err(unauthorized(
            "this pairing ticket is no longer valid; show a new pairing code on the host",
        )),
    }
}

/// Keep a display name safe to print: drop characters that could reorder or
/// hide it on a terminal, and cap its length.
///
/// Besides control characters this strips the Unicode formatting characters a
/// terminal honours: bidi embeddings/overrides/isolates (U+202A–U+202E,
/// U+2066–U+2069), zero-width and direction marks (U+200B–U+200F), line and
/// paragraph separators (U+2028/U+2029) and the BOM (U+FEFF).
fn sanitize_device_name(name: &str) -> String {
    name.chars()
        .filter(|character| !is_unsafe_display_char(*character))
        .take(MAX_DEVICE_NAME_CHARS)
        .collect()
}

/// Whether `character` could break a one-line terminal rendering of a name.
fn is_unsafe_display_char(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}'
        )
}

async fn register_device_key(
    context: HandlerContext,
    call: CallContext,
    params: Option<Value>,
) -> Result<Value, RpcError> {
    let params =
        params.ok_or_else(|| invalid_argument("pairing.registerDeviceKey needs publicKeyB64"))?;
    let public_key_b64 = params
        .get("publicKeyB64")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_argument("pairing.registerDeviceKey needs publicKeyB64"))?;
    // A device may register only its own key. A local caller (the CLI with the
    // authToken) has to name the device explicitly.
    let device_id = match call.device_id.as_deref() {
        Some(device_id) => match params.get("deviceId").and_then(Value::as_str) {
            Some(named) if named != device_id => {
                return Err(unauthorized(
                    "a device may only register its own public key",
                ))
            }
            _ => device_id.to_owned(),
        },
        None => params
            .get("deviceId")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_argument("pairing.registerDeviceKey needs a deviceId"))?
            .to_owned(),
    };
    let data_dir = context.data_dir.clone();
    let key = public_key_b64.to_owned();
    let target = device_id.clone();
    let stored = tokio::task::spawn_blocking(move || {
        DeviceRegistry::new(&data_dir).set_public_key(&target, &key)
    })
    .await
    .map_err(|error| state_error("register a device public key", error))?
    .map_err(|error| state_error("register a device public key", error))?;
    if !stored {
        return Err(unauthorized("no such device, or it has been revoked"));
    }
    Ok(json!({ "deviceId": device_id, "registered": true }))
}

async fn list_devices(context: HandlerContext) -> Result<Value, RpcError> {
    let now = crate::time::now_millis();
    let data_dir = context.data_dir.clone();
    let devices = tokio::task::spawn_blocking(move || DeviceRegistry::new(&data_dir).list())
        .await
        .map_err(|error| state_error("read the device registry", error))?
        .map_err(|error| state_error("read the device registry", error))?
        .into_iter()
        .map(|device| {
            let pending = device.is_ticket() && !device.ticket_expired(now);
            json!({
                "deviceId": device.device_id,
                "name": device.name,
                "createdAt": device.created_at,
                "lastSeenAt": device.last_seen_at,
                "revoked": device.is_revoked(),
                "pendingTicket": pending,
                // A digest is not a secret, but it is also not useful to a
                // human: report presence, never the value.
                "hasPublicKey": device.public_key_b64.is_some(),
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({ "devices": devices }))
}

async fn revoke_device(context: HandlerContext, params: Option<Value>) -> Result<Value, RpcError> {
    let device_id = params
        .as_ref()
        .and_then(|params| params.get("deviceId"))
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_argument("orcaRs.devices.revoke needs a deviceId"))?;
    let data_dir = context.data_dir.clone();
    let target = device_id.to_owned();
    let revoked =
        tokio::task::spawn_blocking(move || DeviceRegistry::new(&data_dir).revoke(&target))
            .await
            .map_err(|error| state_error("revoke a device", error))?
            .map_err(|error| state_error("revoke a device", error))?;
    Ok(json!({ "deviceId": device_id, "revoked": revoked }))
}

/// The WebSocket endpoint the runtime published in `orca-runtime.json`.
fn websocket_endpoint(context: &HandlerContext) -> Result<Option<String>, RpcError> {
    let file = match RuntimeFile::read(&context.data_dir) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(state_error("read the runtime discovery file", error));
        }
    };
    Ok(file
        .transports
        .into_iter()
        .find(|transport| transport.kind == "websocket")
        .map(|transport| transport.endpoint))
}

fn unavailable(reason: &str, guidance: &str) -> Value {
    json!({
        "available": false,
        "reason": reason,
        "guidance": guidance,
        "scope": SCOPE_RUNTIME,
    })
}

fn invalid_argument(message: impl Into<String>) -> RpcError {
    RpcError::new(codes::INVALID_ARGUMENT, message.into())
}

fn unauthorized(message: impl Into<String>) -> RpcError {
    RpcError::new(codes::UNAUTHORIZED, message.into())
}

fn state_error(action: &str, error: impl std::fmt::Display) -> RpcError {
    RpcError::new(
        codes::INTERNAL_ERROR,
        format!("could not {action}: {error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::websocket::device_auth::DeviceAuth;
    use orca_proto::RuntimeFile;

    fn context(dir: &std::path::Path) -> HandlerContext {
        HandlerContext {
            runtime_id: "rt-pair-test".into(),
            machine_name: "testhost".into(),
            app_version: "0.1.0".into(),
            capabilities: vec!["pairing.ticket-exchange.v1".into()],
            data_dir: dir.to_path_buf(),
            workspaces_dir: dir.join("workspaces"),
            hooks: crate::agent_hooks::AgentHooks::detached(),
            orchestration: std::sync::Arc::new(crate::orchestration::Hub::new()),
            ptyd_systemd_scope: false,
        }
    }

    fn registry(context: &HandlerContext) -> Registry {
        let mut registry = Registry::new();
        register(&mut registry, context);
        registry
    }

    fn publish_runtime_file(dir: &std::path::Path, websocket: bool) -> anyhow::Result<()> {
        let mut transports = vec![orca_proto::Transport {
            kind: "unix".into(),
            endpoint: dir.join("orca.sock").to_string_lossy().into_owned(),
        }];
        if websocket {
            transports.push(orca_proto::Transport {
                kind: "websocket".into(),
                endpoint: "ws://127.0.0.1:6770".into(),
            });
        }
        RuntimeFile {
            runtime_id: "rt-pair-test".into(),
            pid: 1,
            transports,
            auth_token: "local-token".into(),
            started_at: "2026-12-09T00:00:00.000Z".into(),
        }
        .write_atomic(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn create_offer_returns_a_runtime_link_locally() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        publish_runtime_file(dir.path(), true)?;
        let context = context(dir.path());
        let registry = registry(&context);
        let result = registry
            .call("pairing.createOffer", Some(json!({ "scope": "runtime" })))
            .expect("registered")
            .await
            .expect("an offer");
        assert_eq!(result["available"], true);
        assert_eq!(result["scope"], "runtime");
        assert_eq!(result["endpoint"], "ws://127.0.0.1:6770");
        let url = result["pairingUrl"].as_str().expect("a pairingUrl");
        assert!(url.starts_with("orca://pair?code="), "{url}");
        // One ticket was recorded and it is the offer's device.
        let devices = DeviceRegistry::new(dir.path()).list()?;
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].device_id, result["pairedDeviceId"]);
        Ok(())
    }

    #[tokio::test]
    async fn create_offer_is_invisible_to_a_paired_device() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        publish_runtime_file(dir.path(), true)?;
        let registry = registry(&context(dir.path()));
        assert!(registry
            .call_from(
                &CallContext::remote("dev-1"),
                "pairing.createOffer",
                Some(json!({ "scope": "runtime" }))
            )
            .is_none());
        Ok(())
    }

    #[tokio::test]
    async fn mobile_scope_is_refused() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        publish_runtime_file(dir.path(), true)?;
        let registry = registry(&context(dir.path()));
        let error = registry
            .call("pairing.createOffer", Some(json!({ "scope": "mobile" })))
            .expect("registered")
            .await
            .expect_err("mobile is out of scope");
        assert_eq!(error.code, codes::INVALID_ARGUMENT);
        Ok(())
    }

    #[tokio::test]
    async fn a_runtime_without_websocket_reports_unavailable() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        publish_runtime_file(dir.path(), false)?;
        let registry = registry(&context(dir.path()));
        let result = registry
            .call("pairing.createOffer", None)
            .expect("registered")
            .await
            .expect("a result");
        assert_eq!(result["available"], false);
        assert_eq!(result["reason"], "websocket-disabled");
        Ok(())
    }

    #[tokio::test]
    async fn exchange_ticket_needs_an_authenticated_device() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let context = context(dir.path());
        let registry = registry(&context);
        let error = registry
            .call(
                "pairing.exchangeTicket",
                Some(json!({ "deviceToken": "lasting-token-0001-abcdefghijklmnop" })),
            )
            .expect("registered")
            .await
            .expect_err("a local caller is not a device");
        assert_eq!(error.code, codes::UNAUTHORIZED);
        Ok(())
    }

    #[tokio::test]
    async fn exchange_ticket_consumes_the_ticket_for_its_device() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let context = context(dir.path());
        let registry = registry(&context);
        let tickets = DeviceRegistry::new(dir.path());
        let ticket = tickets.issue_ticket(None, 600)?;
        let result = registry
            .call_from(
                &CallContext::remote(ticket.device_id.clone()),
                "pairing.exchangeTicket",
                Some(json!({ "deviceToken": "lasting-token-0001-abcdefghijklmnop", "name": "laptop" })),
            )
            .expect("registered")
            .await
            .expect("the exchange");
        assert_eq!(result["deviceId"], ticket.device_id);
        assert_eq!(
            tickets.verify_token("lasting-token-0001-abcdefghijklmnop"),
            Some(ticket.device_id.clone())
        );
        assert_eq!(tickets.verify_token(ticket.token.as_str()), None);
        let second = registry
            .call_from(
                &CallContext::remote(ticket.device_id),
                "pairing.exchangeTicket",
                Some(json!({ "deviceToken": "lasting-token-0002-abcdefghijklmnop" })),
            )
            .expect("registered")
            .await
            .expect_err("a consumed ticket is refused");
        assert_eq!(second.code, codes::UNAUTHORIZED);
        Ok(())
    }

    #[tokio::test]
    async fn exchange_refusals_share_the_unauthorized_error_and_require_a_long_token(
    ) -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let context = context(dir.path());
        let registry = registry(&context);
        let tickets = DeviceRegistry::new(dir.path());

        // Another device already holds this token.
        let other = tickets.issue_ticket(None, 600)?;
        let in_use = "another-device-token-0123456789abcdef";
        tickets
            .exchange_ticket(&other.device_id, in_use)?
            .expect("seed the in-use token");

        let ticket = tickets.issue_ticket(None, 600)?;
        let error = registry
            .call_from(
                &CallContext::remote(ticket.device_id.clone()),
                "pairing.exchangeTicket",
                Some(json!({ "deviceToken": in_use })),
            )
            .expect("registered")
            .await
            .expect_err("a token in use is refused");
        assert_eq!(
            error.code,
            codes::UNAUTHORIZED,
            "an in-use token must look like every other exchange refusal"
        );

        // 31 characters is below the floor; 32 is accepted by the length check.
        let short = "a".repeat(31);
        let error = registry
            .call_from(
                &CallContext::remote(ticket.device_id),
                "pairing.exchangeTicket",
                Some(json!({ "deviceToken": short })),
            )
            .expect("registered")
            .await
            .expect_err("a short token is refused");
        assert_eq!(error.code, codes::INVALID_ARGUMENT);
        Ok(())
    }

    #[tokio::test]
    async fn exchange_strips_control_characters_and_caps_the_device_name() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let context = context(dir.path());
        let registry = registry(&context);
        let tickets = DeviceRegistry::new(dir.path());

        let ticket = tickets.issue_ticket(None, 600)?;
        registry
            .call_from(
                &CallContext::remote(ticket.device_id.clone()),
                "pairing.exchangeTicket",
                Some(json!({
                    "deviceToken": "lasting-token-name-test-0123456789",
                    "name": "evil\u{1b}[31mred\nname\u{7f}\u{202e}\u{2028}",
                })),
            )
            .expect("registered")
            .await
            .expect("the exchange");
        let listed = tickets.list()?;
        let name = listed[0].name.as_deref().expect("a stored name");
        assert!(
            !name.chars().any(char::is_control),
            "control characters must be stripped: {name:?}"
        );
        assert!(
            !name
                .chars()
                .any(|character| matches!(character, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')),
            "bidi and separator characters must be stripped: {name:?}"
        );
        assert_eq!(name, "evil[31mredname");

        // A long name is truncated to the cap.
        let ticket = tickets.issue_ticket(None, 600)?;
        registry
            .call_from(
                &CallContext::remote(ticket.device_id),
                "pairing.exchangeTicket",
                Some(json!({
                    "deviceToken": "lasting-token-name-test-9876543210",
                    "name": "a".repeat(200),
                })),
            )
            .expect("registered")
            .await
            .expect("the exchange");
        let listed = tickets.list()?;
        let stored = listed
            .iter()
            .find(|device| {
                device
                    .name
                    .as_deref()
                    .is_some_and(|name| name.chars().count() == 64)
            })
            .expect("the long name is capped at 64 characters");
        assert_eq!(
            stored.name.as_deref().map(str::chars).map(Iterator::count),
            Some(64)
        );
        Ok(())
    }

    #[tokio::test]
    async fn devices_list_and_revoke_are_local_only() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let context = context(dir.path());
        let registry = registry(&context);
        let ticket = DeviceRegistry::new(dir.path()).issue_ticket(None, 600)?;

        let listed = registry
            .call("orcaRs.devices.list", None)
            .expect("registered")
            .await
            .expect("a list");
        assert_eq!(listed["devices"][0]["deviceId"], ticket.device_id);
        assert_eq!(listed["devices"][0]["pendingTicket"], true);
        assert!(
            listed["devices"][0].get("tokenHash").is_none(),
            "the list must never expose the digest"
        );

        let revoked = registry
            .call(
                "orcaRs.devices.revoke",
                Some(json!({ "deviceId": ticket.device_id })),
            )
            .expect("registered")
            .await
            .expect("a revoke");
        assert_eq!(revoked["revoked"], true);
        assert!(registry
            .call_from(&CallContext::remote("dev-1"), "orcaRs.devices.list", None)
            .is_none());
        Ok(())
    }
}
