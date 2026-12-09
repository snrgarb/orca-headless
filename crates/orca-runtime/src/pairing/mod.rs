//! Pairing: the device registry, one-time tickets and the `orca://pair` offer.
//!
//! Phase 1 pairs an Orca **CLI** on another machine (runtime scope, D5). A
//! pairing offer carries a one-time ticket; the client authenticates with it
//! over the E2EE v2 WebSocket transport and calls `pairing.exchangeTicket`,
//! which consumes the ticket (atomically, so a race has exactly one winner) and
//! installs the lasting device token it supplies. Only a SHA-256 digest of each
//! token is ever written.
//!
//! The registry lives in `orca-devices.json` in the data dir. OR-08b's reader
//! re-reads that file on every authentication attempt, so a revocation takes
//! effect on the next attempt; this module keeps that property and never caches
//! the file.

pub mod offer;
pub mod registry;

pub use offer::{build_offer, pairing_url, PairingOffer};
pub use registry::{
    DeviceRecord, DeviceRegistry, ExchangeError, IssuedTicket, DEFAULT_TICKET_TTL_SECONDS,
    DEVICES_FILE_MAX_BYTES, DEVICES_FILE_NAME,
};
