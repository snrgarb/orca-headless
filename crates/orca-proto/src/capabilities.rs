//! Capability strings advertised by this runtime.
//!
//! The list is a single constant on purpose: the CLI treats it as its feature
//! switchboard, so a name must only appear once the matching method family is
//! actually implemented and tested. The terminal family is implemented without
//! any optional capabilities. The agent family is implemented in terminal mode:
//! launches work end to end with `/bin/sh`-free PTY command lines, the
//! local-presentation flag is produced as `presentation: "background"` and
//! `agent.launchReplay` is idempotent per `operationId`.
//!
//! Deliberately absent: `agent.launch.surface.v1` (no chat surface, D4) and
//! `agent.launch.prompt-carry.v1`, because a launch prompt is written to the
//! PTY best effort rather than guaranteed to reach the agent's own prompt.

/// Capability strings this build really implements.
pub const CAPABILITIES: &[&str] = &[
    // The stock CLI exchanges a pairing ticket for its lasting device token
    // only when the host advertises this (`npt` in the CLI bundle).
    "pairing.ticket-exchange.v1",
    "agent.launch.v2",
    "agent.launch.local-presentation.v1",
    "agent.launch.replay-required.v1",
    // Orchestration: the contract gate and the behaviours this runtime really
    // implements. Federation, peer mail and client-agent asks are absent.
    "orchestration.contract.v1",
    "orchestration.ask-returns-at-once.v1",
    "orchestration.worker-launch-preferences.v1",
    "orchestration.replay-only-retry.v1",
    "orchestration.worker-start-implicit-run.v1",
    // Runs stay bound to the coordinator that created them and `run-use`
    // switches between them, so the CLI can trust `runCurrent` per caller.
    "orchestration.retained-run-bindings.v1",
];

/// The capability list as the `status.get` result wants it.
pub fn capabilities() -> Vec<String> {
    CAPABILITIES.iter().map(|name| (*name).to_owned()).collect()
}
