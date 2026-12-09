//! Per-source authentication rate limiting, and rate-limited logging.
//!
//! OR-08 bounded the work one connection may do before `e2ee_auth`; this module
//! bounds how many attempts one source address may burn. Without it a peer that
//! can reach the port may guess device tokens for free: every attempt costs the
//! server an X25519 exchange and an Ed25519 verification.
//!
//! The state is per source IP, in memory, and bounded in size: a flood from many
//! distinct addresses evicts the oldest entries instead of growing the map.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Failed `e2ee_auth` attempts a source may make inside one window.
pub const AUTH_FAILURE_LIMIT: u32 = 10;
/// The window those attempts are counted in.
pub const AUTH_FAILURE_WINDOW: Duration = Duration::from_secs(60);
/// First block after the limit is hit; later blocks double.
pub const AUTH_BLOCK_BASE: Duration = Duration::from_secs(60);
/// Ceiling for the doubling backoff.
pub const AUTH_BLOCK_MAX: Duration = Duration::from_secs(15 * 60);
/// Sources tracked at once. Past this the oldest entry is evicted.
pub const MAX_TRACKED_SOURCES: usize = 1024;
/// How often a rate-limited warn may be emitted per event class.
const LOG_PERIOD: Duration = Duration::from_secs(30);

#[derive(Debug)]
struct SourceState {
    failures: u32,
    window_start: Instant,
    blocked_until: Option<Instant>,
    /// How many times this source has been blocked in a row, for the backoff.
    strikes: u32,
}

impl SourceState {
    fn new(now: Instant) -> Self {
        Self {
            failures: 0,
            window_start: now,
            blocked_until: None,
            strikes: 0,
        }
    }

    fn is_idle(&self, now: Instant, window: Duration) -> bool {
        self.blocked_until.is_none_or(|until| until <= now)
            && now.saturating_duration_since(self.window_start) >= window
    }
}

#[derive(Debug)]
struct Inner {
    sources: HashMap<IpAddr, SourceState>,
    /// Insertion order, so eviction and sweeping can start at the oldest entry.
    order: VecDeque<IpAddr>,
    /// Set when the table is so full of blocked sources that a new one cannot
    /// be tracked. Every untracked source is then refused until it elapses:
    /// a short global backoff instead of dropping an attacker's block.
    saturated_until: Option<Instant>,
}

impl Inner {
    fn is_currently_blocked(&self, source: IpAddr, now: Instant) -> bool {
        self.sources
            .get(&source)
            .and_then(|state| state.blocked_until)
            .is_some_and(|until| until > now)
    }
}

/// The limiter's key for a source address.
///
/// IPv4 is per-address. IPv6 is per **/64**: a single subscriber usually owns a
/// whole /64, so keying on the full 128-bit address would let a client rotate
/// the low bits and get a fresh budget per connection. An IPv4-mapped IPv6
/// address is the same peer as its IPv4 form, so both map to the IPv4 key.
fn source_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                const LOW_64: u128 = u64::MAX as u128;
                IpAddr::V6(Ipv6Addr::from(v6.to_bits() & !LOW_64))
            }
        },
    }
}

/// A bounded, per-source limiter for failed authentication attempts.
#[derive(Debug)]
pub struct AuthFailureLimiter {
    inner: Mutex<Inner>,
    limit: u32,
    window: Duration,
    block_base: Duration,
    block_max: Duration,
    max_sources: usize,
    /// One line per period when the table saturates, so a flood of distinct
    /// sources is visible without logging every refusal.
    saturation_log: LogGate,
}

impl Default for AuthFailureLimiter {
    fn default() -> Self {
        Self::with_limits(
            AUTH_FAILURE_LIMIT,
            AUTH_FAILURE_WINDOW,
            AUTH_BLOCK_BASE,
            AUTH_BLOCK_MAX,
            MAX_TRACKED_SOURCES,
        )
    }
}

impl AuthFailureLimiter {
    pub fn with_limits(
        limit: u32,
        window: Duration,
        block_base: Duration,
        block_max: Duration,
        max_sources: usize,
    ) -> Self {
        Self {
            inner: Mutex::new(Inner {
                sources: HashMap::new(),
                order: VecDeque::new(),
                saturated_until: None,
            }),
            limit: limit.max(1),
            window,
            block_base,
            block_max,
            max_sources: max_sources.max(1),
            saturation_log: LogGate::new(LOG_PERIOD),
        }
    }

    /// How long `source` is still refused for, or `None` when it may connect.
    ///
    /// An expired block is dropped here, so a peer that stops guessing is not
    /// punished forever.
    pub fn blocked_for(&self, source: IpAddr) -> Option<Duration> {
        self.blocked_for_at(source, Instant::now())
    }

    pub fn blocked_for_at(&self, source: IpAddr, now: Instant) -> Option<Duration> {
        let source = source_key(source);
        let mut inner = self.lock();
        if let Some(state) = inner.sources.get_mut(&source) {
            return match state.blocked_until {
                Some(until) if until > now => Some(until.saturating_duration_since(now)),
                Some(_) => {
                    // The block elapsed: start a fresh window rather than
                    // counting the failures that caused the block all over
                    // again.
                    state.blocked_until = None;
                    state.failures = 0;
                    state.window_start = now;
                    None
                }
                None => None,
            };
        }
        // An untracked source is normally allowed. Only the saturated state (the
        // table is full of still-blocked sources) refuses it.
        inner
            .saturated_until
            .filter(|until| *until > now)
            .map(|until| until.saturating_duration_since(now))
    }

    /// Count one failed `e2ee_auth` from `source`.
    pub fn record_failure(&self, source: IpAddr) {
        self.record_failure_at(source, Instant::now());
    }

    pub fn record_failure_at(&self, source: IpAddr, now: Instant) {
        let source = source_key(source);
        let mut inner = self.lock();
        inner.sweep(now, self.window, self.max_sources);
        if !inner.sources.contains_key(&source)
            && !inner.insert(
                source,
                SourceState::new(now),
                self.max_sources,
                now,
                self.block_base,
            )
        {
            // Refused a slot because every tracked source is still blocked:
            // `saturated_until` now refuses this source (and every other
            // untracked one) for a short backoff, so the flood cannot buy an
            // attacker a fresh budget by evicting its own block.
            let tracked = inner.sources.len();
            drop(inner);
            let (should_log, suppressed) = self.saturation_log.check(now);
            if should_log {
                tracing::warn!(
                    tracked,
                    suppressed,
                    "failed-authentication limiter is saturated with blocked sources; refusing untracked sources until the backoff elapses"
                );
            }
            return;
        }
        let Some(state) = inner.sources.get_mut(&source) else {
            return;
        };
        if state.blocked_until.is_some_and(|until| until > now) {
            // Guessing while blocked does not extend the block; the block
            // itself is the answer.
            return;
        }
        if now.saturating_duration_since(state.window_start) >= self.window {
            state.failures = 0;
            state.window_start = now;
        }
        state.failures = state.failures.saturating_add(1);
        if state.failures >= self.limit {
            state.strikes = state.strikes.saturating_add(1);
            let factor = 1u32 << state.strikes.saturating_sub(1).min(4);
            let block = self.block_base.saturating_mul(factor).min(self.block_max);
            state.blocked_until = Some(now + block);
            state.failures = 0;
            state.window_start = now;
        }
    }

    /// A successful authentication clears the source entirely.
    pub fn record_success(&self, source: IpAddr) {
        let source = source_key(source);
        let mut inner = self.lock();
        if inner.sources.remove(&source).is_some() {
            inner.order.retain(|entry| *entry != source);
        }
    }

    /// How many sources are tracked right now. Bounded by `max_sources`.
    pub fn tracked_sources(&self) -> usize {
        self.lock().sources.len()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A poisoned limiter must not take the whole transport down: the worst
        // case of using a half-updated map is a missed block, never a panic in
        // the accept loop.
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }
}

impl Inner {
    /// Track `source`, evicting only sources that are **not** currently blocked.
    ///
    /// Returns `false` when every entry is blocked and the table is full: in
    /// that case the caller sets `saturated_until` and refuses untracked sources
    /// for a short backoff, rather than deleting a block the flood was meant to
    /// erase.
    fn insert(
        &mut self,
        source: IpAddr,
        state: SourceState,
        max_sources: usize,
        now: Instant,
        block_base: Duration,
    ) -> bool {
        while self.sources.len() >= max_sources {
            let victim = self
                .order
                .iter()
                .copied()
                .find(|candidate| !self.is_currently_blocked(*candidate, now));
            let Some(victim) = victim else {
                self.saturated_until = Some(now + block_base);
                return false;
            };
            self.sources.remove(&victim);
            self.order.retain(|entry| *entry != victim);
        }
        self.order.push_back(source);
        self.sources.insert(source, state);
        true
    }

    /// Drop expired entries once the map has grown, so a long-lived server does
    /// not keep a source forever.
    fn sweep(&mut self, now: Instant, window: Duration, max_sources: usize) {
        if self.sources.len() <= max_sources / 2 {
            return;
        }
        let mut kept = VecDeque::with_capacity(self.order.len());
        for source in std::mem::take(&mut self.order) {
            match self.sources.get(&source) {
                Some(state) if !state.is_idle(now, window) => kept.push_back(source),
                Some(_) => {
                    self.sources.remove(&source);
                }
                None => {}
            }
        }
        self.order = kept;
    }
}

/// A once-per-period gate for a log line, with a suppressed count.
///
/// The pre-auth paths run once per connection, so a peer that connects in a loop
/// would otherwise write one warning (and one syscall) per attempt.
#[derive(Debug)]
pub struct LogGate {
    period: Duration,
    state: Mutex<LogGateState>,
}

#[derive(Debug)]
struct LogGateState {
    next: Option<Instant>,
    suppressed: u64,
}

impl LogGate {
    pub fn new(period: Duration) -> Self {
        Self {
            period,
            state: Mutex::new(LogGateState {
                next: None,
                suppressed: 0,
            }),
        }
    }

    /// Returns `(should_log, suppressed_since_last)` and arms the next period.
    pub fn check(&self, now: Instant) -> (bool, u64) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        match state.next {
            Some(next) if now < next => {
                state.suppressed = state.suppressed.saturating_add(1);
                (false, 0)
            }
            _ => {
                let suppressed = std::mem::take(&mut state.suppressed);
                state.next = Some(now + self.period);
                (true, suppressed)
            }
        }
    }
}

/// The log gates the WebSocket transport uses. Process-wide: logging is global
/// by nature, and sharing the gates keeps a flood to one line per period no
/// matter how many listeners or tests run.
pub struct WebSocketLogs {
    pub refused_source: LogGate,
    pub over_cap: LogGate,
    pub auth_failure: LogGate,
    pub bad_frame: LogGate,
}

impl Default for WebSocketLogs {
    fn default() -> Self {
        Self {
            refused_source: LogGate::new(LOG_PERIOD),
            over_cap: LogGate::new(LOG_PERIOD),
            auth_failure: LogGate::new(LOG_PERIOD),
            bad_frame: LogGate::new(LOG_PERIOD),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn ip(last: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, last))
    }

    fn limiter() -> AuthFailureLimiter {
        AuthFailureLimiter::with_limits(
            3,
            Duration::from_secs(60),
            Duration::from_secs(30),
            Duration::from_secs(300),
            8,
        )
    }

    #[test]
    fn the_limit_blocks_after_the_configured_failures() {
        let limiter = limiter();
        let now = Instant::now();
        let source = ip(1);
        limiter.record_failure_at(source, now);
        limiter.record_failure_at(source, now);
        assert_eq!(limiter.blocked_for_at(source, now), None);
        limiter.record_failure_at(source, now);
        assert_eq!(
            limiter.blocked_for_at(source, now),
            Some(Duration::from_secs(30))
        );
    }

    #[test]
    fn a_block_expires_and_the_next_window_starts_clean() {
        let limiter = limiter();
        let start = Instant::now();
        let source = ip(2);
        for _ in 0..3 {
            limiter.record_failure_at(source, start);
        }
        assert!(limiter.blocked_for_at(source, start).is_some());
        let later = start + Duration::from_secs(31);
        assert_eq!(limiter.blocked_for_at(source, later), None);
        // One failure after the block is not a second block.
        limiter.record_failure_at(source, later);
        assert_eq!(limiter.blocked_for_at(source, later), None);
    }

    #[test]
    fn repeated_blocks_back_off_and_stop_at_the_ceiling() {
        let limiter = limiter();
        let mut now = Instant::now();
        let source = ip(3);
        let mut previous = Duration::ZERO;
        for _ in 0..6 {
            for _ in 0..3 {
                limiter.record_failure_at(source, now);
            }
            let block = limiter
                .blocked_for_at(source, now)
                .expect("a block after the limit");
            assert!(block >= previous, "{block:?} must not shrink");
            previous = block;
            now += block + Duration::from_secs(1);
        }
        assert_eq!(previous, Duration::from_secs(300), "the ceiling is 300s");
    }

    #[test]
    fn a_success_clears_the_source() {
        let limiter = limiter();
        let now = Instant::now();
        let source = ip(4);
        limiter.record_failure_at(source, now);
        limiter.record_failure_at(source, now);
        limiter.record_success(source);
        assert_eq!(limiter.tracked_sources(), 0);
        limiter.record_failure_at(source, now);
        limiter.record_failure_at(source, now);
        assert_eq!(
            limiter.blocked_for_at(source, now),
            None,
            "a success must reset the failure count"
        );
    }

    #[test]
    fn a_flood_of_distinct_sources_stays_bounded() {
        let limiter = limiter();
        let now = Instant::now();
        for last in 0..200u8 {
            limiter.record_failure_at(
                IpAddr::V4(Ipv4Addr::new(10, 1, 0, last.wrapping_add(1))),
                now,
            );
        }
        assert!(
            limiter.tracked_sources() <= 8,
            "tracked {} sources, cap is 8",
            limiter.tracked_sources()
        );
    }

    #[test]
    fn a_blocked_source_survives_a_flood_of_new_sources() {
        let limiter = limiter();
        let now = Instant::now();
        let blocked = ip(1);
        for _ in 0..3 {
            limiter.record_failure_at(blocked, now);
        }
        assert!(limiter.blocked_for_at(blocked, now).is_some());

        // Eviction used to be oldest-first, so this flood deleted the block.
        for n in 0..1100u32 {
            let source = IpAddr::V4(Ipv4Addr::new(10, 1, (n / 256) as u8, (n % 256) as u8));
            limiter.record_failure_at(source, now);
        }
        assert!(
            limiter.blocked_for_at(blocked, now).is_some(),
            "a blocked source must not be evicted by a flood"
        );
    }

    #[test]
    fn a_table_full_of_blocks_refuses_new_sources() {
        let limiter = limiter();
        let now = Instant::now();
        // Block every slot (max_sources = 8).
        for last in 1..=8u8 {
            for _ in 0..3 {
                limiter.record_failure_at(ip(last), now);
            }
        }
        // A new source cannot be tracked while every entry is blocked.
        limiter.record_failure_at(ip(9), now);
        assert!(
            limiter.blocked_for_at(ip(9), now).is_some(),
            "an untracked source is refused while the table is full of blocks"
        );
        assert!(limiter.tracked_sources() <= 8);
        // The backoff is short, not permanent.
        let later = now + Duration::from_secs(31);
        assert_eq!(limiter.blocked_for_at(ip(9), later), None);
    }

    #[test]
    fn ipv6_sources_are_keyed_on_their_64_prefix() {
        let limiter = limiter();
        let now = Instant::now();
        let first: IpAddr = "2001:db8:1:2::1".parse().expect("an IPv6 address");
        for _ in 0..3 {
            limiter.record_failure_at(first, now);
        }
        let sibling: IpAddr = "2001:db8:1:2:aaaa::2".parse().expect("an IPv6 address");
        assert!(
            limiter.blocked_for_at(sibling, now).is_some(),
            "the same /64 must share the block"
        );
        let other: IpAddr = "2001:db8:1:3::1".parse().expect("an IPv6 address");
        assert_eq!(limiter.blocked_for_at(other, now), None);
        assert_eq!(limiter.tracked_sources(), 1, "one /64 is one entry");
    }

    #[test]
    fn an_ipv4_mapped_source_shares_the_ipv4_entry() {
        let limiter = limiter();
        let now = Instant::now();
        let mapped: IpAddr = "::ffff:10.0.0.9".parse().expect("a mapped address");
        for _ in 0..3 {
            limiter.record_failure_at(mapped, now);
        }
        assert!(limiter.blocked_for_at(ip(9), now).is_some());
        assert_eq!(limiter.tracked_sources(), 1);
    }

    #[test]
    fn log_gate_reports_the_suppressed_count() {
        let gate = LogGate::new(Duration::from_secs(30));
        let start = Instant::now();
        assert_eq!(gate.check(start), (true, 0));
        for _ in 0..4 {
            assert_eq!(gate.check(start + Duration::from_secs(1)), (false, 0));
        }
        assert_eq!(gate.check(start + Duration::from_secs(31)), (true, 4));
    }
}
