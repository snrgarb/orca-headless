//! The device-authentication contract the WebSocket transport trusts.
//!
//! OR-08 defined this trait so the transport could be built and reviewed before
//! pairing existed. OR-09 supplies the real implementation:
//! [`crate::pairing::DeviceRegistry`], which owns `orca-devices.json` and is
//! re-read on every attempt so revocation needs no restart.

#[cfg(test)]
use subtle::ConstantTimeEq;

#[cfg(test)]
use super::e2ee::{decode_canonical_base64, verify_device_proof};

/// What the transport needs from a device registry.
///
/// Every method returns the id of the device that authenticated, so the session
/// knows *which* device it is speaking for (`pairing.exchangeTicket` needs it)
/// and `None` means "refused".
pub trait DeviceAuth: Send + Sync {
    /// The device `token` belongs to, or `None`. Implementations must compare in
    /// constant time.
    fn verify_token(&self, token: &str) -> Option<String>;

    /// The device `device_id` if `signature` is a valid Ed25519 proof over
    /// `message` (already domain-separated by the caller), else `None`.
    fn verify_proof(&self, device_id: &str, message: &[u8], signature: &[u8]) -> Option<String>;

    /// Best-effort `lastSeenAt` bookkeeping after a successful authentication.
    /// Must never fail an authentication.
    fn note_authentication(&self, _device_id: &str) {}
}

/// Seeded in-memory auth for unit tests; never used by the runtime.
#[cfg(test)]
pub(crate) struct SeededDeviceAuth {
    token: String,
    device_id: String,
    public_key_b64: Option<String>,
}

#[cfg(test)]
impl SeededDeviceAuth {
    pub(crate) fn with_token(token: &str) -> Self {
        Self {
            token: token.to_owned(),
            device_id: "test-device".into(),
            public_key_b64: None,
        }
    }

    pub(crate) fn with_key(device_id: &str, public_key_b64: &str) -> Self {
        Self {
            token: String::new(),
            device_id: device_id.to_owned(),
            public_key_b64: Some(public_key_b64.to_owned()),
        }
    }
}

#[cfg(test)]
impl DeviceAuth for SeededDeviceAuth {
    fn verify_token(&self, token: &str) -> Option<String> {
        let matches =
            !self.token.is_empty() && bool::from(self.token.as_bytes().ct_eq(token.as_bytes()));
        matches.then(|| self.device_id.clone())
    }

    fn verify_proof(&self, device_id: &str, message: &[u8], signature: &[u8]) -> Option<String> {
        if device_id != self.device_id {
            return None;
        }
        let key = self.public_key_b64.as_deref()?;
        let key = decode_canonical_base64(key).and_then(|key| <[u8; 32]>::try_from(key).ok())?;
        verify_device_proof(&key, message, signature).then(|| device_id.to_owned())
    }
}
