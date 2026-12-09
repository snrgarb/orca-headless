//! Wake-up lines for terminals that have orchestration mail waiting.
//!
//! Stock Orca writes one line into a coordinator's terminal when mail arrives,
//! so the coordinator notices without polling. The line is small, debounced per
//! terminal, and only written to an agent terminal. A worker terminal is not a
//! coordinator: it is already running the task it was given, and stock lets it
//! discover mail with `check` instead. A plain shell is never written to,
//! because the line contains backticks and a shell would run them.

use orca_proto::RpcError;

use crate::handlers::{open_store, terminal};
use crate::registry::HandlerContext;

use super::store_error;

/// The exact line stock's `Q7n` produces for one mailbox, framed the way stock
/// injects it into an agent terminal.
///
/// `Q7n` itself wraps the text in newlines; stock's prompt writer flattens any
/// control character to a space and appends one (`zFs`), so inside the
/// bracketed paste the line starts and ends with a space, not a newline. A
/// newline in a plain-shell coordinator would submit the backticks early.
///
/// `mailbox` is the address mail is waiting at; `run:<id>` scopes the command
/// to that Run, matching stock's `ATs`. `terminal` is the handle to read, which
/// the CLI passes for a terminal mailbox.
pub(crate) fn wake_line(
    count: usize,
    mailbox: Option<&str>,
    terminal: Option<&str>,
    ids: &[String],
) -> String {
    let noun = if count == 1 { "message" } else { "messages" };
    let ids = if ids.is_empty() {
        String::new()
    } else {
        format!(" ({})", ids.join(", "))
    };
    let mut command = String::from("orca orchestration check");
    if let Some(run) = mailbox.and_then(|mailbox| mailbox.strip_prefix("run:")) {
        command.push_str(&format!(" --run {run}"));
    }
    if let Some(terminal) = terminal {
        command.push_str(&format!(" --terminal {terminal}"));
    }
    format!(" You have {count} orchestration {noun}{ids}. Run `{command}`. ")
}

/// The bytes an agent TUI expects for injected text: bracketed paste, then a
/// separate Enter, so a newline inside the text does not submit early.
pub(crate) fn agent_prompt_payload(text: &str) -> Vec<u8> {
    let mut payload = Vec::with_capacity(text.len() + 14);
    payload.extend_from_slice(b"\x1b[200~");
    payload.extend_from_slice(text.as_bytes());
    payload.extend_from_slice(b"\x1b[201~");
    payload.push(b'\r');
    payload
}

/// Tell a terminal that `count` messages are waiting. Returns whether a line
/// was written; a debounced, worker or non-agent terminal is `Ok(false)`.
pub(crate) async fn deliver_wake(
    context: &HandlerContext,
    handle: &str,
    count: usize,
) -> Result<bool, RpcError> {
    if count == 0 {
        return Ok(false);
    }
    let (is_worker, is_agent) = {
        let store = open_store(context)?;
        let connection = store.connection();
        let is_worker = orca_store::orchestration::dispatch_for_terminal(connection, handle)
            .map_err(store_error)?
            .is_some();
        let is_agent = orca_store::agents::find_by_terminal(connection, handle)
            .map_err(store_error)?
            .is_some_and(|agent| agent.status != "exited");
        (is_worker, is_agent)
    };
    if is_worker || !is_agent {
        return Ok(false);
    }
    if !context.orchestration.claim_wake(handle) {
        return Ok(false);
    }
    let line = wake_line(count, None, Some(handle), &[]);
    terminal::send_agent_prompt(context, handle, &line).await
}

/// Wake every `check --wait` sleeping on this runtime.
pub(crate) fn signal_new_mail(context: &HandlerContext) {
    context.orchestration.notify_new_mail();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wake_line_matches_stock() {
        assert_eq!(
            wake_line(1, None, Some("term_abc"), &[]),
            " You have 1 orchestration message. Run `orca orchestration check --terminal term_abc`. "
        );
    }

    #[test]
    fn a_run_mailbox_scopes_the_command_and_lists_ids() {
        assert_eq!(
            wake_line(
                2,
                Some("run:run_1"),
                Some("term_abc"),
                &["msg_1".to_owned(), "msg_2".to_owned()]
            ),
            " You have 2 orchestration messages (msg_1, msg_2). Run `orca orchestration check --run run_1 --terminal term_abc`. "
        );
    }

    #[test]
    fn the_injected_prompt_has_no_bare_newline() {
        // A newline inside a plain shell's prompt would submit the backticks
        // before the agent can read them; the payload is one flattened line.
        let payload = agent_prompt_payload(&wake_line(1, None, Some("term_abc"), &[]));
        assert!(!payload.contains(&b'\n'), "{payload:?}");
    }
}
