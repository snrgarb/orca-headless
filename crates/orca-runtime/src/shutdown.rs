//! Graceful-shutdown signals.

use tokio::signal::unix::{signal, SignalKind};

/// Resolve on the first SIGTERM or SIGINT (Ctrl-C).
pub async fn shutdown_signal() {
    match signal(SignalKind::terminate()) {
        Ok(mut terminate) => match signal(SignalKind::interrupt()) {
            Ok(mut interrupt) => {
                tokio::select! {
                    _ = terminate.recv() => {}
                    _ = interrupt.recv() => {}
                }
            }
            Err(error) => {
                tracing::warn!(%error, "cannot listen for SIGINT; waiting for SIGTERM only");
                let _ = terminate.recv().await;
            }
        },
        Err(error) => {
            tracing::warn!(%error, "cannot listen for SIGTERM; falling back to Ctrl-C");
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}
