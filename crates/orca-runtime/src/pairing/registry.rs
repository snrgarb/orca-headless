//! The `orca-devices.json` device registry.
//!
//! The file is the single source of truth for "who may authenticate over the
//! WebSocket transport". It is re-read on every authentication attempt (no
//! metadata cache: `(mtime, len)` misses a same-length atomic rename and an
//! mtime-preserving restore), so revoking a device is refused on the very next
//! attempt, with no restart.
//!
//! Hard rules the rest of this module exists to uphold:
//!
//! - only a **regular** file is read, opened with `O_NOFOLLOW | O_NONBLOCK`,
//!   `fstat`ed on the opened handle and capped at [`DEVICES_FILE_MAX_BYTES`];
//! - only a **regular** file is written, through a new 0600 temp file that is
//!   renamed over the target, so the registry can never become a symlink;
//! - only a SHA-256 **digest** of a token is stored;
//! - a ticket is consumed under an exclusive `flock`, so two racing exchanges
//!   have exactly one winner.

use std::fmt;
use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context as _, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use ed25519_dalek::VerifyingKey;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::ids;
use crate::time;
use crate::websocket::device_auth::DeviceAuth;
use crate::websocket::e2ee::{decode_canonical_base64, verify_device_proof};

/// The device registry file this module owns.
pub const DEVICES_FILE_NAME: &str = "orca-devices.json";
/// The lock file that serialises read-modify-write cycles on the registry.
///
/// It exists so a read that verifies a credential never has to take a lock,
/// while anything that consumes a ticket or rewrites the registry does.
pub const DEVICES_LOCK_FILE_NAME: &str = "orca-devices.lock";
/// Largest `orca-devices.json` this runtime will read.
///
/// The file is tiny (one record per paired device); anything larger is corrupt
/// or an attempt to make authentication allocate.
pub const DEVICES_FILE_MAX_BYTES: u64 = 1024 * 1024;
/// A registry this size is already far past any real deployment.
pub const MAX_DEVICES: usize = 256;
/// Default lifetime of a pairing ticket.
pub const DEFAULT_TICKET_TTL_SECONDS: u64 = 10 * 60;
/// Upper bound on a submitted device token, matching the CLI's offer schema.
pub const MAX_TOKEN_CHARS: usize = 65_536;
/// A ticket's entropy: 32 random bytes = 256 bits, well over the 128-bit floor.
const TICKET_BYTES: usize = 32;
/// How often `lastSeenAt` is rewritten for a device that keeps reconnecting.
const LAST_SEEN_RESOLUTION_MS: i64 = 60_000;
const DEVICES_FILE_VERSION: u32 = 1;

/// One record in `orca-devices.json`.
///
/// A record with `ticketExpiresAt` set is an unconsumed pairing ticket; the same
/// record becomes a lasting device when the ticket is exchanged. Unknown fields
/// are accepted on purpose: a newer orca-rs may add one, and refusing the whole
/// file would lock every device out.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRecord {
    pub device_id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub last_seen_at: Option<i64>,
    /// `sha256:<hex>` of the device token. Never the token itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_key_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<i64>,
    /// Set while this record is an unconsumed ticket.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket_expires_at: Option<i64>,
}

impl DeviceRecord {
    pub fn is_ticket(&self) -> bool {
        self.ticket_expires_at.is_some()
    }

    pub fn is_revoked(&self) -> bool {
        self.revoked_at.is_some()
    }

    pub fn ticket_expired(&self, now: i64) -> bool {
        self.ticket_expires_at.is_some_and(|expires| expires <= now)
    }

    /// True when this record may authenticate right now.
    fn usable(&self, now: i64) -> bool {
        !self.is_revoked() && !self.ticket_expired(now)
    }
}

/// The on-disk document.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DevicesFile {
    version: u32,
    #[serde(default)]
    devices: Vec<DeviceRecord>,
}

impl Default for DevicesFile {
    fn default() -> Self {
        Self {
            version: DEVICES_FILE_VERSION,
            devices: Vec::new(),
        }
    }
}

/// A freshly issued pairing ticket.
#[derive(Debug)]
pub struct IssuedTicket {
    pub device_id: String,
    /// The secret to put in the pairing offer. Never written to disk.
    pub token: Zeroizing<String>,
    pub expires_at: i64,
}

/// Why `pairing.exchangeTicket` refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExchangeError {
    /// The session's device vanished from the registry, or is revoked.
    UnknownDevice,
    /// The ticket's lifetime elapsed before the exchange.
    Expired,
    /// Another exchange already consumed this ticket.
    AlreadyConsumed,
    /// The supplied token already belongs to a live device.
    TokenInUse,
}

impl fmt::Display for ExchangeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::UnknownDevice => "this pairing ticket is no longer registered",
            Self::Expired => "this pairing ticket has expired",
            Self::AlreadyConsumed => "this pairing ticket was already used",
            Self::TokenInUse => "that device token is already registered",
        })
    }
}

/// The device registry for one data folder.
///
/// Cheap to construct: it holds paths only, and every read and write goes to
/// disk. The WebSocket transport and the handlers each make their own instance
/// and still see the same file and the same lock.
#[derive(Debug, Clone)]
pub struct DeviceRegistry {
    path: PathBuf,
    lock_path: PathBuf,
}

impl DeviceRegistry {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join(DEVICES_FILE_NAME),
            lock_path: data_dir.join(DEVICES_LOCK_FILE_NAME),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Every record, revoked and expired included, for `orcaRs.devices.list`.
    pub fn list(&self) -> Result<Vec<DeviceRecord>> {
        Ok(self.read_document()?.devices)
    }

    /// Issue a one-time ticket: allocate a device id, generate the token, store
    /// only its digest, and give the token back to the caller.
    pub fn issue_ticket(&self, name: Option<String>, ttl_seconds: u64) -> Result<IssuedTicket> {
        if ttl_seconds == 0 {
            bail!("a ticket lifetime must be at least one second");
        }
        let now = time::now_millis();
        let expires_at = now.saturating_add(ttl_seconds.saturating_mul(1_000) as i64);
        let device_id = ids::device_id()?;
        let mut raw = Zeroizing::new([0u8; TICKET_BYTES]);
        getrandom::fill(raw.as_mut()).context("gather entropy for a pairing ticket")?;
        // base64url without padding keeps the value safe inside the JSON the
        // pairing offer carries.
        let token = Zeroizing::new(base64url(raw.as_ref()));

        let record = DeviceRecord {
            device_id: device_id.clone(),
            name,
            created_at: now,
            last_seen_at: None,
            token_hash: Some(token_hash(&token)),
            public_key_b64: None,
            revoked_at: None,
            ticket_expires_at: Some(expires_at),
        };
        self.mutate(|document| {
            document.make_room(now)?;
            document.devices.push(record);
            Ok(())
        })?;
        Ok(IssuedTicket {
            device_id,
            token,
            expires_at,
        })
    }

    /// Consume a ticket and install `new_token` as the device's lasting
    /// credential.
    ///
    /// The whole read-modify-write runs under one exclusive lock, so when two
    /// sessions authenticated by the same ticket race here, exactly one gets
    /// `Ok` and the other gets [`ExchangeError::AlreadyConsumed`].
    pub fn exchange_ticket(
        &self,
        device_id: &str,
        new_token: &str,
    ) -> Result<std::result::Result<(String, Option<String>), ExchangeError>> {
        self.exchange_ticket_named(device_id, new_token, None)
    }

    /// Like [`Self::exchange_ticket`], and records the device's display name.
    pub fn exchange_ticket_named(
        &self,
        device_id: &str,
        new_token: &str,
        name: Option<String>,
    ) -> Result<std::result::Result<(String, Option<String>), ExchangeError>> {
        if new_token.is_empty() {
            bail!("a lasting device token must not be empty");
        }
        let now = time::now_millis();
        let new_hash = token_hash(new_token);
        self.mutate(|document| {
            let Some(index) = document
                .devices
                .iter()
                .position(|record| record.device_id == device_id)
            else {
                return Ok(Err(ExchangeError::UnknownDevice));
            };
            let record = &document.devices[index];
            if record.is_revoked() {
                return Ok(Err(ExchangeError::UnknownDevice));
            }
            if record.ticket_expires_at.is_none() {
                return Ok(Err(ExchangeError::AlreadyConsumed));
            }
            if record.ticket_expired(now) {
                return Ok(Err(ExchangeError::Expired));
            }
            let digest = digest_bytes(&new_hash);
            let in_use = document
                .devices
                .iter()
                .filter(|other| other.device_id != device_id && other.usable(now))
                .filter_map(|other| other.token_hash.as_deref())
                .any(|other| bool::from(digest_bytes(other).ct_eq(&digest)));
            if in_use {
                return Ok(Err(ExchangeError::TokenInUse));
            }
            let record = &mut document.devices[index];
            record.token_hash = Some(new_hash);
            record.ticket_expires_at = None;
            record.last_seen_at = Some(now);
            if name.is_some() {
                record.name = name;
            }
            Ok(Ok((record.device_id.clone(), record.name.clone())))
        })
    }

    /// Drop every unconsumed ticket, for `pairing.createOffer {rotate: true}`.
    ///
    /// Paired devices keep their tokens: rotating an offer invalidates the
    /// links already handed out, not the clients that already accepted one.
    pub fn clear_pending_tickets(&self) -> Result<usize> {
        self.mutate(|document| {
            let before = document.devices.len();
            document.devices.retain(|record| !record.is_ticket());
            Ok(before - document.devices.len())
        })
    }

    /// Revoke a device. Revocation is a flag, so the next authentication attempt
    /// refuses the token without a restart.
    pub fn revoke(&self, device_id: &str) -> Result<bool> {
        let now = time::now_millis();
        self.mutate(|document| {
            let Some(record) = document
                .devices
                .iter_mut()
                .find(|record| record.device_id == device_id)
            else {
                return Ok(false);
            };
            if record.revoked_at.is_none() {
                record.revoked_at = Some(now);
            }
            Ok(true)
        })
    }

    /// Register (or rotate) the Ed25519 public key used by the
    /// `orca-device-proof/v1` path.
    pub fn set_public_key(&self, device_id: &str, public_key_b64: &str) -> Result<bool> {
        let decoded = decode_canonical_base64(public_key_b64)
            .filter(|bytes| bytes.len() == 32)
            .context("publicKeyB64 is not a 32-byte canonical base64 key")?;
        let key_bytes: [u8; 32] = decoded
            .as_slice()
            .try_into()
            .context("publicKeyB64 is not a 32-byte canonical base64 key")?;
        // `from_bytes` decompresses the point and refuses a non-canonical Y
        // coordinate; `is_weak` refuses the identity and the other small-order
        // points. Storing one would be useless (strict verification rejects it
        // at auth) and would let a caller probe for a record whose key is junk.
        if !is_canonical_ed25519_encoding(&key_bytes) {
            bail!("publicKeyB64 is not a canonical Ed25519 point");
        }
        let verifying =
            VerifyingKey::from_bytes(&key_bytes).context("publicKeyB64 is not an Ed25519 point")?;
        if verifying.is_weak() {
            bail!("publicKeyB64 is a small-order Ed25519 key");
        }
        let key = STANDARD.encode(verifying.to_bytes());
        self.mutate(|document| {
            let Some(record) = document
                .devices
                .iter_mut()
                .find(|record| record.device_id == device_id && !record.is_revoked())
            else {
                return Ok(false);
            };
            record.public_key_b64 = Some(key);
            Ok(true)
        })
    }

    /// Best-effort `lastSeenAt` bookkeeping.
    ///
    /// Never denies an otherwise valid authentication, never creates the file,
    /// and rewrites at most once per minute per device so a reconnect storm does
    /// not hammer the disk.
    pub fn note_seen(&self, device_id: &str) {
        let now = time::now_millis();
        let Ok(_guard) = self.lock() else {
            return;
        };
        let Ok(mut document) = self.read_document() else {
            return;
        };
        let Some(record) = document
            .devices
            .iter_mut()
            .find(|record| record.device_id == device_id)
        else {
            return;
        };
        if record
            .last_seen_at
            .is_some_and(|seen| now.saturating_sub(seen) < LAST_SEEN_RESOLUTION_MS)
        {
            return;
        }
        record.last_seen_at = Some(now);
        if let Err(error) = self.write_document(&document) {
            tracing::debug!(%error, "could not record a device's last-seen time");
        }
    }

    /// Run one read-modify-write cycle under the registry lock and persist it.
    fn mutate<T>(&self, action: impl FnOnce(&mut DevicesFile) -> Result<T>) -> Result<T> {
        let _guard = self.lock()?;
        let mut document = self.read_document()?;
        // Expired tickets are pruned by the next `issue_ticket` (through
        // `make_room`), not here: `exchange_ticket` needs to see an expired
        // record to answer `Expired` rather than "unknown device".
        let result = action(&mut document)?;
        self.write_document(&document)?;
        Ok(result)
    }

    /// Take the exclusive registry lock for the returned handle's lifetime.
    fn lock(&self) -> Result<File> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&self.lock_path)
            .with_context(|| {
                format!("open the device registry lock {}", self.lock_path.display())
            })?;
        file.lock()
            .with_context(|| format!("lock the device registry {}", self.lock_path.display()))?;
        Ok(file)
    }

    /// Read and parse the registry for a mutation.
    ///
    /// A missing file is an empty registry. Anything else — a symlink, a FIFO,
    /// an oversized file, bad JSON, an unknown version — is an error, because
    /// rewriting the file from a state we could not read would silently drop
    /// every paired device.
    fn read_document(&self) -> Result<DevicesFile> {
        let Some(raw) = self.read_file()? else {
            return Ok(DevicesFile::default());
        };
        let document: DevicesFile =
            serde_json::from_slice(&raw).context("orca-devices.json is not a valid registry")?;
        if document.version != DEVICES_FILE_VERSION {
            bail!(
                "orca-devices.json has unsupported version {}",
                document.version
            );
        }
        Ok(document)
    }

    /// Read the raw bytes only when the path really is a bounded regular file.
    ///
    /// The handle is opened with `O_NOFOLLOW | O_NONBLOCK` and the **opened
    /// handle** is `fstat`ed, so there is no window between the check and the
    /// read: a symlink fails the open, and a FIFO opens without blocking and
    /// then fails the regular-file test. A missing file is `Ok(None)`.
    fn read_file(&self) -> Result<Option<Zeroizing<Vec<u8>>>> {
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&self.path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("open {}", self.path.display()))
            }
        };
        let metadata = file
            .metadata()
            .with_context(|| format!("stat {}", self.path.display()))?;
        if !metadata.file_type().is_file() {
            bail!("{} is not a regular file", self.path.display());
        }
        if metadata.len() > DEVICES_FILE_MAX_BYTES {
            bail!(
                "{} is larger than {} bytes",
                self.path.display(),
                DEVICES_FILE_MAX_BYTES
            );
        }
        // Pre-size the buffer so `read_to_end` never reallocates: a realloc
        // would leave an unwiped copy of the token digests on the heap.
        let capacity = usize::try_from(metadata.len()).unwrap_or(0) + 1;
        let mut raw = Zeroizing::new(Vec::<u8>::with_capacity(capacity));
        (&file)
            .take(DEVICES_FILE_MAX_BYTES + 1)
            .read_to_end(&mut raw)
            .with_context(|| format!("read {}", self.path.display()))?;
        if raw.len() as u64 > DEVICES_FILE_MAX_BYTES {
            bail!("{} grew past the read cap", self.path.display());
        }
        Ok(Some(raw))
    }

    /// Publish the registry atomically as a new 0600 regular file.
    fn write_document(&self, document: &DevicesFile) -> Result<()> {
        let body = serde_json::to_vec_pretty(document).context("serialise orca-devices.json")?;
        if body.len() as u64 > DEVICES_FILE_MAX_BYTES {
            bail!(
                "orca-devices.json would exceed the {} byte cap",
                DEVICES_FILE_MAX_BYTES
            );
        }
        let directory = self
            .path
            .parent()
            .context("the device registry path has no parent directory")?;
        let temp = directory.join(format!(
            ".{DEVICES_FILE_NAME}.{}.{}.tmp",
            std::process::id(),
            temp_nonce()
        ));
        // `create_new` plus `O_NOFOLLOW` means a symlink or a leftover temp file
        // at the temp name makes this fail instead of being followed, and the
        // `rename` replaces whatever is at the target path (a symlink included)
        // rather than writing through it.
        let write = (|| -> Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&temp)
                .with_context(|| format!("create {}", temp.display()))?;
            file.write_all(&body)
                .with_context(|| format!("write {}", temp.display()))?;
            file.write_all(b"\n")?;
            file.sync_all()
                .with_context(|| format!("sync {}", temp.display()))?;
            std::fs::rename(&temp, &self.path)
                .with_context(|| format!("rename {} to {}", temp.display(), self.path.display()))?;
            // Durability only; a filesystem that refuses to sync a directory
            // still has the rename.
            if let Ok(directory) = File::open(directory) {
                let _ = directory.sync_all();
            }
            Ok(())
        })();
        if write.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        write
    }
}

impl DeviceAuth for DeviceRegistry {
    fn verify_token(&self, token: &str) -> Option<String> {
        // An empty token must never authenticate, even if a record itself has an
        // empty digest. Otherwise "" would match "" and every client that sends
        // no token gets in.
        if token.is_empty() {
            return None;
        }
        let document = self.read_document().ok()?;
        let wanted = token_digest(token);
        let now = time::now_millis();
        let mut matched = None;
        // Every record is visited, whatever matched, so timing does not reveal
        // which device a token belongs to.
        for record in document.devices.iter().filter(|record| record.usable(now)) {
            let Some(hash) = record.token_hash.as_deref() else {
                continue;
            };
            if bool::from(digest_bytes(hash).ct_eq(&wanted)) {
                matched.get_or_insert_with(|| record.device_id.clone());
            }
        }
        matched
    }

    fn verify_proof(&self, device_id: &str, message: &[u8], signature: &[u8]) -> Option<String> {
        let document = self.read_document().ok()?;
        let now = time::now_millis();
        document
            .devices
            .iter()
            .filter(|record| record.usable(now))
            .filter(|record| record.device_id == device_id)
            .filter_map(|record| record.public_key_b64.as_deref())
            .filter_map(decode_canonical_base64)
            .filter_map(|key| <[u8; 32]>::try_from(key).ok())
            .any(|key| verify_device_proof(&key, message, signature))
            .then(|| device_id.to_owned())
    }

    fn note_authentication(&self, device_id: &str) {
        self.note_seen(device_id);
    }
}

impl DevicesFile {
    /// Drop tickets that can no longer be exchanged.
    fn prune(&mut self, now: i64) {
        self.devices
            .retain(|record| !record.is_ticket() || !record.ticket_expired(now));
    }

    /// Free a slot so a new ticket always fits, without ever growing without
    /// bound. Revoked records go first, then expired tickets.
    fn make_room(&mut self, now: i64) -> Result<()> {
        self.prune(now);
        while self.devices.len() >= MAX_DEVICES {
            let victim = self
                .devices
                .iter()
                .position(DeviceRecord::is_revoked)
                .or_else(|| self.devices.iter().position(DeviceRecord::is_ticket));
            match victim {
                Some(index) => {
                    self.devices.remove(index);
                }
                None => bail!(
                    "the device registry already holds {MAX_DEVICES} devices; revoke one first"
                ),
            }
        }
        Ok(())
    }
}

/// A compressed Ed25519 point is canonical only when its Y coordinate (the low
/// 255 bits, little-endian) is below the field prime `2^255 - 19`.
fn is_canonical_ed25519_encoding(bytes: &[u8; 32]) -> bool {
    // `p = 2^255 - 19`, little-endian.
    const P: [u8; 32] = [
        0xed, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0x7f,
    ];
    let mut y = *bytes;
    y[31] &= 0x7f;
    for index in (0..32).rev() {
        if y[index] < P[index] {
            return true;
        }
        if y[index] > P[index] {
            return false;
        }
    }
    false
}

/// `sha256:<lowercase hex>` of a token.
fn token_hash(token: &str) -> String {
    format!("sha256:{}", hex(&token_digest(token)))
}

fn token_digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

/// Decode a stored `sha256:<hex>` digest; anything else becomes all zeroes and
/// therefore never matches a real token.
fn digest_bytes(stored: &str) -> [u8; 32] {
    let Some(hex_text) = stored.strip_prefix("sha256:") else {
        return [0u8; 32];
    };
    let mut out = [0u8; 32];
    if hex_text.len() != out.len() * 2 {
        return out;
    }
    let (pairs, _) = hex_text.as_bytes().as_chunks::<2>();
    for (index, pair) in pairs.iter().enumerate() {
        let (Ok(high), Ok(low)) = (hex_digit(pair[0]), hex_digit(pair[1])) else {
            return [0u8; 32];
        };
        out[index] = (high << 4) | low;
    }
    out
}

fn hex_digit(byte: u8) -> std::result::Result<u8, ()> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(()),
    }
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

/// base64url without padding, as the pairing offer's `deviceToken` wants it.
fn base64url(bytes: &[u8]) -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    URL_SAFE_NO_PAD.encode(bytes)
}

/// A per-process counter mixed into the temp file name so two writers in the
/// same process (they cannot race: the lock is held) still get distinct names.
fn temp_nonce() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(elapsed) => (elapsed.as_nanos() as u64) ^ counter,
        Err(_) => counter,
    }
}

/// Write a device record for tests, in the same format the runtime reads.
#[cfg(test)]
pub(crate) fn seed_device(
    data_dir: &Path,
    device_id: &str,
    token: Option<&str>,
    public_key_b64: Option<&str>,
) -> Result<()> {
    let record = DeviceRecord {
        device_id: device_id.to_owned(),
        name: None,
        created_at: time::now_millis(),
        last_seen_at: None,
        token_hash: token.map(token_hash),
        public_key_b64: public_key_b64.map(str::to_owned),
        revoked_at: None,
        ticket_expires_at: None,
    };
    let document = DevicesFile {
        version: DEVICES_FILE_VERSION,
        devices: vec![record],
    };
    DeviceRegistry::new(data_dir).write_document(&document)
}

/// Test-only seams that hold one ticket exchange at a chosen point, so a test
/// can make a revalidation tick land while the exchange is really in flight
/// instead of racing a millisecond timer.
#[cfg(test)]
pub(crate) mod exchange_gate {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    use tokio::sync::Notify;

    /// Where an exchange pauses.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Stage {
        /// Before the registry lock is taken, so a test can revoke the device
        /// and let the locked read refuse the ticket.
        BeforeRead,
        /// After the registry write commits and before the reply is built, so
        /// a test can let the spent ticket fail a revalidation tick.
        AfterCommit,
    }

    struct Slot {
        data_dir: PathBuf,
        device_id: String,
        stage: Stage,
        entered: Arc<Notify>,
        release: Arc<Notify>,
    }

    #[derive(Default)]
    struct State {
        slots: Vec<Slot>,
        failures: HashMap<String, Arc<AtomicUsize>>,
    }

    fn state() -> &'static Mutex<State> {
        static STATE: OnceLock<Mutex<State>> = OnceLock::new();
        STATE.get_or_init(|| Mutex::new(State::default()))
    }

    /// One armed pause. `entered` fires when the exchange reaches the stage
    /// and `release` lets it continue.
    pub(crate) struct Gate {
        pub(crate) entered: Arc<Notify>,
        pub(crate) release: Arc<Notify>,
    }

    /// Arm a pause for this data folder, device and stage. A later `pause`
    /// consumes it, so it fires once.
    pub(crate) fn install(data_dir: &Path, device_id: &str, stage: Stage) -> Gate {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        state()
            .lock()
            .expect("exchange gate state")
            .slots
            .push(Slot {
                data_dir: data_dir.to_path_buf(),
                device_id: device_id.to_owned(),
                stage,
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            });
        Gate { entered, release }
    }

    /// Pause here when a test armed this stage; otherwise return immediately.
    pub(crate) async fn pause(data_dir: &Path, device_id: &str, stage: Stage) {
        let slot = {
            let mut state = state().lock().expect("exchange gate state");
            state
                .slots
                .iter()
                .position(|slot| {
                    slot.stage == stage && slot.device_id == device_id && slot.data_dir == data_dir
                })
                .map(|index| state.slots.remove(index))
        };
        let Some(slot) = slot else {
            return;
        };
        slot.entered.notify_one();
        slot.release.notified().await;
    }

    /// Watch failed revalidation ticks for one device. The counter starts at
    /// zero, so a test can wait for the tick that belongs to its own session.
    pub(crate) fn watch_failures(device_id: &str) -> Arc<AtomicUsize> {
        let counter = Arc::new(AtomicUsize::new(0));
        state()
            .lock()
            .expect("exchange gate state")
            .failures
            .insert(device_id.to_owned(), Arc::clone(&counter));
        counter
    }

    /// Count a failed revalidation tick for a watched device.
    pub(crate) fn record_failure(device_id: &str) {
        let counter = state()
            .lock()
            .expect("exchange gate state")
            .failures
            .get(device_id)
            .cloned();
        if let Some(counter) = counter {
            counter.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    use ed25519_dalek::{Signer, SigningKey};

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("a temp data folder")
    }

    #[test]
    fn a_seeded_token_authenticates_as_its_device() {
        let dir = dir();
        seed_device(dir.path(), "dev-1", Some("tok-abc"), None).expect("seed");
        let registry = DeviceRegistry::new(dir.path());
        assert_eq!(registry.verify_token("tok-abc"), Some("dev-1".into()));
        assert_eq!(registry.verify_token("tok-abd"), None);
        assert_eq!(registry.verify_token(""), None);
    }

    #[test]
    fn an_empty_record_token_never_authenticates() {
        let dir = dir();
        seed_device(dir.path(), "empty-device", Some(""), None).expect("seed");
        let registry = DeviceRegistry::new(dir.path());
        assert_eq!(registry.verify_token(""), None);
    }

    #[test]
    fn missing_or_broken_files_deny_everything() {
        let dir = dir();
        let registry = DeviceRegistry::new(dir.path());
        assert_eq!(registry.verify_token("anything"), None);

        std::fs::write(dir.path().join(DEVICES_FILE_NAME), b"not json").expect("write");
        assert_eq!(registry.verify_token("anything"), None);
    }

    #[test]
    fn an_oversized_devices_file_denies_everything() {
        let dir = dir();
        seed_device(dir.path(), "dev-1", Some("tok-abc"), None).expect("seed");
        let path = dir.path().join(DEVICES_FILE_NAME);
        let mut body = std::fs::read(&path).expect("read");
        body.resize(DEVICES_FILE_MAX_BYTES as usize + 1, b' ');
        std::fs::write(&path, &body).expect("write");
        let registry = DeviceRegistry::new(dir.path());
        assert_eq!(registry.verify_token("tok-abc"), None);
        assert_eq!(registry.verify_token("anything"), None);
    }

    #[test]
    fn a_fifo_devices_file_is_refused_promptly() {
        let dir = dir();
        let path = dir.path().join(DEVICES_FILE_NAME);
        let status = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .expect("mkfifo runs");
        assert!(status.success(), "mkfifo failed");

        let registry = DeviceRegistry::new(dir.path());
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(registry.verify_token("anything"));
        });
        let authenticated = receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("a FIFO at the devices path must be refused without hanging");
        assert_eq!(authenticated, None);
    }

    #[test]
    fn a_symlink_devices_file_is_refused_and_never_written_through() {
        let dir = dir();
        let victim = dir.path().join("victim.json");
        std::fs::write(&victim, b"do not touch").expect("write victim");
        let path = dir.path().join(DEVICES_FILE_NAME);
        std::os::unix::fs::symlink(&victim, &path).expect("symlink");

        let registry = DeviceRegistry::new(dir.path());
        assert_eq!(registry.verify_token("anything"), None);
        // A write must refuse rather than follow the link: the target is never
        // touched, and the failure is reported to the caller.
        assert!(registry.issue_ticket(None, 600).is_err());
        assert_eq!(
            std::fs::read(&victim).expect("victim still readable"),
            b"do not touch"
        );

        std::fs::remove_file(&path).expect("remove the link");
        registry
            .issue_ticket(None, 600)
            .expect("issue to a clean path");
        assert!(
            std::fs::symlink_metadata(&path)
                .expect("registry exists")
                .file_type()
                .is_file(),
            "the registry must be a regular file"
        );
    }

    #[test]
    fn an_atomic_rotation_is_seen_on_the_very_next_attempt() {
        let dir = dir();
        seed_device(dir.path(), "dev-1", Some("tok-aaa"), None).expect("seed");
        let registry = DeviceRegistry::new(dir.path());
        assert_eq!(registry.verify_token("tok-aaa"), Some("dev-1".into()));

        seed_device(dir.path(), "dev-1", Some("tok-bbb"), None).expect("rotate");
        assert_eq!(
            registry.verify_token("tok-aaa"),
            None,
            "a revoked token must be refused immediately"
        );
        assert_eq!(registry.verify_token("tok-bbb"), Some("dev-1".into()));
    }

    #[test]
    fn a_ticket_is_stored_as_a_hash_only() {
        let dir = dir();
        let registry = DeviceRegistry::new(dir.path());
        let ticket = registry.issue_ticket(None, 600).expect("issue");
        let body = std::fs::read_to_string(registry.path()).expect("read");
        let secret = ticket.token.as_str();
        assert!(!body.contains(secret), "the raw ticket must never hit disk");
        assert!(body.contains("sha256:"), "the digest is recorded");
        assert_eq!(
            registry.verify_token(secret),
            Some(ticket.device_id.clone())
        );
    }

    #[test]
    fn the_registry_is_a_private_regular_file() {
        let dir = dir();
        let registry = DeviceRegistry::new(dir.path());
        registry.issue_ticket(None, 600).expect("issue");
        let metadata = std::fs::symlink_metadata(registry.path()).expect("metadata");
        assert!(metadata.file_type().is_file(), "must stay a regular file");
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn a_ticket_is_consumed_exactly_once() {
        let dir = dir();
        let registry = DeviceRegistry::new(dir.path());
        let ticket = registry.issue_ticket(None, 600).expect("issue");
        let first = registry
            .exchange_ticket(&ticket.device_id, "lasting-token-0001")
            .expect("exchange");
        assert_eq!(first.expect("the first exchange wins").0, ticket.device_id);
        let second = registry
            .exchange_ticket(&ticket.device_id, "lasting-token-0002")
            .expect("exchange");
        assert_eq!(second, Err(ExchangeError::AlreadyConsumed));

        assert_eq!(registry.verify_token(ticket.token.as_str()), None);
        assert_eq!(
            registry.verify_token("lasting-token-0001"),
            Some(ticket.device_id.clone())
        );
    }

    #[test]
    fn racing_exchanges_have_exactly_one_winner() {
        let dir = dir();
        let registry = DeviceRegistry::new(dir.path());
        let ticket = registry.issue_ticket(None, 600).expect("issue");
        let device_id = ticket.device_id.clone();
        let path = dir.path().to_path_buf();

        let threads = (0..8)
            .map(|index| {
                let path = path.clone();
                let device_id = device_id.clone();
                std::thread::spawn(move || {
                    DeviceRegistry::new(&path)
                        .exchange_ticket(&device_id, &format!("racing-token-{index:04}"))
                        .expect("no filesystem error")
                })
            })
            .collect::<Vec<_>>();
        let outcomes = threads
            .into_iter()
            .map(|thread| thread.join().expect("thread"))
            .collect::<Vec<_>>();
        let winners = outcomes.iter().filter(|outcome| outcome.is_ok()).count();
        assert_eq!(winners, 1, "exactly one exchange may consume the ticket");
        assert!(outcomes
            .iter()
            .filter(|outcome| outcome.is_err())
            .all(|outcome| *outcome == Err(ExchangeError::AlreadyConsumed)));
    }

    #[test]
    fn an_expired_ticket_is_named_expired() {
        let dir = dir();
        let registry = DeviceRegistry::new(dir.path());
        let ticket = registry.issue_ticket(None, 1).expect("issue");
        // Move the recorded expiry into the past without sleeping.
        registry
            .mutate(|document| {
                document.devices[0].ticket_expires_at = Some(time::now_millis() - 1_000);
                Ok(())
            })
            .expect("age the ticket");
        let outcome = registry
            .exchange_ticket(&ticket.device_id, "lasting-token-0001")
            .expect("exchange");
        assert_eq!(outcome, Err(ExchangeError::Expired));
        assert_eq!(registry.verify_token(ticket.token.as_str()), None);
    }

    #[test]
    fn a_revoked_device_is_refused_and_listed_as_revoked() {
        let dir = dir();
        let registry = DeviceRegistry::new(dir.path());
        let ticket = registry.issue_ticket(None, 600).expect("issue");
        registry
            .exchange_ticket(&ticket.device_id, "lasting-token-0001")
            .expect("exchange")
            .expect("consumed");
        assert!(registry.revoke(&ticket.device_id).expect("revoke"));
        assert_eq!(registry.verify_token("lasting-token-0001"), None);
        let listed = registry.list().expect("list");
        assert!(listed[0].is_revoked());
        assert!(!registry
            .revoke("dev-missing")
            .expect("missing is not an error"));
    }

    #[test]
    fn rotating_the_offer_keeps_paired_devices() {
        let dir = dir();
        let registry = DeviceRegistry::new(dir.path());
        let old = registry.issue_ticket(None, 600).expect("issue");
        let lasting = registry.issue_ticket(None, 600).expect("issue");
        registry
            .exchange_ticket(&lasting.device_id, "lasting-token-0001")
            .expect("exchange")
            .expect("consumed");
        assert_eq!(registry.clear_pending_tickets().expect("rotate"), 1);
        assert_eq!(registry.verify_token(old.token.as_str()), None);
        assert_eq!(
            registry.verify_token("lasting-token-0001"),
            Some(lasting.device_id)
        );
    }

    #[test]
    fn a_registered_ed25519_key_verifies_the_device_proof() {
        let signing = SigningKey::from_bytes(&[5u8; 32]);
        let public = STANDARD.encode(signing.verifying_key().to_bytes());
        let dir = dir();
        seed_device(dir.path(), "dev-key", None, None).expect("seed");
        let registry = DeviceRegistry::new(dir.path());
        assert!(registry
            .set_public_key("dev-key", &public)
            .expect("register"));

        let message = b"orca-device-proof/v1\0auth\0transcript";
        let signature = signing.sign(message);
        assert_eq!(
            registry.verify_proof("dev-key", message, signature.to_bytes().as_slice()),
            Some("dev-key".into())
        );
        assert_eq!(
            registry.verify_proof("other", message, signature.to_bytes().as_slice()),
            None
        );
        assert_eq!(
            registry.verify_proof("dev-key", b"other", signature.to_bytes().as_slice()),
            None
        );
        assert_eq!(registry.verify_proof("dev-key", message, &[0u8; 64]), None);
    }

    #[test]
    fn an_invalid_public_key_is_refused() {
        let dir = dir();
        seed_device(dir.path(), "dev-key", None, None).expect("seed");
        let registry = DeviceRegistry::new(dir.path());
        assert!(registry.set_public_key("dev-key", "not base64").is_err());
        assert!(!registry
            .set_public_key("dev-missing", &STANDARD.encode([1u8; 32]))
            .expect("missing device"));
    }

    #[test]
    fn small_order_and_non_canonical_public_keys_are_refused() {
        let dir = dir();
        seed_device(dir.path(), "dev-key", None, None).expect("seed");
        let registry = DeviceRegistry::new(dir.path());

        // The identity point (order 1) and an order-8 torsion point.
        let identity = STANDARD.encode([
            1u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0,
        ]);
        let order_eight: [u8; 32] = [
            0x26, 0xe8, 0x95, 0x8f, 0xc2, 0xb2, 0x27, 0xb0, 0x45, 0xc3, 0xf4, 0x89, 0xf2, 0xef,
            0x98, 0xf0, 0xd5, 0xdf, 0xac, 0x05, 0xd3, 0xc6, 0x33, 0x39, 0xb1, 0x38, 0x02, 0x88,
            0x6d, 0x53, 0xfc, 0x05,
        ];
        assert!(
            registry.set_public_key("dev-key", &identity).is_err(),
            "the identity point must be refused"
        );
        assert!(
            registry
                .set_public_key("dev-key", &STANDARD.encode(order_eight))
                .is_err(),
            "an order-8 point must be refused"
        );
        // Every byte above 2^255-19 is a non-canonical encoding.
        assert!(registry
            .set_public_key("dev-key", &STANDARD.encode([0xffu8; 32]))
            .is_err());

        // A real key still registers.
        let signing = SigningKey::from_bytes(&[7u8; 32]);
        assert!(registry
            .set_public_key(
                "dev-key",
                &STANDARD.encode(signing.verifying_key().to_bytes())
            )
            .expect("register"));
    }
}
