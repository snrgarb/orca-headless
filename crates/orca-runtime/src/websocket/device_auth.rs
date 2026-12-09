//! Device authentication for the WebSocket transport.
//!
//! OR-09 owns pairing and the real device registry. OR-08 only needs a trait the
//! transport can trust; [`FileDeviceAuth`] is a file-backed implementation that
//! tests (and a seeded deployment) can populate with a known token or key. Rewire
//! the trait implementation to the registry when OR-09 lands.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use serde::Deserialize;
use subtle::ConstantTimeEq;

use super::e2ee::{decode_canonical_base64, verify_device_proof};

/// The file OR-09's registry will ultimately own.
pub const DEVICES_FILE_NAME: &str = "orca-devices.json";

/// What the transport needs from a device registry.
pub trait DeviceAuth: Send + Sync {
    /// True when `token` belongs to a live device. Implementations must compare
    /// in constant time.
    fn verify_token(&self, token: &str) -> bool;

    /// True when `signature` is a valid Ed25519 proof by `device_id` over
    /// `message` (already domain-separated by the caller).
    fn verify_proof(&self, device_id: &str, message: &[u8], signature: &[u8]) -> bool;
}

/// Device records read from `orca-devices.json`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DevicesFile {
    #[serde(default)]
    devices: Vec<DeviceRecord>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DeviceRecord {
    device_id: String,
    #[serde(default)]
    device_token: Option<String>,
    #[serde(default)]
    public_key_b64: Option<String>,
}

/// One cached read of the devices file, keyed by its mtime and length.
#[derive(Debug)]
struct CachedDevices {
    key: (Option<SystemTime>, u64),
    devices: Vec<DeviceRecord>,
}

/// A file-backed [`DeviceAuth`].
///
/// The file is re-checked per authentication attempt so a test or OR-09 can
/// seed it while the runtime is running and a revoked device is not trusted
/// until the next restart. To keep that off the async executor's blocking path
/// the parsed records are cached and only re-read when the file's (mtime,
/// length) changes. A missing or malformed file denies everything (fail closed).
#[derive(Debug)]
pub struct FileDeviceAuth {
    path: PathBuf,
    cache: Mutex<Option<CachedDevices>>,
}

impl FileDeviceAuth {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join(DEVICES_FILE_NAME),
            cache: Mutex::new(None),
        }
    }

    fn records(&self) -> Vec<DeviceRecord> {
        let key = std::fs::metadata(&self.path)
            .ok()
            .map(|metadata| (metadata.modified().ok(), metadata.len()))
            .unwrap_or((None, 0));
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = cache.as_ref() {
            if cached.key == key {
                return cached.devices.clone();
            }
        }
        let devices = std::fs::read(&self.path)
            .ok()
            .and_then(|raw| serde_json::from_slice::<DevicesFile>(&raw).ok())
            .map(|file| file.devices)
            .unwrap_or_default();
        *cache = Some(CachedDevices {
            key,
            devices: devices.clone(),
        });
        devices
    }
}

impl DeviceAuth for FileDeviceAuth {
    fn verify_token(&self, token: &str) -> bool {
        // An empty token must never authenticate, even if a record itself has
        // an empty `deviceToken`. Otherwise "" would match "" and every client
        // that sends no token gets in.
        if token.is_empty() {
            return false;
        }
        let provided = token.as_bytes();
        let mut matched = 0u8;
        for record in self.records() {
            let Some(expected) = record.device_token else {
                continue;
            };
            if expected.is_empty() {
                continue;
            }
            // `ct_eq` is length-constant only; the loop still visits every
            // record so timing does not reveal which device matched.
            matched |= expected.as_bytes().ct_eq(provided).unwrap_u8();
        }
        matched != 0
    }

    fn verify_proof(&self, device_id: &str, message: &[u8], signature: &[u8]) -> bool {
        self.records()
            .into_iter()
            .filter(|record| record.device_id == device_id)
            .filter_map(|record| record.public_key_b64)
            .filter_map(|key| decode_canonical_base64(&key))
            .filter_map(|key| <[u8; 32]>::try_from(key).ok())
            .any(|key| verify_device_proof(&key, message, signature))
    }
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
    fn verify_token(&self, token: &str) -> bool {
        !self.token.is_empty() && self.token.as_bytes().ct_eq(token.as_bytes()).unwrap_u8() != 0
    }

    fn verify_proof(&self, device_id: &str, message: &[u8], signature: &[u8]) -> bool {
        if device_id != self.device_id {
            return false;
        }
        let Some(key) = self.public_key_b64.as_deref() else {
            return false;
        };
        let Some(key) = decode_canonical_base64(key).and_then(|key| <[u8; 32]>::try_from(key).ok())
        else {
            return false;
        };
        verify_device_proof(&key, message, signature)
    }
}

/// Write a device record for tests. OR-09's pairing store will be the real
/// writer; the file format is shared so the runtime reads either.
#[cfg(test)]
pub(crate) fn seed_device(
    data_dir: &Path,
    device_id: &str,
    token: Option<&str>,
    public_key_b64: Option<&str>,
) -> anyhow::Result<()> {
    use anyhow::Context as _;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let value = serde_json::json!({
        "devices": [{
            "deviceId": device_id,
            "deviceToken": token,
            "publicKeyB64": public_key_b64,
        }],
    });
    let path = data_dir.join(DEVICES_FILE_NAME);
    let mut handle = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("create {}", path.display()))?;
    handle.write_all(serde_json::to_vec_pretty(&value)?.as_slice())?;
    handle.write_all(b"\n")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine as _;
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn seeded_token_verifies_against_the_file() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        seed_device(dir.path(), "dev-1", Some("tok-abc"), None)?;
        let auth = FileDeviceAuth::new(dir.path());
        assert!(auth.verify_token("tok-abc"));
        assert!(!auth.verify_token("tok-abd"));
        assert!(!auth.verify_token(""));
        Ok(())
    }

    #[test]
    fn an_empty_record_token_never_authenticates() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        seed_device(dir.path(), "empty-device", Some(""), None)?;
        let auth = FileDeviceAuth::new(dir.path());
        assert!(!auth.verify_token(""), "an empty token must never match");
        Ok(())
    }

    #[test]
    fn missing_or_broken_file_denies_everything() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let auth = FileDeviceAuth::new(dir.path());
        assert!(!auth.verify_token("anything"));

        std::fs::write(dir.path().join(DEVICES_FILE_NAME), b"not json")?;
        assert!(!auth.verify_token("anything"));
        Ok(())
    }

    #[test]
    fn ed25519_proof_verifies_only_for_the_right_device_and_message() -> anyhow::Result<()> {
        let signing = SigningKey::from_bytes(&[5u8; 32]);
        let public = STANDARD.encode(signing.verifying_key().to_bytes());
        let dir = tempfile::tempdir()?;
        seed_device(dir.path(), "dev-key", None, Some(&public))?;
        let auth = FileDeviceAuth::new(dir.path());

        let message = b"orca-device-proof/v1\0auth\0transcript";
        let signature = signing.sign(message);
        assert!(auth.verify_proof("dev-key", message, signature.to_bytes().as_slice()));
        assert!(!auth.verify_proof("other", message, signature.to_bytes().as_slice()));
        assert!(!auth.verify_proof("dev-key", b"other", signature.to_bytes().as_slice()));
        assert!(!auth.verify_proof("dev-key", message, &[0u8; 64]));
        Ok(())
    }

    #[test]
    fn signing_key_round_trips() {
        // Guards the test helper's assumption about the Ed25519 crate.
        let signing = SigningKey::from_bytes(&[1u8; 32]);
        let verifying = signing.verifying_key();
        assert_eq!(verifying.to_bytes().len(), 32);
    }
}
