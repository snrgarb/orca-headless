//! Startup and shutdown of a real runtime process.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use orca_proto::{capabilities, RuntimeFile, Transport, APP_VERSION};
use tokio::net::UnixListener;

use crate::config::Config;
use crate::host;
use crate::ids;
use crate::pairing::DeviceRegistry;
use crate::registry::{HandlerContext, Registry};
use crate::server::{RuntimeInfo, Server};
use crate::websocket::device_auth::DeviceAuth;
use crate::websocket::e2ee::E2eeKeypair;
use crate::websocket::source::SourcePolicy;
use crate::websocket::{WebSocketServer, WebSocketSettings};
use crate::{shutdown, time};

/// Run the runtime until SIGTERM/SIGINT.
///
/// Startup order matters: the data folder is private before anything is
/// written, the socket is bound before the discovery file is published, and the
/// discovery file is written atomically so the CLI never sees a half file.
pub async fn serve(config: Config) -> Result<()> {
    let data_dir = config.data_dir.clone();
    ensure_private_dir(&data_dir)?;

    // Hold an exclusive lock for the whole lifetime *before* probing or
    // touching the socket and the runtime file. Two runtimes starting at once
    // on one data folder now serialise here instead of racing the stale-socket
    // probe and clobbering each other's live socket.
    let _lock = RuntimeLock::acquire(&data_dir)?;

    // Open (and migrate) the store before advertising the runtime as ready.
    let store = orca_store::Store::open_in(&data_dir).context("open the runtime store")?;
    tracing::debug!(
        path = %store.path().display(),
        schema_version = store.schema_version()?,
        "store ready"
    );
    drop(store);

    let info = RuntimeInfo {
        runtime_id: ids::runtime_id()?,
        auth_token: ids::auth_token()?,
        machine_name: host::machine_name(),
        app_version: APP_VERSION.to_owned(),
        capabilities: capabilities(),
    };

    // Agent hooks bind loopback before the runtime is advertised, so a launch
    // never exists without the listener its hooks report to.
    let hooks = crate::agent_hooks::AgentHooks::start(data_dir.clone())
        .await
        .context("start the agent hook listener")?;
    hooks.restore();

    let socket_path = data_dir.join(&config.server.socket_name);
    let listener = bind_socket(&socket_path)?;
    // Any exit from here on — error or signal — removes the socket and the
    // discovery file.
    let _cleanup = Cleanup {
        data_dir: data_dir.clone(),
        socket_path: socket_path.clone(),
        runtime_id: info.runtime_id.clone(),
    };

    let mut transports = vec![Transport {
        kind: "unix".into(),
        endpoint: socket_path.to_string_lossy().into_owned(),
    }];

    let orchestration = std::sync::Arc::new(crate::orchestration::Hub::with_auto_release(
        std::time::Duration::from_secs(config.server.auto_release_seconds),
    ));
    let context = HandlerContext {
        runtime_id: info.runtime_id.clone(),
        machine_name: info.machine_name.clone(),
        app_version: info.app_version.clone(),
        capabilities: info.capabilities.clone(),
        data_dir: data_dir.clone(),
        workspaces_dir: config.workspaces_dir.clone(),
        hooks: hooks.clone(),
        orchestration: orchestration.clone(),
        ptyd_systemd_scope: config.server.ptyd_systemd_scope,
    };
    let registry = Registry::with_builtin(&context);
    // The monitor only signals from the store; it never owns a worker's
    // terminal, and it is aborted with the runtime process.
    crate::orchestration::monitor::spawn(context);

    let websocket = match &config.websocket {
        Some(section) => Some(
            start_websocket(
                section,
                &data_dir,
                &info,
                &registry,
                &config,
                &mut transports,
            )
            .await?,
        ),
        None => None,
    };

    let runtime_file = RuntimeFile {
        runtime_id: info.runtime_id.clone(),
        pid: std::process::id(),
        transports,
        auth_token: info.auth_token.clone(),
        started_at: time::now_iso8601(),
    };
    runtime_file
        .write_atomic(&data_dir)
        .with_context(|| format!("write {}", RuntimeFile::path(&data_dir).display()))?;

    tracing::info!(
        runtime_id = %info.runtime_id,
        pid = std::process::id(),
        socket = %socket_path.display(),
        websocket = websocket.is_some(),
        wire_trace = config.logging.wire_trace,
        "orca-rs runtime listening"
    );

    let server = Server::new(info, registry, config.server_config());
    let served = match websocket {
        Some((ws_server, ws_listener)) => {
            serve_both(server, listener, ws_server, ws_listener).await
        }
        None => server.serve(listener, shutdown::shutdown_signal()).await,
    };
    served.context("serve the runtime transports")?;
    tracing::info!("orca-rs runtime stopped");
    Ok(())
}

/// Load the keypair, choose the source policy, bind the listener and publish
/// its real endpoint (relevant when the port is 0).
async fn start_websocket(
    section: &crate::config::WebSocketSection,
    data_dir: &Path,
    info: &RuntimeInfo,
    registry: &Registry,
    config: &Config,
    transports: &mut Vec<Transport>,
) -> Result<(WebSocketServer, tokio::net::TcpListener)> {
    let listen = section.listen_addr()?;
    let settings = WebSocketSettings {
        policy: SourcePolicy {
            refuse_public: section.refuse_public,
        },
        max_connections: section.max_connections,
        idle_timeout: std::time::Duration::from_secs(section.idle_timeout_seconds),
        reauth_interval: std::time::Duration::from_secs(section.reauth_interval_seconds),
        wire_trace: config.logging.wire_trace,
        ..WebSocketSettings::new(listen)
    };
    // Persist before binding: the effective policy is auditable even if the
    // bind fails.
    settings.policy.persist(data_dir)?;

    // Load the host key before binding so a keypair failure never leaves a
    // listener open. If anything below fails, `serve` returns and its
    // `Cleanup` guard removes the unix socket (and any runtime file) this
    // process wrote before exiting.
    let keypair = E2eeKeypair::load_or_create(data_dir)?;
    let (listener, local) = WebSocketServer::bind(listen)
        .await
        .with_context(|| format!("bind the WebSocket listener on {listen}"))?;
    let auth: Arc<dyn DeviceAuth> = Arc::new(DeviceRegistry::new(data_dir));
    let server = WebSocketServer::new(
        info.clone(),
        registry.clone(),
        config.server_config(),
        keypair,
        auth,
        WebSocketSettings {
            listen: local,
            ..settings
        },
    );
    // A wildcard bind is not a connectable address: publish the configured
    // advertise address, or loopback when none is set.
    let endpoint = published_endpoint(local, section.advertise.as_deref());
    transports.push(Transport {
        kind: "websocket".into(),
        endpoint: endpoint.clone(),
    });
    tracing::info!(%endpoint, "WebSocket transport enabled");
    Ok((server, listener))
}

/// The `ws://` endpoint published in `orca-runtime.json`.
///
/// `bind` may be a wildcard (`0.0.0.0` / `::`), which a client cannot dial.
/// Publish `advertise` when the owner set one, else the loopback address of the
/// same family; a concrete bind address is published as-is.
fn published_endpoint(local: std::net::SocketAddr, advertise: Option<&str>) -> String {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    if let Some(host) = advertise {
        // `advertise` is validated as an IP literal or a hostname at config
        // load; an IPv6 literal must be bracketed in a URL.
        let host = match host.parse::<IpAddr>() {
            Ok(IpAddr::V6(_)) => format!("[{host}]"),
            _ => host.to_owned(),
        };
        return format!("ws://{host}:{}", local.port());
    }
    let ip = match local.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    format!("ws://{}", SocketAddr::new(ip, local.port()))
}

/// Run the unix and WebSocket servers until the process gets a shutdown signal.
async fn serve_both(
    server: Server,
    unix_listener: UnixListener,
    ws_server: WebSocketServer,
    ws_listener: tokio::net::TcpListener,
) -> std::io::Result<()> {
    let (sender, receiver) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown::shutdown_signal().await;
        let _ = sender.send(true);
    });
    let unix_receiver = receiver.clone();
    tokio::try_join!(
        server.serve(unix_listener, wait_for_shutdown(unix_receiver)),
        ws_server.serve(ws_listener, wait_for_shutdown(receiver)),
    )?;
    Ok(())
}

async fn wait_for_shutdown(mut receiver: tokio::sync::watch::Receiver<bool>) {
    while !*receiver.borrow() {
        if receiver.changed().await.is_err() {
            return;
        }
    }
}

/// Create the data folder and force it to 0700.
fn ensure_private_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)
        .with_context(|| format!("create data directory {}", path.display()))?;
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("inspect data directory {}", path.display()))?;
    if !metadata.is_dir() {
        bail!("{} is not a directory", path.display());
    }
    if metadata.permissions().mode() & 0o777 != 0o700 {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("make {} private", path.display()))?;
    }
    Ok(())
}

/// The exclusive runtime lock, held for the whole process lifetime.
///
/// `flock` is released automatically when the process exits (or the `File` is
/// dropped), so a crashed runtime never leaves a stale lock. The file itself is
/// intentionally never deleted: unlinking a lock file that another process may
/// be about to lock reintroduces the race it is meant to prevent.
#[derive(Debug)]
struct RuntimeLock {
    _file: File,
}

impl RuntimeLock {
    fn acquire(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join("orca-rs.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("open runtime lock {}", path.display()))?;
        // `mode` only applies on create; re-assert 0600 on an existing file so
        // a lock left by an older build is not world-readable.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("make runtime lock {} private", path.display()))?;
        if file.try_lock().is_err() {
            bail!(
                "another orca-rs runtime is already running on {}",
                data_dir.display()
            );
        }
        Ok(Self { _file: file })
    }
}

/// Bind the runtime socket 0600.
///
/// The caller holds [`RuntimeLock`], so this process is the only one that may
/// bind the socket: a stale file (from a crash) is removed and a fresh socket
/// is bound directly at its final path, with no temporary-name rename step that
/// could replace a live socket. The data directory is 0700 and is the real
/// guard; the 0600 mode is a second layer.
fn bind_socket(path: &Path) -> Result<UnixListener> {
    if path.exists() {
        match std::os::unix::net::UnixStream::connect(path) {
            Ok(_) => bail!(
                "another orca-rs runtime is already listening on {}",
                path.display()
            ),
            Err(_) => {
                std::fs::remove_file(path)
                    .with_context(|| format!("remove stale socket {}", path.display()))?;
            }
        }
    }
    let listener =
        UnixListener::bind(path).with_context(|| format!("bind unix socket {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("make socket {} private", path.display()))?;
    Ok(listener)
}

/// Removes the files this process published: the discovery file only when it
/// still carries our runtime id, and the socket we bound while holding the
/// runtime lock.
struct Cleanup {
    data_dir: std::path::PathBuf,
    socket_path: std::path::PathBuf,
    runtime_id: String,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        match RuntimeFile::remove_if_owner(&self.data_dir, &self.runtime_id) {
            Ok(true) => tracing::debug!("removed orca-runtime.json"),
            Ok(false) => {}
            Err(error) => tracing::warn!(%error, "could not remove orca-runtime.json"),
        }
        match std::fs::remove_file(&self.socket_path) {
            Ok(()) => tracing::debug!("removed the unix socket"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(%error, "could not remove the unix socket"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn data_dir_is_forced_private() -> Result<()> {
        let root = tempfile::tempdir()?;
        let data = root.path().join("data");
        std::fs::create_dir(&data)?;
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755))?;

        ensure_private_dir(&data)?;

        let mode = std::fs::metadata(&data)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        Ok(())
    }

    #[tokio::test]
    async fn socket_is_private_and_stale_files_are_replaced() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("s.sock");

        let listener = bind_socket(&path)?;
        let mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "socket must be 0600");
        drop(listener);

        // The file outlives the listener; binding again must clear the stale
        // socket rather than fail.
        let _listener = bind_socket(&path)?;
        Ok(())
    }

    #[test]
    fn the_runtime_lock_is_exclusive() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let first = RuntimeLock::acquire(dir.path())?;
        let second = RuntimeLock::acquire(dir.path());
        assert!(second.is_err(), "a second runtime must not take the lock");
        assert!(second.unwrap_err().to_string().contains("already running"));
        drop(first);
        // Once released, a fresh runtime can start again.
        let _third = RuntimeLock::acquire(dir.path())?;
        Ok(())
    }

    #[test]
    fn the_runtime_lock_is_private() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _lock = RuntimeLock::acquire(dir.path())?;
        let path = dir.path().join("orca-rs.lock");
        let mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the lock file must be 0600");
        Ok(())
    }

    #[test]
    fn published_endpoint_never_advertises_a_wildcard() {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

        let v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 6770);
        assert_eq!(published_endpoint(v4, None), "ws://127.0.0.1:6770");

        let v6 = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 6770);
        assert_eq!(published_endpoint(v6, None), "ws://[::1]:6770");

        let lan = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)), 6770);
        assert_eq!(published_endpoint(lan, None), "ws://10.0.0.5:6770");

        assert_eq!(
            published_endpoint(v4, Some("runtime.example")),
            "ws://runtime.example:6770"
        );
        assert_eq!(
            published_endpoint(v4, Some("2001:db8::1")),
            "ws://[2001:db8::1]:6770",
            "an IPv6 advertise address must be bracketed"
        );
    }

    #[tokio::test]
    async fn a_failed_websocket_bind_cleans_up_the_unix_socket() -> Result<()> {
        // Hold the port so the WebSocket bind fails after the unix socket was
        // already published.
        let blocker = std::net::TcpListener::bind("127.0.0.1:0")?;
        let taken = blocker.local_addr()?;

        let dir = tempfile::tempdir()?;
        let socket_path = dir.path().join(crate::config::DEFAULT_SOCKET_NAME);
        let config = Config {
            data_dir: dir.path().to_path_buf(),
            workspaces_dir: dir.path().join("workspaces"),
            server: crate::config::ServerSection::default(),
            logging: crate::config::LoggingSection::default(),
            websocket: Some(crate::config::WebSocketSection {
                bind: "127.0.0.1".into(),
                port: taken.port(),
                ..crate::config::WebSocketSection::default()
            }),
        };

        let error = serve(config).await.expect_err("the ws bind must fail");
        assert!(
            error.to_string().contains("WebSocket"),
            "unexpected error: {error}"
        );
        assert!(
            !socket_path.exists(),
            "the unix socket must be removed when startup fails"
        );
        drop(blocker);
        Ok(())
    }
}
