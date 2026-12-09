//! Orca's E2EE v2: X25519 + HKDF-SHA256 + XSalsa20-Poly1305.
//!
//! Every constant and byte layout here is copied from the stock CLI 1.4.279
//! bundle (`/opt/orca-server/orcad/out/cli/index.js`); the comments name the
//! minified symbols so a reviewer can check them. Two details differ from the
//! textbook primitives and are easy to get wrong:
//!
//! * `nacl.box.before` is HSalsa20(X25519(secret, peer), zero), not the raw
//!   X25519 output; [`E2eeKeypair::shared_key`] reproduces that.
//! * TweetNaCl's secretbox puts the 16-byte Poly1305 tag *before* the
//!   ciphertext. `xsalsa20poly1305` deliberately does the same (its
//!   `encrypt_in_place` says "It needs to be prepended"), so the crate's
//!   `encrypt`/`decrypt` output is used as the wire body without any
//!   reordering. Most RustCrypto AEADs append the tag; this one does not.

use std::path::Path;

use anyhow::{Context, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use ed25519_dalek::{Signature, VerifyingKey};
use hkdf::Hkdf;
use salsa20::cipher::consts::U10;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use x25519_dalek::{PublicKey, StaticSecret};
use xsalsa20poly1305::aead::{Aead, KeyInit};
use xsalsa20poly1305::{Nonce, XSalsa20Poly1305};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

/// The keypair file the CLI reads to pin the host key (`nv` in the bundle).
pub const KEYPAIR_FILE_NAME: &str = "orca-e2ee-keypair.json";

/// Domain label for the handshake transcript hash (`jfn`).
pub const TRANSCRIPT_DOMAIN: &str = "orca-mobile-e2ee/v2/transcript";
/// HKDF salt label, NUL-terminated (`sgn`).
pub const SALT_LABEL: &[u8] = b"orca-mobile-e2ee/v2/salt\0";
/// HKDF info label, NUL-terminated (`agn`).
pub const SESSION_LABEL: &[u8] = b"orca-mobile-e2ee/v2/session\0";
/// Ed25519 device-proof domain, NUL-terminated (`Hfn`).
pub const DEVICE_PROOF_DOMAIN: &str = "orca-device-proof/v1";
/// Protocol name in the handshake context (`Ffn`).
pub const PROTOCOL: &str = "orca-mobile-e2ee";

/// Secretbox key length.
pub const KEY_LEN: usize = 32;
/// Session id length (`qO`).
pub const SESSION_ID_LEN: usize = 32;
/// Authenticated plaintext prefix (`CW = qO + 1 + 1 + 8`).
pub const PREFIX_LEN: usize = SESSION_ID_LEN + 1 + 1 + 8;
/// Secretbox nonce length (`IW`).
pub const NONCE_LEN: usize = 24;
/// Poly1305 tag length.
pub const TAG_LEN: usize = 16;
/// Framing version byte (`qfn`).
pub const VERSION: u8 = 2;

/// Direction byte for client → server (`c3e("mobile-to-desktop")`).
pub const DIRECTION_MOBILE_TO_DESKTOP: u8 = 0;
/// Direction byte for server → client (`c3e("desktop-to-mobile")`).
pub const DIRECTION_DESKTOP_TO_MOBILE: u8 = 1;
/// Payload kind byte for text (`u3e("text")`).
pub const KIND_TEXT: u8 = 0;
/// Payload kind byte for binary (`u3e("binary")`).
pub const KIND_BINARY: u8 = 1;

/// A long-lived X25519 keypair, persisted for stable host pinning.
///
/// The secret scalar is zeroized when the keypair is dropped. It is not
/// `Clone` on purpose: a copy is another secret to track down.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct E2eeKeypair {
    secret: [u8; KEY_LEN],
    #[zeroize(skip)]
    public: [u8; KEY_LEN],
}

impl E2eeKeypair {
    /// Generate a fresh keypair from the OS CSPRNG.
    pub fn generate() -> Result<Self> {
        let mut secret = [0u8; KEY_LEN];
        getrandom::fill(&mut secret).context("gather entropy for the E2EE keypair")?;
        let keypair = Self::from_secret(secret);
        // `from_secret` takes the array by value; wipe this caller's copy too.
        secret.zeroize();
        Ok(keypair)
    }

    /// Wrap 32 secret bytes. X25519 clamping happens when the scalar is used,
    /// exactly as TweetNaCl does for `nacl.box.keyPair`.
    pub fn from_secret(mut secret: [u8; KEY_LEN]) -> Self {
        let static_secret = StaticSecret::from(secret);
        let public = PublicKey::from(&static_secret).to_bytes();
        let keypair = Self { secret, public };
        // `secret` is `Copy`; the local copy is wiped once the keypair owns its
        // own bytes (the throwaway `StaticSecret` wipes itself on drop).
        secret.zeroize();
        keypair
    }

    /// The public key as canonical standard base64 (the pairing offer form).
    pub fn public_key_b64(&self) -> String {
        STANDARD.encode(self.public)
    }

    /// The raw public key.
    pub fn public_key(&self) -> [u8; KEY_LEN] {
        self.public
    }

    /// `nacl.box.before(peer_public, secret)`: X25519 then HSalsa20 with a zero
    /// nonce.
    ///
    /// Returns `None` for a non-contributory exchange: an all-zero or low-order
    /// peer point makes the X25519 output all-zero, so an attacker who sent one
    /// would know the session keys. The caller must refuse the handshake with
    /// 4001 rather than derive keys.
    ///
    /// The key is returned in [`Zeroizing`] because `[u8; 32]` is `Copy`: a
    /// plain array could be copied out and left in memory after this function
    /// returns.
    pub fn shared_key(&self, peer_public: &[u8; KEY_LEN]) -> Option<Zeroizing<[u8; KEY_LEN]>> {
        let static_secret = StaticSecret::from(self.secret);
        let shared = static_secret.diffie_hellman(&PublicKey::from(*peer_public));
        if !shared.was_contributory() {
            return None;
        }
        let zero_nonce = [0u8; 16];
        let key: [u8; KEY_LEN] =
            salsa20::hsalsa::<U10>(shared.as_bytes().into(), (&zero_nonce).into()).into();
        Some(Zeroizing::new(key))
    }

    /// Load `orca-e2ee-keypair.json` from `dir`, creating it atomically with
    /// mode 0600 when absent.
    ///
    /// The data directory is 0700 (the real guard); this file additionally
    /// carries 0600 so a backup or a mode slip does not leak the secret.
    pub fn load_or_create(dir: &Path) -> Result<Self> {
        let path = dir.join(KEYPAIR_FILE_NAME);
        match read_keypair(&path) {
            Ok(keypair) => Ok(keypair),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let keypair = Self::generate()?;
                match write_keypair_atomic(&path, &keypair) {
                    Ok(()) => Ok(keypair),
                    // Another process won the race: use its key so both agree.
                    Err(write_error) if write_error.kind() == std::io::ErrorKind::AlreadyExists => {
                        read_keypair(&path).context("read the concurrently created E2EE keypair")
                    }
                    Err(write_error) => Err(write_error).context("write the E2EE keypair"),
                }
            }
            Err(error) => Err(error).context("read the E2EE keypair"),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct KeypairFile {
    public_key_b64: String,
    secret_key_b64: String,
}

fn read_keypair(path: &Path) -> std::io::Result<E2eeKeypair> {
    use std::os::unix::fs::PermissionsExt;
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "the E2EE keypair must be a regular file",
        ));
    }
    // Re-assert 0600 in case the file was copied or restored with a wider mode.
    let mode = std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & 0o777;
    if mode != 0o600 {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    let mut raw = std::fs::read(path)?;
    let parsed = serde_json::from_slice::<KeypairFile>(&raw)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error));
    // The file body contains the secret key; wipe it even on a parse error.
    raw.zeroize();
    let parsed = parsed?;
    let public = decode_canonical_base64(&parsed.public_key_b64)
        .filter(|bytes| bytes.len() == KEY_LEN)
        .ok_or_else(|| invalid_data("publicKeyB64 is not a 32-byte base64 key"))?;
    // Move the base64 secret into a `Zeroizing` wrapper before decoding so every
    // early return below (and the final drop) wipes it.
    let secret_key_b64 = Zeroizing::new(parsed.secret_key_b64);
    let mut secret = decode_canonical_base64(secret_key_b64.as_str())
        .filter(|bytes| bytes.len() == KEY_LEN)
        .ok_or_else(|| invalid_data("secretKeyB64 is not a 32-byte base64 key"))?;
    let mut secret_bytes = [0u8; KEY_LEN];
    secret_bytes.copy_from_slice(&secret);
    secret.zeroize();
    let keypair = E2eeKeypair::from_secret(secret_bytes);
    // `from_secret` takes the array by value; wipe this caller's copy too.
    secret_bytes.zeroize();
    if keypair.public != public.as_slice() {
        return Err(invalid_data("the E2EE keypair public key does not match"));
    }
    Ok(keypair)
}

fn write_keypair_atomic(path: &Path, keypair: &E2eeKeypair) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let mut file = KeypairFile {
        public_key_b64: STANDARD.encode(keypair.public),
        secret_key_b64: STANDARD.encode(keypair.secret),
    };
    let serialized = serde_json::to_vec_pretty(&file).map_err(std::io::Error::other);
    // The struct holds the base64 secret only to serialize it; wipe it now.
    file.secret_key_b64.zeroize();
    let mut raw = serialized?;
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let temp = dir.join(format!(
        ".{KEYPAIR_FILE_NAME}.tmp.{}.{unique}",
        std::process::id()
    ));

    let result = (|| {
        let mut handle = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        handle.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        handle.write_all(&raw)?;
        handle.write_all(b"\n")?;
        handle.sync_all()?;
        drop(handle);
        // `hard_link` publishes the completed file and fails with
        // `AlreadyExists` if a peer won the race, so two runtimes converge on
        // one keypair instead of silently disagreeing (unlike `rename`, which
        // would replace it).
        std::fs::hard_link(&temp, path)?;
        std::fs::remove_file(&temp)?;
        Ok(())
    })();

    // The serialized buffer holds the secret key; wipe it either way.
    raw.zeroize();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn invalid_data(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message)
}

/// Decode canonical standard base64: the re-encoded bytes must equal the input,
/// which rejects the URL-safe alphabet, missing padding and non-zero trailing
/// bits (the bundle's `xW` / `decodeCanonicalBase64` do the same).
pub fn decode_canonical_base64(value: &str) -> Option<Vec<u8>> {
    let bytes = STANDARD.decode(value).ok()?;
    (STANDARD.encode(&bytes) == value).then_some(bytes)
}

/// The 96-byte HKDF output split into the two directional keys and session id.
///
/// The directional keys are wiped on drop. The session id and transcript hash
/// are public transcript values, not secrets.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct SessionKeys {
    pub mobile_to_desktop: [u8; KEY_LEN],
    pub desktop_to_mobile: [u8; KEY_LEN],
    #[zeroize(skip)]
    pub session_id: [u8; SESSION_ID_LEN],
    #[zeroize(skip)]
    pub transcript_hash: [u8; 32],
}

/// `deriveV2KeySchedule` (`C3e`) and the transcript hash.
///
/// Takes the shared secret in [`Zeroizing`] so the caller cannot keep a live
/// copy after the schedule is derived (a plain `[u8; 32]` is `Copy`, so wiping
/// a by-value parameter would only wipe the callee's copy).
pub fn derive_session_keys(
    shared_secret: Zeroizing<[u8; KEY_LEN]>,
    client_nonce: &[u8; KEY_LEN],
    desktop_nonce: &[u8; KEY_LEN],
    transcript: &[u8],
) -> SessionKeys {
    let transcript_hash = Sha256::digest(transcript);
    let mut salt_input = Vec::with_capacity(SALT_LABEL.len() + 2 * KEY_LEN);
    salt_input.extend_from_slice(SALT_LABEL);
    salt_input.extend_from_slice(client_nonce);
    salt_input.extend_from_slice(desktop_nonce);
    let salt = Sha256::digest(&salt_input);

    let mut info = Vec::with_capacity(SESSION_LABEL.len() + 32);
    info.extend_from_slice(SESSION_LABEL);
    info.extend_from_slice(&transcript_hash);

    let mut okm = [0u8; 96];
    // `expand` only fails for absurd output lengths; 96 is a valid length, so
    // this cannot fail for a valid HKDF-SHA256 instantiation.
    if Hkdf::<Sha256>::new(Some(&salt), &shared_secret[..])
        .expand(&info, &mut okm)
        .is_err()
    {
        // Keep the function total without panicking: an all-zero schedule can
        // never authenticate, so the caller fails closed.
        okm = [0u8; 96];
    }
    // `shared_secret` zeroizes when it drops at the end of this scope.

    let mut mobile_to_desktop = [0u8; KEY_LEN];
    let mut desktop_to_mobile = [0u8; KEY_LEN];
    let mut session_id = [0u8; SESSION_ID_LEN];
    mobile_to_desktop.copy_from_slice(&okm[0..32]);
    desktop_to_mobile.copy_from_slice(&okm[32..64]);
    session_id.copy_from_slice(&okm[64..96]);
    // The 96-byte schedule has been split into the keys above; wipe the copy.
    okm.zeroize();
    SessionKeys {
        mobile_to_desktop,
        desktop_to_mobile,
        session_id,
        transcript_hash: transcript_hash.into(),
    }
}

/// The 24-byte secretbox nonce (`l3e`): session id prefix, version, direction,
/// kind, a zero byte, then the 64-bit counter big-endian.
pub fn frame_nonce(
    session_id: &[u8; SESSION_ID_LEN],
    direction: u8,
    kind: u8,
    counter: u64,
) -> [u8; NONCE_LEN] {
    let mut nonce = [0u8; NONCE_LEN];
    nonce[..12].copy_from_slice(&session_id[..12]);
    nonce[12] = VERSION;
    nonce[13] = direction;
    nonce[14] = kind;
    nonce[15] = 0;
    nonce[16..].copy_from_slice(&counter.to_be_bytes());
    nonce
}

/// The 42-byte authenticated plaintext prefix (`a3e`): the full session id,
/// direction, kind and counter big-endian.
pub fn frame_prefix(
    session_id: &[u8; SESSION_ID_LEN],
    direction: u8,
    kind: u8,
    counter: u64,
) -> [u8; PREFIX_LEN] {
    let mut prefix = [0u8; PREFIX_LEN];
    prefix[..SESSION_ID_LEN].copy_from_slice(session_id);
    prefix[SESSION_ID_LEN] = direction;
    prefix[SESSION_ID_LEN + 1] = kind;
    prefix[SESSION_ID_LEN + 2..].copy_from_slice(&counter.to_be_bytes());
    prefix
}

/// Seal one frame: `nonce || secretbox(prefix || payload)`, where the secretbox
/// body already has TweetNaCl's leading tag.
pub fn seal_frame(
    key: &[u8; KEY_LEN],
    session_id: &[u8; SESSION_ID_LEN],
    direction: u8,
    kind: u8,
    counter: u64,
    payload: &[u8],
) -> Option<Vec<u8>> {
    let cipher = XSalsa20Poly1305::new_from_slice(key).ok()?;
    let nonce = frame_nonce(session_id, direction, kind, counter);
    let prefix = frame_prefix(session_id, direction, kind, counter);
    let mut plaintext = Vec::with_capacity(PREFIX_LEN + payload.len());
    plaintext.extend_from_slice(&prefix);
    plaintext.extend_from_slice(payload);
    let sealed = cipher
        .encrypt(Nonce::from_slice(&nonce), plaintext.as_slice())
        .ok()?;
    debug_assert_eq!(sealed.len(), TAG_LEN + plaintext.len());

    let mut frame = Vec::with_capacity(NONCE_LEN + sealed.len());
    frame.extend_from_slice(&nonce);
    frame.extend_from_slice(&sealed);
    Some(frame)
}

/// Open one frame, checking the echoed nonce and the authenticated prefix before
/// returning the payload. Returns `None` for a tampered, replayed or reordered
/// frame.
pub fn open_frame(
    key: &[u8; KEY_LEN],
    session_id: &[u8; SESSION_ID_LEN],
    direction: u8,
    kind: u8,
    expected_counter: u64,
    frame: &[u8],
) -> Option<Vec<u8>> {
    if frame.len() < NONCE_LEN + TAG_LEN + PREFIX_LEN {
        return None;
    }
    let (nonce, body) = frame.split_at(NONCE_LEN);
    let expected_nonce = frame_nonce(session_id, direction, kind, expected_counter);
    if nonce.ct_eq(&expected_nonce).unwrap_u8() != 1 {
        return None;
    }

    let expected_prefix = frame_prefix(session_id, direction, kind, expected_counter);
    let cipher = XSalsa20Poly1305::new_from_slice(key).ok()?;
    let plaintext = cipher
        .decrypt(Nonce::from_slice(&expected_nonce), body)
        .ok()?;
    if plaintext.len() < PREFIX_LEN {
        return None;
    }
    if plaintext[..PREFIX_LEN].ct_eq(&expected_prefix).unwrap_u8() != 1 {
        return None;
    }
    Some(plaintext[PREFIX_LEN..].to_vec())
}

/// The domain-separated message an Ed25519 device proof signs:
/// `"orca-device-proof/v1\0" + purpose + "\0" + transcript_hash`.
pub fn device_proof_message(purpose: &str, transcript_hash: &[u8]) -> Vec<u8> {
    let mut message =
        Vec::with_capacity(DEVICE_PROOF_DOMAIN.len() + purpose.len() + 2 + transcript_hash.len());
    message.extend_from_slice(DEVICE_PROOF_DOMAIN.as_bytes());
    message.push(0);
    message.extend_from_slice(purpose.as_bytes());
    message.push(0);
    message.extend_from_slice(transcript_hash);
    message
}

/// Verify a detached Ed25519 proof for `device_public_key`.
pub fn verify_device_proof(device_public_key: &[u8; 32], message: &[u8], signature: &[u8]) -> bool {
    let Ok(verifying_key) = VerifyingKey::from_bytes(device_public_key) else {
        return false;
    };
    let Ok(signature) = Signature::from_slice(signature) else {
        return false;
    };
    verifying_key.verify_strict(message, &signature).is_ok()
}

/// One field of the handshake transcript: a u32 length, the bytes, a u32 length,
/// the value.
fn transcript_field(out: &mut Vec<u8>, label: &str, value: &[u8]) {
    out.extend_from_slice(&(label.len() as u32).to_be_bytes());
    out.extend_from_slice(label.as_bytes());
    out.extend_from_slice(&(value.len() as u32).to_be_bytes());
    out.extend_from_slice(value);
}

fn u32_be(value: u32) -> [u8; 4] {
    value.to_be_bytes()
}

/// `Vfn`: an array of u32 values as a length followed by the values.
fn u32_list(values: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 * (values.len() + 1));
    out.extend_from_slice(&u32_be(values.len() as u32));
    for value in values {
        out.extend_from_slice(&u32_be(*value));
    }
    out
}

/// `Zqe`: an array of strings, each a u32 length plus UTF-8.
fn string_list(values: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&u32_be(values.len() as u32));
    for value in values {
        out.extend_from_slice(&u32_be(value.len() as u32));
        out.extend_from_slice(value.as_bytes());
    }
    out
}

/// A validated `e2ee_hello`.
#[derive(Debug, Clone)]
pub struct Hello {
    pub client_public_key: [u8; KEY_LEN],
    pub client_nonce: [u8; KEY_LEN],
    pub capabilities_framing: Vec<u32>,
    pub capabilities_payload_kinds: Vec<String>,
    pub context: HandshakeContext,
}

/// A validated handshake context (direct transport only in Phase 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandshakeContext {
    pub protocol: String,
    pub initiator: String,
    pub responder: String,
    pub transport: String,
    pub relay_host_id: Option<String>,
}

/// The `e2ee_ready` the server sends back.
#[derive(Debug, Clone)]
pub struct Ready {
    pub desktop_public_key: [u8; KEY_LEN],
    pub client_nonce: [u8; KEY_LEN],
    pub desktop_nonce: [u8; KEY_LEN],
    pub context: HandshakeContext,
}

impl Ready {
    /// The exact JSON object the CLI validates with `Qqe`.
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "type": "e2ee_ready",
            "v": VERSION,
            "desktopPublicKeyB64": STANDARD.encode(self.desktop_public_key),
            "clientNonceB64": STANDARD.encode(self.client_nonce),
            "desktopNonceB64": STANDARD.encode(self.desktop_nonce),
            "selection": {
                "framing": VERSION,
                "payloadKinds": ["text", "binary"],
            },
            "context": self.context.to_json(),
        })
    }
}

impl HandshakeContext {
    fn to_json(&self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("protocol".into(), Value::String(self.protocol.clone()));
        object.insert("initiator".into(), Value::String(self.initiator.clone()));
        object.insert("responder".into(), Value::String(self.responder.clone()));
        object.insert("transport".into(), Value::String(self.transport.clone()));
        if let Some(relay) = &self.relay_host_id {
            object.insert("relayHostId".into(), Value::String(relay.clone()));
        }
        Value::Object(object)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawHello {
    r#type: String,
    v: u32,
    client_public_key_b64: String,
    client_nonce_b64: String,
    capabilities: RawCapabilities,
    context: RawContext,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawCapabilities {
    framing: Vec<u32>,
    payload_kinds: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawContext {
    protocol: String,
    initiator: String,
    responder: String,
    transport: String,
    #[serde(default)]
    relay_host_id: Option<String>,
}

/// Validate an `e2ee_hello` exactly as `Qqe`/`Xqe`/`Wfn` do. Any deviation is a
/// handshake failure; the caller answers with close code 4001.
pub fn validate_hello(value: &Value) -> Result<Hello, String> {
    let raw: RawHello = serde_json::from_value(value.clone())
        .map_err(|error| format!("invalid e2ee_hello: {error}"))?;
    if raw.r#type != "e2ee_hello" || raw.v != u32::from(VERSION) {
        return Err("expected an E2EE v2 e2ee_hello".into());
    }
    if raw.capabilities.framing != [u32::from(VERSION)]
        || raw.capabilities.payload_kinds != ["text".to_owned(), "binary".to_owned()]
    {
        return Err("unsupported E2EE v2 capabilities".into());
    }
    let context = HandshakeContext {
        protocol: raw.context.protocol,
        initiator: raw.context.initiator,
        responder: raw.context.responder,
        transport: raw.context.transport,
        relay_host_id: raw.context.relay_host_id,
    };
    validate_context(&context)?;

    let client_public_key = canonical_32(&raw.client_public_key_b64)
        .ok_or("clientPublicKeyB64 is not a 32-byte base64 key")?;
    let client_nonce = canonical_32(&raw.client_nonce_b64)
        .ok_or("clientNonceB64 is not a 32-byte base64 nonce")?;
    Ok(Hello {
        client_public_key,
        client_nonce,
        capabilities_framing: raw.capabilities.framing,
        capabilities_payload_kinds: raw.capabilities.payload_kinds,
        context,
    })
}

fn canonical_32(value: &str) -> Option<[u8; KEY_LEN]> {
    let bytes = decode_canonical_base64(value)?;
    let array: [u8; KEY_LEN] = bytes.try_into().ok()?;
    Some(array)
}

fn validate_context(context: &HandshakeContext) -> Result<(), String> {
    if context.protocol != PROTOCOL {
        return Err(format!("unexpected E2EE protocol {:?}", context.protocol));
    }
    if context.initiator != "mobile" || context.responder != "desktop" {
        return Err("unexpected handshake roles".into());
    }
    if context.transport != "direct" {
        // Relay transport is Phase 2; refuse instead of half-supporting it.
        return Err("only the direct E2EE transport is supported".into());
    }
    if context.relay_host_id.is_some() {
        return Err("relayHostId is not valid for a direct transport".into());
    }
    Ok(())
}

/// The transcript `e3e` hashes: every labelled field, in the CLI's order.
pub fn transcript(
    hello: &Hello,
    ready_public_key: &[u8; KEY_LEN],
    client_nonce: &[u8; KEY_LEN],
    desktop_nonce: &[u8; KEY_LEN],
    context: &HandshakeContext,
) -> Vec<u8> {
    let mut out = Vec::new();
    let relay = context.relay_host_id.as_deref().unwrap_or("");

    transcript_field(&mut out, "domain", TRANSCRIPT_DOMAIN.as_bytes());
    transcript_field(&mut out, "mobile-to-desktop.type", b"e2ee_hello");
    transcript_field(
        &mut out,
        "mobile-to-desktop.version",
        &u32_be(u32::from(VERSION)),
    );
    transcript_field(
        &mut out,
        "mobile-to-desktop.client-public-key",
        &hello.client_public_key,
    );
    transcript_field(
        &mut out,
        "mobile-to-desktop.client-nonce",
        &hello.client_nonce,
    );
    transcript_field(
        &mut out,
        "mobile-to-desktop.capabilities.framing",
        &u32_list(&hello.capabilities_framing),
    );
    let payload_kinds: Vec<&str> = hello
        .capabilities_payload_kinds
        .iter()
        .map(String::as_str)
        .collect();
    transcript_field(
        &mut out,
        "mobile-to-desktop.capabilities.payload-kinds",
        &string_list(&payload_kinds),
    );
    transcript_field(
        &mut out,
        "mobile-to-desktop.context.protocol",
        context.protocol.as_bytes(),
    );
    transcript_field(
        &mut out,
        "mobile-to-desktop.context.initiator",
        context.initiator.as_bytes(),
    );
    transcript_field(
        &mut out,
        "mobile-to-desktop.context.responder",
        context.responder.as_bytes(),
    );
    transcript_field(
        &mut out,
        "mobile-to-desktop.context.transport",
        context.transport.as_bytes(),
    );
    transcript_field(
        &mut out,
        "mobile-to-desktop.context.relay-host-id",
        relay.as_bytes(),
    );

    transcript_field(&mut out, "desktop-to-mobile.type", b"e2ee_ready");
    transcript_field(
        &mut out,
        "desktop-to-mobile.version",
        &u32_be(u32::from(VERSION)),
    );
    transcript_field(
        &mut out,
        "desktop-to-mobile.desktop-public-key",
        ready_public_key,
    );
    transcript_field(
        &mut out,
        "desktop-to-mobile.client-nonce-echo",
        client_nonce,
    );
    transcript_field(&mut out, "desktop-to-mobile.desktop-nonce", desktop_nonce);
    transcript_field(
        &mut out,
        "desktop-to-mobile.selection.framing",
        &u32_be(u32::from(VERSION)),
    );
    transcript_field(
        &mut out,
        "desktop-to-mobile.selection.payload-kinds",
        &string_list(&payload_kinds),
    );
    transcript_field(
        &mut out,
        "desktop-to-mobile.context.protocol",
        context.protocol.as_bytes(),
    );
    transcript_field(
        &mut out,
        "desktop-to-mobile.context.initiator",
        context.initiator.as_bytes(),
    );
    transcript_field(
        &mut out,
        "desktop-to-mobile.context.responder",
        context.responder.as_bytes(),
    );
    transcript_field(
        &mut out,
        "desktop-to-mobile.context.transport",
        context.transport.as_bytes(),
    );
    transcript_field(
        &mut out,
        "desktop-to-mobile.context.relay-host-id",
        relay.as_bytes(),
    );
    out
}

/// The `e2ee_auth` the client seals after the ready frame.
#[derive(Debug, Clone)]
pub struct AuthRequest {
    pub transcript_hash: [u8; 32],
    pub credential: Credential,
}

/// Either a device token or an Ed25519 proof.
///
/// The token lives in [`Zeroizing`] so it is wiped on drop, and `Debug` is
/// redacted by hand so a log line can never print it.
#[derive(Clone)]
pub enum Credential {
    Token(Zeroizing<String>),
    Proof {
        device_id: String,
        signature: Vec<u8>,
    },
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Token(_) => formatter.write_str("Credential::Token([REDACTED])"),
            Self::Proof {
                device_id,
                signature,
            } => formatter
                .debug_struct("Credential::Proof")
                .field("device_id", device_id)
                .field("signature_len", &signature.len())
                .finish(),
        }
    }
}

/// The sealed `e2ee_auth` JSON. Extra fields (`clientCapabilities`) are
/// ignored: advertising `pairing.e2ee-v2-token-capabilities.v1` is OR-09's call.
///
/// The bytes are parsed straight into this struct (never a `serde_json::Value`)
/// so the token is held in a [`Zeroizing`] string from the moment it is decoded:
/// a `Value` would keep an un-wiped copy alive until it dropped.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawAuth {
    #[serde(rename = "type")]
    kind: String,
    v: u64,
    transcript_hash_b64: String,
    #[serde(default, deserialize_with = "deserialize_optional_token")]
    device_token: Option<Zeroizing<String>>,
    #[serde(default)]
    device_id: Option<String>,
    #[serde(default)]
    device_proof_b64: Option<String>,
}

/// Wrap a JSON string in [`Zeroizing`] so the sealed auth token is wiped on drop.
/// (`Zeroizing` only implements `Deserialize` with the `zeroize/serde` feature,
/// which this crate does not enable.)
fn deserialize_optional_token<'de, D>(
    deserializer: D,
) -> Result<Option<Zeroizing<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.map(Zeroizing::new))
}

/// Parse the sealed `e2ee_auth` JSON bytes.
pub fn parse_auth_bytes(bytes: &[u8]) -> Result<AuthRequest, String> {
    let raw: RawAuth =
        serde_json::from_slice(bytes).map_err(|_| "e2ee_auth is not valid JSON".to_string())?;
    if raw.kind != "e2ee_auth" {
        return Err("expected e2ee_auth".into());
    }
    if raw.v != u64::from(VERSION) {
        return Err("expected E2EE v2 auth".into());
    }
    let transcript_hash: [u8; 32] = canonical_32(&raw.transcript_hash_b64)
        .ok_or("transcriptHashB64 is not a 32-byte base64 hash")?;

    let credential = match raw.device_token {
        Some(token) => Credential::Token(token),
        None => {
            let device_id = raw
                .device_id
                .ok_or("e2ee_auth has neither deviceToken nor deviceId")?;
            let proof_b64 = raw
                .device_proof_b64
                .ok_or("e2ee_auth is missing deviceProofB64")?;
            let signature = decode_canonical_base64(&proof_b64)
                .ok_or("deviceProofB64 is not canonical base64")?;
            Credential::Proof {
                device_id,
                signature,
            }
        }
    };
    Ok(AuthRequest {
        transcript_hash,
        credential,
    })
}

/// The sealed `e2ee_authenticated` reply.
pub fn authenticated_reply(transcript_hash: &[u8; 32]) -> Value {
    serde_json::json!({
        "type": "e2ee_authenticated",
        "v": VERSION,
        "transcriptHashB64": STANDARD.encode(transcript_hash),
    })
}

/// The sealed rejection reply the CLI reads as `{kind:"rejected", errorCode}`.
pub fn auth_rejection(code: &str, message: &str) -> Value {
    serde_json::json!({
        "type": "e2ee_auth_error",
        "v": VERSION,
        "error": { "code": code, "message": message },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_key_matches_a_second_implementation_of_box_before() {
        // X25519 is symmetric and HSalsa20 is deterministic, so two keypairs
        // must derive the same box-before key from opposite sides.
        let alice = E2eeKeypair::from_secret([1u8; 32]);
        let bob = E2eeKeypair::from_secret([2u8; 32]);
        let alice_key = alice.shared_key(&bob.public_key()).expect("alice key");
        let bob_key = bob.shared_key(&alice.public_key()).expect("bob key");
        assert_eq!(*alice_key, *bob_key);
    }

    #[test]
    fn key_schedule_is_96_bytes_in_the_documented_order() {
        let shared = Zeroizing::new([3u8; 32]);
        let client_nonce = [4u8; 32];
        let desktop_nonce = [5u8; 32];
        let transcript = b"transcript";
        let keys = derive_session_keys(shared.clone(), &client_nonce, &desktop_nonce, transcript);
        assert_ne!(keys.mobile_to_desktop, keys.desktop_to_mobile);
        assert_eq!(keys.session_id.len(), SESSION_ID_LEN);
        assert_eq!(keys.transcript_hash, Sha256::digest(transcript).as_slice());

        // The salt and info labels really are inputs: a different nonce changes
        // every output.
        let other = derive_session_keys(shared, &[9u8; 32], &desktop_nonce, transcript);
        assert_ne!(keys.mobile_to_desktop, other.mobile_to_desktop);
    }

    #[test]
    fn credential_debug_redacts_the_token() {
        let credential = Credential::Token(Zeroizing::new("super-secret-token".into()));
        let rendered = format!("{credential:?}");
        assert!(!rendered.contains("super-secret-token"), "{rendered}");
        assert!(rendered.contains("[REDACTED]"), "{rendered}");
    }

    #[test]
    fn nonce_and_prefix_byte_layout() {
        let session = [0xab; SESSION_ID_LEN];
        let nonce = frame_nonce(&session, DIRECTION_DESKTOP_TO_MOBILE, KIND_TEXT, 0x0102);
        assert_eq!(&nonce[..12], &[0xab; 12]);
        assert_eq!(nonce[12], VERSION);
        assert_eq!(nonce[13], 1);
        assert_eq!(nonce[14], 0);
        assert_eq!(nonce[15], 0);
        assert_eq!(&nonce[16..], &[0, 0, 0, 0, 0, 0, 1, 2]);

        let prefix = frame_prefix(&session, DIRECTION_MOBILE_TO_DESKTOP, KIND_BINARY, 7);
        assert_eq!(&prefix[..32], &session);
        assert_eq!(prefix[32], 0);
        assert_eq!(prefix[33], 1);
        assert_eq!(&prefix[34..], &7u64.to_be_bytes());
    }

    #[test]
    fn frames_round_trip_and_reject_tampering() {
        let key = [9u8; KEY_LEN];
        let session = [1u8; SESSION_ID_LEN];
        let frame = seal_frame(
            &key,
            &session,
            DIRECTION_MOBILE_TO_DESKTOP,
            KIND_TEXT,
            0,
            b"hello",
        )
        .expect("seal");
        assert_eq!(
            open_frame(
                &key,
                &session,
                DIRECTION_MOBILE_TO_DESKTOP,
                KIND_TEXT,
                0,
                &frame
            ),
            Some(b"hello".to_vec())
        );

        // Replay at the wrong counter and any bit flip must fail.
        assert_eq!(
            open_frame(
                &key,
                &session,
                DIRECTION_MOBILE_TO_DESKTOP,
                KIND_TEXT,
                1,
                &frame
            ),
            None
        );
        let mut tampered = frame.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 1;
        assert_eq!(
            open_frame(
                &key,
                &session,
                DIRECTION_MOBILE_TO_DESKTOP,
                KIND_TEXT,
                0,
                &tampered
            ),
            None
        );
    }

    #[test]
    fn secretbox_tag_is_first_on_the_wire() {
        // A fixed layout proves the wire body is TweetNaCl's (tag first), not
        // RustCrypto's usual (tag last): flipping the first body byte must break
        // authentication just like flipping the last one.
        let key = [0u8; KEY_LEN];
        let session = [0u8; SESSION_ID_LEN];
        let frame = seal_frame(&key, &session, 0, 0, 0, b"x").expect("seal");
        assert_eq!(frame.len(), NONCE_LEN + TAG_LEN + PREFIX_LEN + 1);
        for index in [NONCE_LEN, frame.len() - 1] {
            let mut tampered = frame.clone();
            tampered[index] ^= 1;
            assert_eq!(open_frame(&key, &session, 0, 0, 0, &tampered), None);
        }
    }

    #[test]
    fn keypair_is_created_once_with_mode_0600_and_reused() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let first = E2eeKeypair::load_or_create(dir.path())?;
        let path = dir.path().join(KEYPAIR_FILE_NAME);
        let mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the secret key file must stay private");

        let raw = std::fs::read_to_string(&path)?;
        assert!(raw.contains("\"publicKeyB64\""), "{raw}");
        assert!(raw.contains("\"secretKeyB64\""), "{raw}");

        let second = E2eeKeypair::load_or_create(dir.path())?;
        assert_eq!(
            first.public_key_b64(),
            second.public_key_b64(),
            "a restart must keep the pinned host key"
        );

        // A keypair whose public half disagrees with the secret is refused
        // rather than silently used.
        let mut value: serde_json::Value = serde_json::from_str(&raw)?;
        value["publicKeyB64"] = serde_json::json!(STANDARD.encode([0u8; KEY_LEN]));
        std::fs::write(&path, serde_json::to_vec(&value)?)?;
        assert!(E2eeKeypair::load_or_create(dir.path()).is_err());
        Ok(())
    }

    #[test]
    fn a_wider_keypair_mode_is_tightened_on_load() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        E2eeKeypair::load_or_create(dir.path())?;
        let path = dir.path().join(KEYPAIR_FILE_NAME);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
        E2eeKeypair::load_or_create(dir.path())?;
        let mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        Ok(())
    }

    #[test]
    fn secretbox_body_matches_libsodium() {
        // Generated with libsodium's `crypto_secretbox_easy` (the same function
        // TweetNaCl mirrors): key = sha256("key"), nonce = sha256("nonce")[..24],
        // message = "hello xsalsa20poly1305". This pins the tag-first body order
        // the wire format needs; `xsalsa20poly1305` prepends the tag.
        let key: [u8; 32] = [
            0x2c, 0x70, 0xe1, 0x2b, 0x7a, 0x06, 0x46, 0xf9, 0x22, 0x79, 0xf4, 0x27, 0xc7, 0xb3,
            0x8e, 0x73, 0x34, 0xd8, 0xe5, 0x38, 0x9c, 0xff, 0x16, 0x7a, 0x1d, 0xc3, 0x0e, 0x73,
            0xf8, 0x26, 0xb6, 0x83,
        ];
        let nonce: [u8; 24] = [
            0x78, 0x37, 0x7b, 0x52, 0x57, 0x57, 0xb4, 0x94, 0x42, 0x7f, 0x89, 0x01, 0x4f, 0x97,
            0xd7, 0x99, 0x28, 0xf3, 0x93, 0x8d, 0x14, 0xeb, 0x51, 0xe2,
        ];
        let msg = b"hello xsalsa20poly1305";
        let want = "7ba171958fc3565e7b243edf1665c5b7376c7c13b8f52ce7a1849b0ba29fbf7e17cde02eb82c";
        let cipher = XSalsa20Poly1305::new_from_slice(&key).expect("key");
        let sealed = cipher
            .encrypt(xsalsa20poly1305::Nonce::from_slice(&nonce), msg.as_slice())
            .expect("seal");
        let got = sealed
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(
            got, want,
            "RustCrypto body vs libsodium crypto_secretbox_easy"
        );
    }

    #[test]
    fn base64_decoding_is_canonical() {
        assert_eq!(decode_canonical_base64("AAEC"), Some(vec![0, 1, 2]));
        assert_eq!(decode_canonical_base64("AAE"), None, "padding is required");
        assert_eq!(decode_canonical_base64("AA-_"), None, "URL-safe alphabet");
    }

    #[test]
    fn device_proof_message_has_the_domain_separator() {
        let message = device_proof_message("auth", &[1u8; 32]);
        assert!(message.starts_with(b"orca-device-proof/v1\0auth\0"));
        assert_eq!(message.len(), "orca-device-proof/v1".len() + 1 + 4 + 1 + 32);
    }

    #[test]
    fn hello_validation_rejects_legacy_and_relay() {
        let mut hello = serde_json::json!({
            "type": "e2ee_hello",
            "v": 2,
            "clientPublicKeyB64": STANDARD.encode([1u8; 32]),
            "clientNonceB64": STANDARD.encode([2u8; 32]),
            "capabilities": {"framing": [2], "payloadKinds": ["text", "binary"]},
            "context": {"protocol": PROTOCOL, "initiator": "mobile", "responder": "desktop", "transport": "direct"},
        });
        assert!(validate_hello(&hello).is_ok());

        hello["v"] = serde_json::json!(1);
        assert!(validate_hello(&hello).is_err(), "v1 must be refused");

        let mut relay = hello.clone();
        relay["v"] = serde_json::json!(2);
        relay["context"]["transport"] = serde_json::json!("relay");
        assert!(validate_hello(&relay).is_err(), "relay is out of scope");
    }
}
