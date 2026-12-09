//! In-process signalling for `check --wait` and coordinator wake-ups.
//!
//! The store is the source of truth; the hub only avoids polling in the common
//! "nothing is waiting yet" case. A missed notification is harmless because
//! every waiter queries the store before it sleeps.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use tokio::sync::watch;

/// The debounce window between two wake-up lines in the same terminal.
const WAKE_DEBOUNCE: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub struct Hub {
    /// A monotonically increasing generation. `check --wait` subscribes and
    /// waits for the next change, so a notification that lands between its store
    /// read and its sleep is still seen.
    generation: watch::Sender<u64>,
    last_wake: Mutex<HashMap<String, i64>>,
}

impl Default for Hub {
    fn default() -> Self {
        let (generation, _) = watch::channel(0);
        Self {
            generation,
            last_wake: Mutex::new(HashMap::new()),
        }
    }
}

impl Hub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Tell every `check --wait` that the mailbox may have changed.
    pub fn notify_new_mail(&self) {
        self.generation.send_modify(|generation| *generation += 1);
    }

    /// A subscription whose `changed()` resolves on the next new mail.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.generation.subscribe()
    }

    /// Whether a wake-up line may be written to this terminal now, recording
    /// the attempt. Returns true at most once per debounce window per handle.
    pub fn claim_wake(&self, handle: &str) -> bool {
        let now = crate::time::now_millis();
        let mut last = match self.last_wake.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let allowed = match last.get(handle) {
            Some(previous) => now.saturating_sub(*previous) >= WAKE_DEBOUNCE.as_millis() as i64,
            None => true,
        };
        if allowed {
            last.insert(handle.to_owned(), now);
        }
        allowed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_claims_are_debounced_per_terminal() {
        let hub = Hub::new();
        assert!(hub.claim_wake("term_a"));
        assert!(!hub.claim_wake("term_a"));
        assert!(hub.claim_wake("term_b"));
    }
}
