//! Capability strings advertised by this runtime.
//!
//! The list is a single constant on purpose: the CLI treats it as its feature
//! switchboard, so a name must only appear once the matching method family is
//! actually implemented and tested. OR-02 implements `status.get` and no
//! feature family, so the honest answer is empty. Later tickets append the
//! strings for the handlers they add.

/// Capability strings this build really implements.
pub const CAPABILITIES: &[&str] = &[
    // The stock CLI exchanges a pairing ticket for its lasting device token
    // only when the host advertises this (`npt` in the CLI bundle).
    "pairing.ticket-exchange.v1",
];

/// The capability list as the `status.get` result wants it.
pub fn capabilities() -> Vec<String> {
    CAPABILITIES.iter().map(|name| (*name).to_owned()).collect()
}
