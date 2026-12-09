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
}

impl Default for ServerSection {
    fn default() -> Self {
        Self {
            socket_name: DEFAULT_SOCKET_NAME.to_owned(),
            keepalive_seconds: DEFAULT_KEEPALIVE_SECONDS,
            max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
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
    /// Address to publish in `orca-runtime.json` when `bind` is a wildcard.
    /// Unset means loopback is published instead of `0.0.0.0`/`::`.
    pub advertise: Option<String>,
}

impl Default for WebSocketSection {
    fn default() -> Self {
        Self {
            bind: DEFAULT_WEBSOCKET_BIND.to_owned(),
            port: DEFAULT_WEBSOCKET_PORT,
            refuse_public: true,
            max_connections: crate::websocket::DEFAULT_MAX_CONNECTIONS,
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
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LoggingSection {
    pub level: String,
}

impl Default for LoggingSection {
    fn default() -> Self {
        Self {
            level: "info".to_owned(),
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
        validate_socket_name(&self.server.socket_name)?;
        if let Some(websocket) = &self.websocket {
            websocket.listen_addr()?;
            if websocket.max_connections == 0 {
                bail!("websocket.max_connections must be at least 1");
            }
            if let Some(advertise) = &websocket.advertise {
                if advertise.trim().is_empty() {
                    bail!("websocket.advertise must not be empty when set");
                }
            }
        }
        // Validate the logging level now so a typo fails at startup rather than
        // silently disabling logs.
        crate::logging::level_filter(&self.logging.level)?;
        Ok(())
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
        Ok(Self {
            data_dir,
            server: file.server,
            logging: file.logging,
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

/// `ORCA_USER_DATA_PATH` if set and non-empty, else `--data-dir`, else
/// `~/.config/orca-rs`.
///
/// Pure so the precedence can be tested without touching process-global
/// environment variables.
pub fn resolve_data_dir(
    env_value: Option<&OsStr>,
    flag: Option<&Path>,
    home: Option<&Path>,
) -> Result<PathBuf> {
    let dir = match env_value.filter(|value| !value.is_empty()) {
        Some(value) => PathBuf::from(value),
        None => match flag {
            Some(path) => path.to_path_buf(),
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
    fn env_beats_flag_beats_default() -> Result<()> {
        let env = OsString::from("/tmp/env-dir");
        assert_eq!(
            resolve_data_dir(Some(&env), Some(Path::new("/tmp/flag")), Some(&home()))?,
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
