//! The `orca://pair?code=…` v2 offer.
//!
//! The shape is the CLI's own `Dre` schema in
//! `/opt/orca-server/orcad/out/cli/index.js`: `{v: 2, endpoint, deviceToken,
//! publicKeyB64, pairedDeviceId?, scope?}`. The CLI decodes it with a strict
//! parser, so a typo here fails the pairing instead of being ignored.

use std::net::IpAddr;

use anyhow::{bail, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde::Serialize;

/// The only offer version Phase 1 emits.
pub const OFFER_VERSION: u32 = 2;
/// Runtime scope is the only scope Phase 1 supports (D5).
pub const SCOPE_RUNTIME: &str = "runtime";
/// Longest `--address` value accepted, matching the CLI's own offer schema.
const MAX_ADDRESS_CHARS: usize = 512;

/// The pairing offer carried in a `orca://pair` code.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingOffer {
    pub v: u32,
    pub endpoint: String,
    pub device_token: String,
    pub public_key_b64: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paired_device_id: Option<String>,
    pub scope: &'static str,
}

impl PairingOffer {
    /// The exact URL `orca environment add --pairing-code` accepts.
    pub fn url(&self) -> Result<String> {
        pairing_url(self)
    }
}

/// Build a runtime-scope offer.
pub fn build_offer(
    endpoint: &str,
    token: &str,
    public_key_b64: &str,
    paired_device_id: Option<&str>,
) -> PairingOffer {
    PairingOffer {
        v: OFFER_VERSION,
        endpoint: endpoint.to_owned(),
        device_token: token.to_owned(),
        public_key_b64: public_key_b64.to_owned(),
        paired_device_id: paired_device_id.map(str::to_owned),
        scope: SCOPE_RUNTIME,
    }
}

/// `orca://pair?code=<base64url(JSON)>`, as `orca-rs pair` prints it.
pub fn pairing_url(offer: &PairingOffer) -> Result<String> {
    let json = serde_json::to_vec(offer)?;
    Ok(format!("orca://pair?code={}", URL_SAFE_NO_PAD.encode(json)))
}

/// The published `ws://host:port` endpoint, optionally re-hosted for the client.
///
/// `--address` exists because the address the runtime binds or advertises is not
/// always the name a remote client should dial (a tailnet name, for example).
/// Only the host is replaced; the port always comes from the runtime's own
/// published endpoint so a typo cannot point a client at another service.
pub fn endpoint_with_address(endpoint: &str, address: Option<&str>) -> Result<String> {
    let Some(address) = address.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(endpoint.to_owned());
    };
    let Some(rest) = endpoint.strip_prefix("ws://") else {
        bail!("the published WebSocket endpoint {endpoint:?} is not a ws:// URL");
    };
    let port = rest
        .rsplit_once(':')
        .map(|(_, port)| port)
        .filter(|port| !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()))
        .ok_or_else(|| {
            anyhow::anyhow!("the published WebSocket endpoint {endpoint:?} has no port")
        })?;
    let host = validate_address(address)?;
    Ok(format!("ws://{host}:{port}"))
}

/// Validate a `--address` value and return it ready to put in a URL.
///
/// An IPv6 literal is bracketed; a hostname is used as given. Wildcards are
/// refused: they are bind addresses, never something a client can dial.
fn validate_address(address: &str) -> Result<String> {
    if address.len() > MAX_ADDRESS_CHARS {
        bail!("--address is longer than {MAX_ADDRESS_CHARS} characters");
    }
    if let Ok(ip) = address.parse::<IpAddr>() {
        if ip.is_unspecified() || ip.is_multicast() {
            bail!("--address {address:?} is not a dialable address");
        }
        return Ok(match ip {
            IpAddr::V6(_) => format!("[{ip}]"),
            IpAddr::V4(_) => ip.to_string(),
        });
    }
    let looks_like_hostname = !address.is_empty()
        && address.len() <= 253
        && address
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-')
        && address.bytes().any(|byte| byte.is_ascii_alphanumeric())
        && !address.starts_with('-')
        && !address.ends_with('-');
    if !looks_like_hostname {
        bail!("--address {address:?} must be an IP address or a hostname");
    }
    Ok(address.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_offer_serialises_with_the_cli_field_names() {
        let offer = build_offer(
            "ws://127.0.0.1:6770",
            "ticket-abc",
            "host-key",
            Some("dev-1"),
        );
        let value = serde_json::to_value(&offer).expect("serialise");
        assert_eq!(value["v"], 2);
        assert_eq!(value["endpoint"], "ws://127.0.0.1:6770");
        assert_eq!(value["deviceToken"], "ticket-abc");
        assert_eq!(value["publicKeyB64"], "host-key");
        assert_eq!(value["pairedDeviceId"], "dev-1");
        assert_eq!(value["scope"], "runtime");
    }

    #[test]
    fn the_pairing_url_is_base64url_json() {
        let offer = build_offer("ws://127.0.0.1:6770", "ticket", "key", None);
        let url = offer.url().expect("url");
        let code = url
            .strip_prefix("orca://pair?code=")
            .expect("the orca://pair prefix");
        assert!(!code.contains('='), "base64url must not be padded");
        let json = URL_SAFE_NO_PAD.decode(code).expect("decode");
        let value: serde_json::Value = serde_json::from_slice(&json).expect("json");
        assert_eq!(value["deviceToken"], "ticket");
        assert!(
            value.get("pairedDeviceId").is_none(),
            "an absent device id must not be serialised as null"
        );
    }

    #[test]
    fn an_address_replaces_only_the_host() {
        assert_eq!(
            endpoint_with_address("ws://127.0.0.1:6770", Some("100.64.0.7")).expect("ipv4"),
            "ws://100.64.0.7:6770"
        );
        assert_eq!(
            endpoint_with_address("ws://127.0.0.1:6770", Some("host.tailnet.ts.net"))
                .expect("hostname"),
            "ws://host.tailnet.ts.net:6770"
        );
        assert_eq!(
            endpoint_with_address("ws://127.0.0.1:6770", Some("2001:db8::1")).expect("ipv6"),
            "ws://[2001:db8::1]:6770"
        );
        assert_eq!(
            endpoint_with_address("ws://127.0.0.1:6770", Some("  ")).expect("blank"),
            "ws://127.0.0.1:6770"
        );
    }

    #[test]
    fn wildcards_and_junk_addresses_are_refused() {
        for address in ["0.0.0.0", "::", "1.2.3.4:5", "a/b", "host name", "-bad", ""] {
            assert!(
                validate_address(address).is_err(),
                "{address:?} must be refused"
            );
        }
    }
}
