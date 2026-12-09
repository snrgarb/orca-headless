//! Wake-up lines for terminals that have orchestration mail waiting.
//!
//! Stock Orca writes one line into a coordinator's terminal when mail arrives,
//! so the coordinator notices without polling. The line is small, debounced per
//! terminal, and only written when the terminal is a live managed one. A worker
//! terminal is not a coordinator: it is already running the task it was given,
//! and stock lets it discover mail with `check` instead.

use orca_proto::RpcError;

use crate::handlers::{open_store, terminal};
use crate::registry::HandlerContext;

use super::store_error;

/// Tell a terminal that `count` messages are waiting. Returns whether a line
/// was written; a debounced or missing terminal is `Ok(false)`.
pub(crate) async fn deliver_wake(
    context: &HandlerContext,
    handle: &str,
    count: usize,
) -> Result<bool, RpcError> {
    if count == 0 {
        return Ok(false);
    }
    // A worker terminal is not woken: it is mid-task, and stock only wakes the
    // party that has to act on the mail.
    let is_worker = {
        let store = open_store(context)?;
        orca_store::orchestration::dispatch_for_terminal(store.connection(), handle)
            .map_err(store_error)?
            .is_some()
    };
    if is_worker {
        return Ok(false);
    }
    if !context.orchestration.claim_wake(handle) {
        return Ok(false);
    }
    let line = format!(
        "\nYou have {count} orchestration message{}. Run `orca orchestration check --terminal {handle}`\n",
        if count == 1 { "" } else { "s" }
    );
    terminal::write_to_handle(context, handle, line.as_bytes()).await
}

/// Wake every `check --wait` sleeping on this runtime.
pub(crate) fn signal_new_mail(context: &HandlerContext) {
    context.orchestration.notify_new_mail();
}
