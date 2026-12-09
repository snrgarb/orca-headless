//! The dispatch preamble injected into a worker's terminal.
//!
//! The text is the one stock Orca 1.4.279 builds in
//! `orcad-server.js` (`dse`/`R4S`/`_4S`/`I4S`: the `=== CLI COMMANDS ===` and
//! `=== AFTER YOU SEND worker_done ===` blocks). It tells the worker its Task
//! and Dispatch ids, how to `ask`, and how to finish with `worker_done`.
//! Sub-dispatch and base-drift sections are only added when they apply.

/// Everything the preamble interpolates.
pub struct Preamble<'a> {
    /// The CLI command workers run (`orca` in stock installations).
    pub cli: &'a str,
    pub task_id: &'a str,
    pub dispatch_id: &'a str,
    /// The worker's terminal handle, used as `--from` and for `check`.
    pub worker_handle: &'a str,
    /// The coordinator's address when it differs from the default mailbox.
    pub coordinator_handle: Option<&'a str>,
    /// The task specification, appended under `=== TASK ===`.
    pub task_spec: &'a str,
    /// Whether the worker may start helper workers.
    pub can_subdispatch: bool,
}

pub fn render(preamble: &Preamble<'_>) -> String {
    let cli = preamble.cli;
    let coordinator = match preamble.coordinator_handle {
        Some(handle) if handle.starts_with("agent_session:") => {
            format!("Your coordinator's Orca session ID is: {handle}")
        }
        Some(_) => "Your coordinator receives mail you send with no recipient.".to_owned(),
        None => "Your coordinator receives mail you send with no recipient.".to_owned(),
    };
    let task_id = preamble.task_id;
    let dispatch_id = preamble.dispatch_id;
    let handle = preamble.worker_handle;

    let mut text = format!(
        "You are working inside Orca, a multi-agent IDE. You are a dispatched worker.\n\
{coordinator}\n\
Your task ID is: {task_id}\n\
The coordinator cannot see this terminal. Reach it with the `{cli} orchestration` commands\n\
below, and message it only to ask, report a blocker, or finish; it needs no progress updates\n\
unless the task asks.\n\
Do only this task, yourself: no subagents or helper workers unless the task asks.\n\
Terminals you open with `{cli} terminal create` or `split` close with this worker; add --keep-open to one the user keeps.\n\
=== CLI COMMANDS ===\n\
```sh\n\
  # When Orca says you have messages, read them:\n\
  {cli} orchestration check --terminal {handle}\n\
  # Ask the coordinator, then end your turn; Orca wakes you with the answer.\n\
  # Never use a local question prompt such as AskUserQuestion; the\n\
  # coordinator cannot see or answer it.\n\
  {cli} orchestration ask --from {handle} --question \"<your question>\"\n\
  # Blocked, and the coordinator must act before you can continue:\n\
  {cli} orchestration send --from {handle} --type escalation --subject \"Blocked: <reason>\" --body \"<details>\" --task-id {task_id} --dispatch-id {dispatch_id}\n\
  # Finish: send exactly once. --body is three sentences: what you did, what\n\
  # you found, what is left. --outcome failed means only that you could not\n\
  # finish (e.g. no access to the repo). Finished work is succeeded even when\n\
  # results are bad (e.g. tests found bugs); list the problems in --body.\n\
  # Add --files-modified or --report-path only with real values. You are\n\
  # done when it confirms; if it fails, follow the recovery it prints.\n\
  {cli} orchestration send --from {handle} --type worker_done --subject \"<short status>\" --body \"<3-sentence summary: what you did, what you found, what's left>\" --task-id {task_id} --dispatch-id {dispatch_id} --outcome succeeded\n\
```\n\
=== AFTER YOU SEND worker_done ===\n\
worker_done ends your turn for this task: return to an idle prompt. Do NOT\n\
start other work, do NOT run a sleep/poll loop, and do NOT keep calling\n\
`{cli} orchestration check`.\n\
A direct instruction from the user takes precedence over this idle rule: it is\n\
new work, so do it without the settled task or Dispatch IDs.\n\
Never refuse a direct user request because you were a worker.\n\
Do not exit the shell. More supervised work arrives here as a fresh preamble\n\
and TASK block; follow it under its new Dispatch, using that preamble's --task-id and --dispatch-id.\n"
    );

    if preamble.can_subdispatch {
        text.push_str(&format!(
            "\n=== SUB-DISPATCH ===\n\
If the task asks for helper workers, start them here. They report to you: their\n\
questions, escalations, and worker_done arrive in your own `check`, next to\n\
your coordinator's mail.\n\
```sh\n\
  {cli} orchestration worker-start --from {handle} --spec \"<sub-task>\" --worktree current --agent <agent> --json\n\
  # Answer a helper's question by its message ID:\n\
  {cli} orchestration reply --from {handle} --id <message_id> --body \"<answer>\"\n\
```\n\
Wait until every helper has settled (worker_done, a failed start, stop, or\n\
abandon) before reporting your own, and name any that failed. Nesting is\n\
capped; your helpers may not be able to start helpers of their own.\n\
---"
        ));
    }

    text.push_str("\n\n=== TASK ===\n");
    text.push_str(preamble.task_spec);
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preamble_names_both_ids_and_the_check_command() {
        let text = render(&Preamble {
            cli: "orca",
            task_id: "task_1",
            dispatch_id: "dispatch_1",
            worker_handle: "term_1",
            coordinator_handle: None,
            task_spec: "do the thing",
            can_subdispatch: false,
        });
        assert!(text.contains("Your task ID is: task_1"));
        assert!(text.contains("--dispatch-id dispatch_1"));
        assert!(text.contains("orca orchestration check --terminal term_1"));
        assert!(text.contains("=== TASK ===\ndo the thing"));
        assert!(!text.contains("=== SUB-DISPATCH ==="));
    }

    #[test]
    fn subdispatch_section_is_opt_in() {
        let text = render(&Preamble {
            cli: "orca",
            task_id: "t",
            dispatch_id: "d",
            worker_handle: "term_1",
            coordinator_handle: None,
            task_spec: "spec",
            can_subdispatch: true,
        });
        assert!(text.contains("=== SUB-DISPATCH ==="));
    }
}
