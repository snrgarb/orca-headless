//! Capability strings advertised by this runtime.
//!
//! The list is a single constant on purpose: the CLI treats it as its feature
//! switchboard, so a name must only appear once the matching method family is
//! actually implemented and tested. The terminal family is implemented, but
//! none of its optional capabilities is: there is no shell selection, no
//! split/retry, no durable prompt receipt and no OSC program status. The honest
//! answer stays empty until one of them is real, so the CLI keeps taking its
//! documented legacy paths instead of waiting for features that do not exist.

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
