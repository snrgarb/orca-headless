//! Runtime configuration: flags, the optional TOML file and the data folder.

use std::ffi::OsStr;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::server::ServerConfig;

/// Default socket file name inside the data folder. Short on purpose: unix
/// socket paths are limited to about 107 bytes.
pub const DEFAULT_SOCKET_NAME: &str = "s.sock";
/// Default interval between keepalive lines while a handler runs.
pub const DEFAULT_KEEPALIVE_SECONDS: u64 = 15;
/// The request cap from SNR-66: frames over 1 MiB are refused.
pub const DEFAULT_MAX_REQUEST_BYTES: usize = 1024 * 1024;
/// Default WebSocket port (D2). Never used unless `[websocket]` is present.
pub const DEFAULT_WEBSOCKET_PORT: u16 = 6770;
/// Default WebSocket bind: loopback, so the listener is off-machine only when
/// the owner sets a wider `bind`.
pub const DEFAULT_WEBSOCKET_BIND: &str = "127.0.0.1";
/// Stock Orca arms auto-release 2 minutes after a worker settles.
pub const DEFAULT_AUTO_RELEASE_SECONDS: u64 = 120;

/// The optional TOML config file. Every section has defaults, so an empty file
/// (or no file) is valid. `websocket` is the exception: the transport is off
/// unless the section is present.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct FileConfig {
    pub server: ServerSection,
    pub logging: LoggingSection,
    pub websocket: Option<WebSocketSection>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ServerSection {
    pub socket_name: String,
    pub keepalive_seconds: u64,
    pub max_request_bytes: usize,
    /// Where `worktree.create` puts new checkouts. Defaults to
    /// `<data_dir>/workspaces`, matching stock Orca's sibling workspace layout.
    pub workspaces_dir: Option<PathBuf>,
    /// Launch `orca-ptyd` through `systemd-run --user --scope` so it lives in
    /// its own transient scope instead of the runtime's service cgroup.
    ///
    /// Off by default: a plain detached daemon already survives a runtime
    /// crash. It is enabled by the packaged systemd unit, where a
    /// `KillMode=process` restart must not take the PTY daemon (and with it
    /// every agent PTY) down.
    pub ptyd_systemd_scope: bool,
    /// How long a settled, unkept worker's terminal is left open before the
    /// monitor closes it (stock's 2 minute `TWe` delay). Tests shorten it.
    pub auto_release_seconds: u64,
}

impl Default for ServerSection {
    fn default() -> Self {
        Self {
            socket_name: DEFAULT_SOCKET_NAME.to_owned(),
            keepalive_seconds: DEFAULT_KEEPALIVE_SECONDS,
            max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
            workspaces_dir: None,
            ptyd_systemd_scope: false,
            auto_release_seconds: DEFAULT_AUTO_RELEASE_SECONDS,
        }
    }
}

/// `[websocket]`: presence enables the WebSocket + E2EE v2 transport.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct WebSocketSection {
    /// Address to bind. Defaults to loopback; use `0.0.0.0` for remote access.
    pub bind: String,
    /// TCP port. `0` asks the OS for an ephemeral port (tests only).
    pub port: u16,
    /// D6: refuse public source addresses unless explicitly allowed.
    pub refuse_public: bool,
    /// Hard cap on concurrent WebSocket connections (`0` is rejected).
    pub max_connections: usize,
    /// Post-auth idle timeout in seconds (`0` is rejected). An authenticated
    /// session that sends nothing for this long is closed and its slot released.
    pub idle_timeout_seconds: u64,
    /// How often an open session re-reads its credential in seconds (`0` is
    /// rejected). Revoking a device, exchanging or expiring a ticket, or rotating
    /// the offer closes an already-open session within this interval.
    pub reauth_interval_seconds: u64,
    /// Address to publish in `orca-runtime.json` when `bind` is a wildcard.
    /// Unset means loopback is published instead of `0.0.0.0`/`::`. Must be an
    /// IP literal or a hostname: never a URL, a port or a wildcard address.
    pub advertise: Option<String>,
}

impl Default for WebSocketSection {
    fn default() -> Self {
        Self {
            bind: DEFAULT_WEBSOCKET_BIND.to_owned(),
            port: DEFAULT_WEBSOCKET_PORT,
            refuse_public: true,
            max_connections: crate::websocket::DEFAULT_MAX_CONNECTIONS,
            idle_timeout_seconds: crate::websocket::DEFAULT_IDLE_TIMEOUT.as_secs(),
            reauth_interval_seconds: crate::websocket::DEFAULT_REAUTH_INTERVAL.as_secs(),
            advertise: None,
        }
    }
}

impl WebSocketSection {
    /// Resolve `bind`/`port` into a socket address.
    pub fn listen_addr(&self) -> Result<SocketAddr> {
        let ip: IpAddr = self.bind.parse().with_context(|| {
            format!(
                "websocket.bind must be an IP address such as {DEFAULT_WEBSOCKET_BIND}, got {:?}",
                self.bind
            )
        })?;
        Ok(SocketAddr::new(ip, self.port))
    }

    /// Validate the optional published address.
    pub fn validate_advertise(&self) -> Result<()> {
        match &self.advertise {
            Some(advertise) => validate_advertise_host(advertise),
            None => Ok(()),
        }
    }
}

/// Check the `advertise` host written into the discovery file.
///
/// The value is placed verbatim into `ws://{host}:{port}` (IPv6 is bracketed by
/// the publisher), so a URL, a port, whitespace or any other junk would produce
/// a broken or misleading endpoint. Wildcard addresses are rejected because a
/// client cannot dial them; an unset `advertise` already means "publish
/// loopback".
pub fn validate_advertise_host(value: &str) -> Result<()> {
    if value.is_empty() {
        bail!("websocket.advertise must not be empty when set");
    }
    if value.chars().any(char::is_whitespace) {
        bail!("websocket.advertise must not contain whitespace, got {value:?}");
    }
    if let Ok(ip) = value.parse::<IpAddr>() {
        if ip.is_unspecified() {
            bail!(
                "websocket.advertise must not be an unspecified address such as 0.0.0.0 or ::, got {value:?}"
            );
        }
        return Ok(());
    }
    if !is_hostname(value) {
        bail!(
            "websocket.advertise must be an IP address or a hostname such as runtime.example, got {value:?}"
        );
    }
    Ok(())
}

/// A DNS hostname: dot-separated labels of ASCII letters, digits and hyphens,
/// never starting or ending with a hyphen, at most 63 bytes each and 253 total.
/// One trailing dot (the FQDN form) is accepted.
fn is_hostname(value: &str) -> bool {
    let name = value.strip_suffix('.').unwrap_or(value);
    if name.is_empty() || name.len() > 253 {
        return false;
    }
    name.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LoggingSection {
    pub level: String,
    /// Log one metadata line per wire event (`trace.rs`). Off by default: it
    /// names methods and params keys for a capture, so it is opt-in.
    pub wire_trace: bool,
}

impl Default for LoggingSection {
    fn default() -> Self {
        Self {
            level: "info".to_owned(),
            wire_trace: false,
        }
    }
}

impl FileConfig {
    pub fn validate(&self) -> Result<()> {
        if self.server.keepalive_seconds == 0 {
            bail!("server.keepalive_seconds must be at least 1");
        }
        if self.server.max_request_bytes == 0 {
            bail!("server.max_request_bytes must be at least 1");
        }
        if self.server.auto_release_seconds == 0 {
            bail!("server.auto_release_seconds must be at least 1");
        }
        validate_socket_name(&self.server.socket_name)?;
        if let Some(websocket) = &self.websocket {
            websocket.listen_addr()?;
            if websocket.max_connections == 0 {
                bail!("websocket.max_connections must be at least 1");
            }
            if websocket.idle_timeout_seconds == 0 {
                bail!("websocket.idle_timeout_seconds must be at least 1");
            }
            if websocket.reauth_interval_seconds == 0 {
                bail!("websocket.reauth_interval_seconds must be at least 1");
            }
            websocket.validate_advertise()?;
        }
        // Validate the logging level now so a typo fails at startup rather than
        // silently disabling logs.
        crate::logging::level_filter(&self.logging.level)?;
        Ok(())
    }
}

/// Read `ORCA_RS_WIRE_TRACE` as an override of `[logging] wire_trace`.
///
/// Unset or empty keeps the file's value; `1`/`true`/`yes`/`on` turn the trace
/// on and `0`/`false`/`no`/`off` turn it off. Anything else is an error, so a
/// typo cannot silently leave a capture running.
fn wire_trace_from_env(value: Option<&str>) -> Result<Option<bool>> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    match value.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(Some(true)),
        "0" | "false" | "no" | "off" => Ok(Some(false)),
        other => bail!(
            "ORCA_RS_WIRE_TRACE={other:?} is not a value; use 1/0, true/false, yes/no or on/off"
        ),
    }
}

fn validate_socket_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("server.socket_name must not be empty");
    }
    if name.contains('/') || name == "." || name == ".." {
        bail!("server.socket_name must be a plain file name, got {name:?}");
    }
    Ok(())
}

/// The effective runtime configuration.
#[derive(Debug, Clone)]
pub struct Config {
    pub data_dir: PathBuf,
    /// Absolute directory new worktrees are created in.
    pub workspaces_dir: PathBuf,
    pub server: ServerSection,
    pub logging: LoggingSection,
    pub websocket: Option<WebSocketSection>,
}

impl Config {
    /// Load `config_file` (if any), resolve the data folder and validate.
    pub fn load(data_dir_flag: Option<&Path>, config_file: Option<&Path>) -> Result<Self> {
        let file = match config_file {
            Some(path) => read_file(path)?,
            None => FileConfig::default(),
        };
        file.validate()?;
        let data_dir = resolve_data_dir(
            std::env::var_os("ORCA_USER_DATA_PATH").as_deref(),
            data_dir_flag,
            std::env::var_os("HOME").as_deref().map(Path::new),
        )?;
        let mut logging = file.logging;
        if let Some(enabled) =
            wire_trace_from_env(std::env::var("ORCA_RS_WIRE_TRACE").ok().as_deref())?
        {
            logging.wire_trace = enabled;
        }
        let workspaces_dir = file
            .server
            .workspaces_dir
            .clone()
            .unwrap_or_else(|| data_dir.join("workspaces"));
        Ok(Self {
            data_dir,
            workspaces_dir,
            server: file.server,
            logging,
            websocket: file.websocket,
        })
    }

    /// Apply the `--refuse-public` / `--allow-public` flags. Without a
    /// `[websocket]` section there is nothing to listen on, so the flags are
    /// inert rather than creating a transport nobody configured.
    pub fn set_refuse_public(&mut self, refuse_public: bool) {
        if let Some(websocket) = &mut self.websocket {
            websocket.refuse_public = refuse_public;
        }
    }

    pub fn server_config(&self) -> ServerConfig {
        ServerConfig {
            keepalive_interval: Duration::from_secs(self.server.keepalive_seconds),
            max_request_bytes: self.server.max_request_bytes,
        }
    }
}

fn read_file(path: &Path) -> Result<FileConfig> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("read config file {}", path.display()))?;
    toml::from_str(&raw).with_context(|| format!("parse config file {}", path.display()))
}

/// An explicit `--data-dir` wins, else `ORCA_USER_DATA_PATH` if non-empty, else
/// `~/.config/orca-rs`.
///
/// The flag winning matters when the runtime is launched from an Orca terminal:
/// that shell already exports the stock `ORCA_USER_DATA_PATH`, and a caller who
/// names a directory on the command line must not be silently redirected to it.
///
/// Pure so the precedence can be tested without touching process-global
/// environment variables.
pub fn resolve_data_dir(
    env_value: Option<&OsStr>,
    flag: Option<&Path>,
    home: Option<&Path>,
) -> Result<PathBuf> {
    let dir = match flag {
        Some(path) => path.to_path_buf(),
        None => match env_value.filter(|value| !value.is_empty()) {
            Some(value) => PathBuf::from(value),
            None => {
                let home =
                    home.context("HOME is not set; pass --data-dir or set ORCA_USER_DATA_PATH")?;
                home.join(".config").join("orca-rs")
            }
        },
    };
    reject_stock_data_dir(&dir, home)?;
    Ok(dir)
}

/// orca-rs must never read or write the stock Orca data folder.
fn reject_stock_data_dir(dir: &Path, home: Option<&Path>) -> Result<()> {
    if let Some(home) = home {
        let stock = home.join(".config").join("orca");
        if dir == stock {
            bail!(
                "refusing to use {}: orca-rs never touches the stock Orca data directory",
                stock.display()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn home() -> PathBuf {
        PathBuf::from("/home/tester")
    }

    #[test]
    fn flag_beats_env_beats_default() -> Result<()> {
        let env = OsString::from("/tmp/env-dir");
        assert_eq!(
            resolve_data_dir(Some(&env), Some(Path::new("/tmp/flag")), Some(&home()))?,
            PathBuf::from("/tmp/flag")
        );
        assert_eq!(
            resolve_data_dir(Some(&env), None, Some(&home()))?,
            PathBuf::from("/tmp/env-dir")
        );
        assert_eq!(
            resolve_data_dir(None, Some(Path::new("/tmp/flag")), Some(&home()))?,
            PathBuf::from("/tmp/flag")
        );
        assert_eq!(
            resolve_data_dir(None, None, Some(&home()))?,
            home().join(".config/orca-rs")
        );
        Ok(())
    }

    #[test]
    fn empty_env_falls_through_to_the_flag() -> Result<()> {
        let empty = OsString::new();
        assert_eq!(
            resolve_data_dir(Some(&empty), Some(Path::new("/tmp/flag")), Some(&home()))?,
            PathBuf::from("/tmp/flag")
        );
        assert_eq!(
            resolve_data_dir(Some(&empty), None, Some(&home()))?,
            home().join(".config/orca-rs")
        );
        Ok(())
    }

    #[test]
    fn the_stock_orca_dir_is_refused() {
        let stock = home().join(".config/orca");
        let error = resolve_data_dir(None, Some(&stock), Some(&home())).unwrap_err();
        assert!(error.to_string().contains("stock Orca"), "{error}");
    }

    #[test]
    fn defaults_are_valid() {
        FileConfig::default().validate().unwrap();
    }

    #[test]
    fn bad_values_are_rejected() {
        let mut config = FileConfig::default();
        config.server.keepalive_seconds = 0;
        assert!(config.validate().is_err());

        let mut config = FileConfig::default();
        config.server.max_request_bytes = 0;
        assert!(config.validate().is_err());

        let mut config = FileConfig::default();
        config.server.socket_name = "../escape.sock".into();
        assert!(config.validate().is_err());

        let mut config = FileConfig::default();
        config.logging.level = "loud".into();
        assert!(config.validate().is_err());

        let config = FileConfig {
            websocket: Some(WebSocketSection {
                max_connections: 0,
                ..WebSocketSection::default()
            }),
            ..FileConfig::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn a_zero_idle_timeout_is_rejected() {
        let config = FileConfig {
            websocket: Some(WebSocketSection {
                idle_timeout_seconds: 0,
                ..WebSocketSection::default()
            }),
            ..FileConfig::default()
        };
        let error = config.validate().unwrap_err();
        assert!(
            error.to_string().contains("idle_timeout_seconds"),
            "{error}"
        );
    }

    #[test]
    fn advertise_accepts_an_ip_or_a_hostname() {
        for host in [
            "192.0.2.10",
            "2001:db8::1",
            "runtime.example",
            "box.local",
            "example.com.",
        ] {
            validate_advertise_host(host)
                .unwrap_or_else(|error| panic!("{host:?} must be valid: {error}"));
        }
    }

    #[test]
    fn advertise_rejects_wildcards_whitespace_and_garbage() {
        for host in [
            "0.0.0.0",
            "::",
            "::0",
            "",
            " ",
            "   ",
            "a b",
            "runtime example",
            "ws://runtime.example",
            "runtime.example:6770",
            "runtime.example/path",
            "-bad.example",
            "bad-.example",
            "under_score.example",
            "192.0.2.10/8",
        ] {
            let result = validate_advertise_host(host);
            assert!(result.is_err(), "{host:?} must be rejected");
        }
    }

    #[test]
    fn config_load_rejects_a_bad_advertise_address() {
        let config = FileConfig {
            websocket: Some(WebSocketSection {
                advertise: Some("0.0.0.0".into()),
                ..WebSocketSection::default()
            }),
            ..FileConfig::default()
        };
        let error = config.validate().unwrap_err();
        assert!(error.to_string().contains("websocket.advertise"), "{error}");
    }

    #[test]
    fn toml_parses_and_keeps_defaults_for_missing_fields() -> Result<()> {
        let config: FileConfig = toml::from_str(
            r#"
            [server]
            keepalive_seconds = 3
            "#,
        )?;
        assert_eq!(config.server.keepalive_seconds, 3);
        assert_eq!(config.server.max_request_bytes, DEFAULT_MAX_REQUEST_BYTES);
        assert_eq!(config.server.socket_name, DEFAULT_SOCKET_NAME);
        assert_eq!(config.logging.level, "info");
        assert!(
            config.websocket.is_none(),
            "the transport is off by default"
        );
        Ok(())
    }

    #[test]
    fn the_wire_trace_is_off_by_default_and_parses_from_the_file() -> Result<()> {
        let config = FileConfig::default();
        assert!(!config.logging.wire_trace, "the wire trace must be opt-in");

        let config: FileConfig = toml::from_str("[logging]\nwire_trace = true\n")?;
        assert!(config.logging.wire_trace);
        Ok(())
    }

    #[test]
    fn the_wire_trace_env_override_is_strict() -> Result<()> {
        assert_eq!(wire_trace_from_env(None)?, None);
        assert_eq!(wire_trace_from_env(Some(""))?, None);
        assert_eq!(wire_trace_from_env(Some("   "))?, None);
        for on in ["1", "true", "YES", "on"] {
            assert_eq!(wire_trace_from_env(Some(on))?, Some(true), "{on}");
        }
        for off in ["0", "false", "No", "off"] {
            assert_eq!(wire_trace_from_env(Some(off))?, Some(false), "{off}");
        }
        assert!(
            wire_trace_from_env(Some("maybe")).is_err(),
            "a typo must not silently leave a capture on"
        );
        Ok(())
    }

    #[test]
    fn the_ptyd_scope_launch_is_off_unless_the_config_enables_it() -> Result<()> {
        let config = FileConfig::default();
        assert!(
            !config.server.ptyd_systemd_scope,
            "a plain detached daemon is the default launch"
        );

        let config: FileConfig = toml::from_str(
            r#"
            [server]
            ptyd_systemd_scope = true
            "#,
        )?;
        assert!(config.server.ptyd_systemd_scope);
        Ok(())
    }

    #[test]
    fn websocket_section_defaults_and_overrides() -> Result<()> {
        let config: FileConfig = toml::from_str("[websocket]\n")?;
        let websocket = config.websocket.expect("the section enables it");
        assert_eq!(websocket.bind, DEFAULT_WEBSOCKET_BIND);
        assert_eq!(websocket.port, DEFAULT_WEBSOCKET_PORT);
        assert_eq!(
            websocket.listen_addr()?,
            SocketAddr::from(([127, 0, 0, 1], 6770))
        );
        assert!(websocket.refuse_public, "D6 default");
        assert_eq!(websocket.max_connections, 64);
        assert_eq!(websocket.idle_timeout_seconds, 600);
        assert!(websocket.advertise.is_none());

        let config: FileConfig = toml::from_str(
            r#"
            [websocket]
            bind = "127.0.0.1"
            port = 0
            refuse_public = false
            "#,
        )?;
        let websocket = config.websocket.expect("the section enables it");
        assert_eq!(websocket.port, 0);
        assert!(!websocket.refuse_public);
        assert_eq!(websocket.listen_addr()?.port(), 0);
        Ok(())
    }

    #[test]
    fn a_hostname_bind_is_rejected() {
        let config: FileConfig = toml::from_str("[websocket]\nbind = \"localhost\"\n").unwrap();
        let websocket = config.websocket.unwrap();
        let error = websocket.listen_addr().unwrap_err();
        assert!(error.to_string().contains("IP address"), "{error}");
    }
}
