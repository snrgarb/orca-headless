//! Source-address classes and the public-address policy (D6).
//!
//! The classes mirror the pairing checks in the stock CLI: loopback, Tailscale
//! (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`), LAN (RFC1918, link-local and ULA)
//! and public. The policy is persisted in the data directory so the effective
//! decision can be audited after a restart.

use std::net::IpAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// File name of the persisted source policy.
pub const POLICY_FILE_NAME: &str = "runtime-network-source-policy.json";

/// The Tailscale IPv4 range: `100.64.0.0/10`.
const TAILSCALE_V4: (u8, u8, u8, u8) = (100, 64, 0, 0);

/// The Tailscale IPv6 range prefix: `fd7a:115c:a1e0::/48`.
const TAILSCALE_V6: [u8; 6] = [0xfd, 0x7a, 0x11, 0x5c, 0xa1, 0xe0];

/// A source address class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceClass {
    Loopback,
    Tailscale,
    Lan,
    Public,
}

impl SourceClass {
    /// Stable name, used in logs and the policy file.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Loopback => "loopback",
            Self::Tailscale => "tailscale",
            Self::Lan => "lan",
            Self::Public => "public",
        }
    }
}

/// Classify one peer address.
pub fn classify(ip: IpAddr) -> SourceClass {
    match ip {
        IpAddr::V4(v4) => classify_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return classify_v4(v4);
            }
            let bytes = v6.octets();
            if v6.is_loopback() {
                SourceClass::Loopback
            } else if bytes[..6] == TAILSCALE_V6 {
                SourceClass::Tailscale
            } else if bytes[0] & 0xfe == 0xfc {
                // fc00::/7: unique local addresses.
                SourceClass::Lan
            } else if bytes[0] == 0xfe && bytes[1] & 0xc0 == 0x80 {
                // fe80::/10: link-local.
                SourceClass::Lan
            } else {
                SourceClass::Public
            }
        }
    }
}

fn classify_v4(ip: std::net::Ipv4Addr) -> SourceClass {
    let bytes = ip.octets();
    if ip.is_loopback() {
        SourceClass::Loopback
    } else if bytes[0] == TAILSCALE_V4.0 && bytes[1] & 0xc0 == TAILSCALE_V4.1 {
        // 100.64.0.0/10: second octet 64..=127.
        SourceClass::Tailscale
    } else if bytes[0] == 10
        || (bytes[0] == 172 && (16..=31).contains(&bytes[1]))
        || (bytes[0] == 192 && bytes[1] == 168)
        || (bytes[0] == 169 && bytes[1] == 254)
    {
        SourceClass::Lan
    } else {
        SourceClass::Public
    }
}

/// The effective policy: refuse public peers unless the owner opts in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourcePolicy {
    pub refuse_public: bool,
}

impl Default for SourcePolicy {
    fn default() -> Self {
        // D6: refuse public source addresses by default.
        Self {
            refuse_public: true,
        }
    }
}

impl SourcePolicy {
    /// True when a peer in `class` may open a WebSocket session.
    pub fn allows(self, class: SourceClass) -> bool {
        !(self.refuse_public && class == SourceClass::Public)
    }

    /// True when this peer must be refused before any method can run.
    pub fn refuses(self, ip: IpAddr) -> bool {
        !self.allows(classify(ip))
    }

    /// Write the policy atomically (0600) into the data directory.
    pub fn persist(self, data_dir: &Path) -> Result<()> {
        let file = PolicyFile {
            refuse_public: self.refuse_public,
            updated_at: crate::time::now_iso8601(),
        };
        write_atomic(&data_dir.join(POLICY_FILE_NAME), &file)
            .context("persist the network source policy")
    }

    /// Read a previously persisted policy. A missing file is not an error; an
    /// unreadable one is, so a corrupted policy never silently widens access.
    pub fn load(data_dir: &Path) -> Result<Option<Self>> {
        let path = PathBuf::from(data_dir).join(POLICY_FILE_NAME);
        let raw = match std::fs::read(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("read the network source policy"),
        };
        let file: PolicyFile =
            serde_json::from_slice(&raw).context("parse the network source policy")?;
        Ok(Some(Self {
            refuse_public: file.refuse_public,
        }))
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PolicyFile {
    refuse_public: bool,
    updated_at: String,
}

fn write_atomic(path: &Path, file: &PolicyFile) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let raw = serde_json::to_vec_pretty(file)?;
    let data_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| POLICY_FILE_NAME.to_owned());
    let temp = data_dir.join(format!(".{name}.tmp.{}.{unique}", std::process::id()));

    let result = (|| -> Result<()> {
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
        std::fs::rename(&temp, path)?;
        Ok(())
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(value: &str) -> IpAddr {
        value.parse().expect("test address parses")
    }

    #[test]
    fn classifies_every_documented_range() {
        assert_eq!(classify(ip("127.0.0.1")), SourceClass::Loopback);
        assert_eq!(classify(ip("::1")), SourceClass::Loopback);
        assert_eq!(classify(ip("100.64.0.1")), SourceClass::Tailscale);
        assert_eq!(classify(ip("100.127.255.254")), SourceClass::Tailscale);
        assert_eq!(classify(ip("100.63.255.255")), SourceClass::Public);
        assert_eq!(classify(ip("100.128.0.1")), SourceClass::Public);
        assert_eq!(classify(ip("fd7a:115c:a1e0::1")), SourceClass::Tailscale);
        assert_eq!(
            classify(ip("fd7a:115c:a1e0:ffff::1")),
            SourceClass::Tailscale
        );
        // Every other ULA prefix is LAN (fc00::/7), Tailscale or not.
        assert_eq!(classify(ip("fd7a:115c:a1e1::1")), SourceClass::Lan);
        assert_eq!(classify(ip("2001:db8::1")), SourceClass::Public);

        assert_eq!(classify(ip("10.1.2.3")), SourceClass::Lan);
        assert_eq!(classify(ip("172.16.0.1")), SourceClass::Lan);
        assert_eq!(classify(ip("172.31.255.255")), SourceClass::Lan);
        assert_eq!(classify(ip("172.32.0.1")), SourceClass::Public);
        assert_eq!(classify(ip("192.168.1.10")), SourceClass::Lan);
        assert_eq!(classify(ip("169.254.1.1")), SourceClass::Lan);
        assert_eq!(classify(ip("fc00::1")), SourceClass::Lan);
        assert_eq!(classify(ip("fd00::1")), SourceClass::Lan);
        assert_eq!(classify(ip("fe80::1")), SourceClass::Lan);

        assert_eq!(classify(ip("8.8.8.8")), SourceClass::Public);
        assert_eq!(classify(ip("2001:4860:4860::8888")), SourceClass::Public);
        // IPv4-mapped IPv6 must follow the IPv4 ranges.
        assert_eq!(classify(ip("::ffff:127.0.0.1")), SourceClass::Loopback);
        assert_eq!(classify(ip("::ffff:10.0.0.1")), SourceClass::Lan);
    }

    #[test]
    fn default_policy_allows_everything_but_public() {
        let policy = SourcePolicy::default();
        assert!(policy.refuse_public);
        assert!(policy.allows(SourceClass::Loopback));
        assert!(policy.allows(SourceClass::Tailscale));
        assert!(policy.allows(SourceClass::Lan));
        assert!(!policy.allows(SourceClass::Public));
        assert!(policy.refuses(ip("8.8.8.8")));
        assert!(!policy.refuses(ip("127.0.0.1")));
    }

    #[test]
    fn allow_public_only_changes_public() {
        let policy = SourcePolicy {
            refuse_public: false,
        };
        assert!(!policy.refuses(ip("8.8.8.8")));
        assert!(!policy.refuses(ip("10.0.0.1")));
    }

    #[test]
    fn policy_round_trips_through_the_data_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let policy = SourcePolicy {
            refuse_public: false,
        };
        policy.persist(dir.path())?;
        assert_eq!(SourcePolicy::load(dir.path())?, Some(policy));
        assert_eq!(SourcePolicy::load(&dir.path().join("missing"))?, None);

        let mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(dir.path().join(POLICY_FILE_NAME))?.permissions(),
        ) & 0o777;
        assert_eq!(mode, 0o600);
        Ok(())
    }
}
