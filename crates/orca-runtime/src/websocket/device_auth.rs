//! Device authentication for the WebSocket transport.
//!
//! OR-09 owns pairing and the real device registry. OR-08 only needs a trait the
//! transport can trust; [`FileDeviceAuth`] is a file-backed implementation that
//! tests (and a seeded deployment) can populate with a known token or key. Rewire
//! the trait implementation to the registry when OR-09 lands.

use std::fmt;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use super::e2ee::{decode_canonical_base64, verify_device_proof};

/// The file OR-09's registry will ultimately own.
pub const DEVICES_FILE_NAME: &str = "orca-devices.json";
/// Largest `orca-devices.json` this runtime will read.
///
/// The file is tiny (one record per paired device); anything larger is either
/// corrupt or an attempt to make authentication allocate. Reads are capped at
/// this size plus one byte so an oversized file is detected and refused instead
/// of being slurped into memory.
pub const DEVICES_FILE_MAX_BYTES: u64 = 1024 * 1024;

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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DeviceRecord {
    device_id: String,
    #[serde(default, deserialize_with = "deserialize_optional_token")]
    device_token: Option<Zeroizing<String>>,
    #[serde(default)]
    public_key_b64: Option<String>,
}

/// Wrap a JSON string in [`Zeroizing`] so a device token read from disk is wiped
/// when the record is dropped. (`Zeroizing` only implements `Deserialize` when
/// the `zeroize/serde` feature is on, which this crate does not enable.)
fn deserialize_optional_token<'de, D>(
    deserializer: D,
) -> Result<Option<Zeroizing<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.map(Zeroizing::new))
}

/// Redacted on purpose: a `{:?}` must never print a device token.
impl fmt::Debug for DeviceRecord {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DeviceRecord")
            .field("device_id", &self.device_id)
            .field(
                "device_token",
                &self.device_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("public_key_b64", &self.public_key_b64)
            .finish()
    }
}

/// A file-backed [`DeviceAuth`].
///
/// The file is re-read on every authentication attempt so a test or OR-09 can
/// seed or revoke a device while the runtime is running and a revoked token is
/// refused on the very next attempt. A metadata-keyed cache is deliberately not
/// used: `(mtime, len)` misses a same-length atomic rename within one timestamp
/// tick and a same-length `cp -p`/restore that preserves mtime, and it served a
/// revoked token in both cases. Auth is rare and bounded by the connection
/// semaphore, so the read is cheap; the async caller runs it on
/// [`tokio::task::spawn_blocking`]. A missing or malformed file denies
/// everything (fail closed).
#[derive(Debug)]
pub struct FileDeviceAuth {
    path: PathBuf,
}

impl FileDeviceAuth {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join(DEVICES_FILE_NAME),
        }
    }

    /// Read the device records now.
    fn records(&self) -> Vec<DeviceRecord> {
        let raw = Zeroizing::new(match self.read_file() {
            Some(raw) => raw,
            None => return Vec::new(),
        });
        serde_json::from_slice::<DevicesFile>(&raw)
            .map(|file| file.devices)
            .unwrap_or_default()
    }

    /// Read `orca-devices.json` only when it is a bounded, regular file.
    ///
    /// A symlink or a FIFO (or any other special file) is refused before it is
    /// opened: opening a FIFO for reading blocks until a writer appears, which
    /// would pin a blocking thread forever. The size check before the open stops
    /// a huge file from being read; the `take` bound stops a file that grows
    /// between the check and the read from being slurped. Every failure returns
    /// `None`, which the caller treats as "no devices" (fail closed).
    fn read_file(&self) -> Option<Vec<u8>> {
        let metadata = std::fs::symlink_metadata(&self.path).ok()?;
        if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
            return None;
        }
        if metadata.len() > DEVICES_FILE_MAX_BYTES {
            return None;
        }
        let file = std::fs::File::open(&self.path).ok()?;
        let mut raw = Vec::new();
        file.take(DEVICES_FILE_MAX_BYTES + 1)
            .read_to_end(&mut raw)
            .ok()?;
        if raw.len() as u64 > DEVICES_FILE_MAX_BYTES {
            return None;
        }
        Some(raw)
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
            let Some(expected) = record.device_token.as_deref() else {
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

    /// Serialize one record exactly as the runtime would read it. The encoded
    /// length depends only on `token`, so two tokens of equal length produce
    /// equal-length files (the condition the old cache missed).
    fn devices_json(token: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "devices": [{
                "deviceId": "dev-1",
                "deviceToken": token,
                "publicKeyB64": null,
            }],
        }))
        .expect("serialize devices")
    }

    /// Write an equal-length replacement through a temp file and `rename` over
    /// the target, the way an atomic rotation publishes a new token.
    fn rotate_atomically(dir: &Path, token: &str) -> std::io::Result<PathBuf> {
        let target = dir.join(DEVICES_FILE_NAME);
        let temp = dir.join(".devices.next");
        std::fs::write(&temp, devices_json(token))?;
        std::fs::rename(&temp, &target)?;
        Ok(target)
    }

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
    fn an_oversized_devices_file_denies_everything() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        // A parseable file that names a valid token, padded past the read cap:
        // only the size cap can refuse it, and it must refuse everything.
        let mut body = devices_json("tok-abc");
        body.resize(DEVICES_FILE_MAX_BYTES as usize + 1, b' ');
        std::fs::write(dir.path().join(DEVICES_FILE_NAME), &body)?;
        let auth = FileDeviceAuth::new(dir.path());
        assert!(
            !auth.verify_token("tok-abc"),
            "an oversized file must fail closed, not authenticate"
        );
        assert!(!auth.verify_token("anything"));
        Ok(())
    }

    #[test]
    fn a_fifo_devices_file_denies_promptly() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(DEVICES_FILE_NAME);
        let status = std::process::Command::new("mkfifo").arg(&path).status()?;
        assert!(status.success(), "mkfifo failed");

        // Check on a separate thread: opening a FIFO for reading blocks until a
        // writer appears, so a missing file-type check would hang this call.
        let auth = FileDeviceAuth::new(dir.path());
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(auth.verify_token("anything"));
        });
        let authenticated = receiver
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("a FIFO at the devices path must be refused without hanging");
        assert!(!authenticated);
        Ok(())
    }

    #[test]
    fn a_same_length_atomic_rotation_is_refused_immediately() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join(DEVICES_FILE_NAME);
        std::fs::write(&target, devices_json("tok-aaa"))?;
        let auth = FileDeviceAuth::new(dir.path());
        assert!(auth.verify_token("tok-aaa"));

        // Same token length, same byte length, no delay: a metadata cache keyed
        // on `(mtime, len)` can see neither the rename nor a changed length.
        let target = rotate_atomically(dir.path(), "tok-bbb")?;
        assert_eq!(
            std::fs::metadata(&target)?.len(),
            devices_json("tok-aaa").len() as u64
        );

        assert!(
            !auth.verify_token("tok-aaa"),
            "the revoked token must be refused on the very next attempt"
        );
        assert!(auth.verify_token("tok-bbb"), "the rotated token must work");
        Ok(())
    }

    #[test]
    fn an_mtime_preserving_replace_is_refused() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join(DEVICES_FILE_NAME);
        std::fs::write(&target, devices_json("tok-aaa"))?;
        let old_modified = std::fs::metadata(&target)?.modified()?;
        let auth = FileDeviceAuth::new(dir.path());
        assert!(auth.verify_token("tok-aaa"));

        // `cp -p`, `rsync -t` and a restore keep mtime and length: the old
        // cache would trust the replaced file forever.
        let target = rotate_atomically(dir.path(), "tok-bbb")?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&target)?
            .set_modified(old_modified)?;
        assert_eq!(std::fs::metadata(&target)?.modified()?, old_modified);
        assert_eq!(
            std::fs::metadata(&target)?.len(),
            devices_json("tok-aaa").len() as u64
        );

        assert!(
            !auth.verify_token("tok-aaa"),
            "an mtime-preserving replace is still a revoke"
        );
        assert!(auth.verify_token("tok-bbb"));
        Ok(())
    }

    #[test]
    fn a_parse_error_still_fails_closed() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join(DEVICES_FILE_NAME);
        std::fs::write(&target, devices_json("tok-aaa"))?;
        let auth = FileDeviceAuth::new(dir.path());
        assert!(auth.verify_token("tok-aaa"));

        // Same length, same mtime, but not JSON: every credential must fail.
        let old_modified = std::fs::metadata(&target)?.modified()?;
        let broken = vec![b'x'; devices_json("tok-aaa").len()];
        let temp = dir.path().join(".devices.next");
        std::fs::write(&temp, &broken)?;
        std::fs::rename(&temp, &target)?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&target)?
            .set_modified(old_modified)?;

        assert!(!auth.verify_token("tok-aaa"));
        assert!(!auth.verify_token("anything"));
        Ok(())
    }

    #[test]
    fn device_debug_redacts_the_token() {
        let record = DeviceRecord {
            device_id: "dev-1".into(),
            device_token: Some(Zeroizing::new("super-secret-token".into())),
            public_key_b64: None,
        };
        let rendered = format!("{record:?}");
        assert!(!rendered.contains("super-secret-token"), "{rendered}");
        assert!(rendered.contains("[REDACTED]"), "{rendered}");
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
