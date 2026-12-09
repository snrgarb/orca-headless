//! Startup and shutdown of a real runtime process.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use orca_proto::{capabilities, RuntimeFile, Transport, APP_VERSION};
use tokio::net::UnixListener;

use crate::config::Config;
use crate::host;
use crate::ids;
use crate::registry::{HandlerContext, Registry};
use crate::server::{RuntimeInfo, Server};
use crate::websocket::device_auth::{DeviceAuth, FileDeviceAuth};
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

    let registry = Registry::with_builtin(&HandlerContext {
        runtime_id: info.runtime_id.clone(),
        machine_name: info.machine_name.clone(),
        app_version: info.app_version.clone(),
        capabilities: info.capabilities.clone(),
        data_dir: data_dir.clone(),
        workspaces_dir: config.workspaces_dir.clone(),
    });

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
        ..WebSocketSettings::new(listen)
    };
    // Persist before binding: the effective policy is auditable even if the
    // bind fails.
    settings.policy.persist(data_dir)?;

    let (listener, local) = WebSocketServer::bind(listen)
        .await
        .with_context(|| format!("bind the WebSocket listener on {listen}"))?;
    let keypair = E2eeKeypair::load_or_create(data_dir)?;
    let auth: Arc<dyn DeviceAuth> = Arc::new(FileDeviceAuth::new(data_dir));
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
    transports.push(Transport {
        kind: "websocket".into(),
        endpoint: format!("ws://{local}"),
    });
    tracing::info!(endpoint = %format!("ws://{local}"), "WebSocket transport enabled");
    Ok((server, listener))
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

/// Bind the runtime socket 0600. A stale socket file is removed; a live one
/// means another instance owns this data folder.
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
    // The data directory is 0700; that is the real guard. Bind under a
    // temporary name inside it, tighten the mode, then rename into place, so
    // the socket never appears at its public path with a wider mode.
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    let temporary = directory.join(format!(".s.{}", std::process::id()));
    if temporary.exists() {
        std::fs::remove_file(&temporary)
            .with_context(|| format!("remove stale socket {}", temporary.display()))?;
    }
    let listener = UnixListener::bind(&temporary)
        .with_context(|| format!("bind unix socket {}", temporary.display()))?;
    let result = (|| {
        std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("make socket {} private", temporary.display()))?;
        std::fs::rename(&temporary, path)
            .with_context(|| format!("publish unix socket {}", path.display()))
    })();
    if let Err(error) = result {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(listener)
}

/// Removes the socket and the discovery file, but only the discovery file this
/// process wrote.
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
}
