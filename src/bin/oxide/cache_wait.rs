//! One command's whole wait for Cargo's package-cache lock.
//!
//! A command can wait before it leases a slot and again inside the freshness
//! probe. Both parts count towards one total here, so the limits and messages
//! describe the whole wait. Progress is judged by who *holds* the lock
//! (`cargo_lock`), never by who merely has the file open: a queue that keeps
//! moving is waited out, a holder that stays put is not.
//!
//! Owning contract: `docs/knowledge/contracts/workflow.md` (Cargo's
//! package-cache lock).

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

/// The limits of a wait without an admission deadline.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    /// How long the same process may hold the lock before the wait gives up.
    pub(crate) stalled: Duration,
    /// How long one command may wait in all, however often the lock moves.
    pub(crate) total: Duration,
    /// How long the same process may hold the lock before the probe gives its
    /// slot back. Longer than an ordinary `cargo metadata`, so a short turn
    /// never costs a second lease.
    pub(crate) keep_slot: Duration,
}

impl Limits {
    const DEFAULT: Self = Self {
        stalled: crate::budget::UNBUDGETED_LOCK_BOUND,
        total: Duration::from_secs(600),
        keep_slot: Duration::from_secs(5),
    };
}

/// How often one command gives a slot back before its probe waits in place.
/// This only guarantees that the lease loop ends.
const SLOT_RETURNS: u8 = 3;

/// Why a wait ended without the lock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Expiry {
    /// The command's admission deadline passed.
    Deadline,
    /// No change of holder was seen for `Limits::stalled`.
    Stalled,
    /// The lock kept moving, but the whole wait reached `Limits::total`.
    Total,
}

/// The accumulated wait. Only time spent waiting counts, so the lease between
/// two waits is not charged.
#[derive(Debug)]
pub(crate) struct CacheWait {
    deadline: Option<Instant>,
    limits: Limits,
    /// Waiting time of finished stretches.
    spent: Duration,
    /// Start of the current stretch.
    since: Option<Instant>,
    /// `waited()` when the lock last visibly changed hands.
    progress_at: Duration,
    /// The processes that have held the lock at every look since then. Empty
    /// until a holder is identified.
    holders: BTreeSet<i32>,
    slot_returns: u8,
}

impl CacheWait {
    /// The wait of a command with this admission deadline, if any. A given
    /// deadline replaces the other limits.
    pub(crate) fn new(deadline: Option<Instant>) -> Self {
        Self::with_limits(deadline, Limits::DEFAULT)
    }

    pub(crate) fn with_limits(deadline: Option<Instant>, limits: Limits) -> Self {
        Self {
            deadline,
            limits,
            spent: Duration::ZERO,
            since: None,
            progress_at: Duration::ZERO,
            holders: BTreeSet::new(),
            slot_returns: 0,
        }
    }

    pub(crate) fn waited(&self, now: Instant) -> Duration {
        self.spent
            + self
                .since
                .map_or(Duration::ZERO, |since| now.saturating_duration_since(since))
    }

    /// The command is waiting, and `holders` hold the lock. An empty set means
    /// that nobody could be identified. That is no evidence either way, so it
    /// never counts as progress.
    pub(crate) fn waiting(&mut self, holders: &BTreeSet<i32>, now: Instant) {
        self.since.get_or_insert(now);
        if holders.is_empty() {
            return;
        }
        if self.holders.is_empty() {
            self.holders.clone_from(holders);
            return;
        }
        self.holders.retain(|pid| holders.contains(pid));
        if self.holders.is_empty() {
            self.progress_at = self.waited(now);
            self.holders.clone_from(holders);
        }
    }

    /// The wait stops for now without evidence that the lock moved.
    pub(crate) fn pause(&mut self, now: Instant) {
        self.spent = self.waited(now);
        self.since = None;
    }

    /// The lock was free or reached this command: the wait ends with progress.
    pub(crate) fn clear(&mut self, now: Instant) {
        self.pause(now);
        self.progress_at = self.spent;
        self.holders.clear();
    }

    fn stalled(&self, now: Instant) -> Duration {
        self.waited(now).saturating_sub(self.progress_at)
    }

    pub(crate) fn has_deadline(&self) -> bool {
        self.deadline.is_some()
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub(crate) fn past_deadline(&self, now: Instant) -> bool {
        self.deadline.is_some_and(|deadline| now >= deadline)
    }

    /// The limit this wait has reached, if any.
    pub(crate) fn expired(&self, now: Instant) -> Option<Expiry> {
        if self.deadline.is_some() {
            return self.past_deadline(now).then_some(Expiry::Deadline);
        }
        if self.stalled(now) >= self.limits.stalled {
            return Some(Expiry::Stalled);
        }
        (self.waited(now) >= self.limits.total).then_some(Expiry::Total)
    }

    /// Time until the next limit, so a sleep never overshoots one.
    pub(crate) fn remaining(&self, now: Instant) -> Duration {
        if let Some(deadline) = self.deadline {
            return deadline.saturating_duration_since(now);
        }
        self.limits
            .stalled
            .saturating_sub(self.stalled(now))
            .min(self.limits.total.saturating_sub(self.waited(now)))
    }

    /// Whether a probe waiting in a leased slot should give the slot back.
    /// Only a holder that stays put justifies it. While the lock keeps moving
    /// the probe's own turn is coming, and leaving the queue would lose it.
    pub(crate) fn should_return_slot(&self, now: Instant) -> bool {
        self.since.is_some()
            && self.slot_returns < SLOT_RETURNS
            && self.stalled(now) >= self.limits.keep_slot
    }

    /// The probe gives its slot back. The wait goes on before the next lease.
    pub(crate) fn return_slot(&mut self, now: Instant) {
        self.slot_returns += 1;
        self.pause(now);
    }

    /// Whether this command already held a slot for part of the wait.
    pub(crate) fn returned_slot(&self) -> bool {
        self.slot_returns > 0
    }

    /// The clause that says why the wait gave up.
    pub(crate) fn reason(&self, expiry: Expiry, now: Instant) -> String {
        let secs = crate::cargo_lock::secs;
        match expiry {
            Expiry::Deadline => "the admission deadline passed".to_owned(),
            Expiry::Stalled if self.holders.is_empty() => format!(
                "oxide could not see who holds it, so it cannot tell whether the lock moved within {}",
                secs(self.stalled(now))
            ),
            Expiry::Stalled => format!("the holder did not change for {}", secs(self.stalled(now))),
            Expiry::Total => format!(
                "it kept changing hands, but one command waits at most {} in all",
                secs(self.limits.total)
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(start: Instant, secs: u64) -> Instant {
        start + Duration::from_secs(secs)
    }

    fn pids<const N: usize>(pids: [i32; N]) -> BTreeSet<i32> {
        BTreeSet::from(pids)
    }

    #[test]
    fn a_moving_lock_is_waited_out_up_to_the_total_limit() {
        let start = Instant::now();
        let mut wait = CacheWait::new(None);
        for turn in 0..12 {
            let now = at(start, u64::try_from(turn).unwrap() * 50);
            wait.waiting(&pids([100 + turn]), now);
            assert_eq!(wait.expired(now), None, "turn {turn}");
        }
        wait.waiting(&pids([200]), at(start, 599));
        assert_eq!(wait.expired(at(start, 599)), None);
        assert_eq!(wait.remaining(at(start, 599)), Duration::from_secs(1));
        assert_eq!(wait.expired(at(start, 600)), Some(Expiry::Total));
    }

    #[test]
    fn one_holder_ends_the_wait_even_while_others_share_or_come_and_go() {
        let start = Instant::now();
        let mut wait = CacheWait::new(None);
        wait.waiting(&pids([7, 8]), start);
        wait.waiting(&pids([7, 9]), at(start, 60));
        // Nobody identified at this look: neither progress nor a new holder.
        wait.waiting(&pids([]), at(start, 90));
        wait.waiting(&pids([7]), at(start, 119));
        assert_eq!(wait.expired(at(start, 119)), None);
        assert_eq!(wait.expired(at(start, 120)), Some(Expiry::Stalled));
        assert!(wait
            .reason(Expiry::Stalled, at(start, 120))
            .contains("did not change for 2m00s"));
    }

    #[test]
    fn an_unidentified_holder_keeps_the_no_progress_limit() {
        let start = Instant::now();
        let mut wait = CacheWait::new(None);
        wait.waiting(&pids([]), start);
        assert_eq!(wait.expired(at(start, 120)), Some(Expiry::Stalled));
        assert!(wait
            .reason(Expiry::Stalled, at(start, 120))
            .contains("could not see who holds it"));
    }

    /// The wait before leasing and the probe's wait are one total, the lease
    /// between them is not charged, and a returned slot carries the stall on.
    #[test]
    fn both_waits_count_as_one() {
        let start = Instant::now();
        let mut wait = CacheWait::new(None);
        wait.waiting(&pids([7]), start);
        wait.clear(at(start, 30));
        assert_eq!(wait.waited(at(start, 100)), Duration::from_secs(30));
        // The same process id again: the lock was seen free in between.
        wait.waiting(&pids([7]), at(start, 100));
        assert!(!wait.should_return_slot(at(start, 104)));
        assert!(wait.should_return_slot(at(start, 105)));
        wait.return_slot(at(start, 105));
        wait.waiting(&pids([7]), at(start, 106));
        assert_eq!(wait.waited(at(start, 220)), Duration::from_secs(149));
        assert_eq!(wait.expired(at(start, 220)), None);
        assert_eq!(wait.expired(at(start, 221)), Some(Expiry::Stalled));
    }

    #[test]
    fn slot_returns_are_bounded() {
        let start = Instant::now();
        let mut wait = CacheWait::new(None);
        for turn in 0..u64::from(SLOT_RETURNS) {
            wait.waiting(&pids([7]), at(start, turn * 10));
            assert!(wait.should_return_slot(at(start, turn * 10 + 5)));
            wait.return_slot(at(start, turn * 10 + 5));
            wait.clear(at(start, turn * 10 + 5));
        }
        wait.waiting(&pids([7]), at(start, 100));
        assert!(!wait.should_return_slot(at(start, 110)));
    }

    #[test]
    fn a_deadline_replaces_the_other_limits() {
        let start = Instant::now();
        let mut early = CacheWait::new(Some(at(start, 10)));
        early.waiting(&pids([7]), start);
        assert_eq!(early.expired(at(start, 9)), None);
        assert_eq!(early.expired(at(start, 10)), Some(Expiry::Deadline));
        let mut late = CacheWait::new(Some(at(start, 900)));
        late.waiting(&pids([7]), start);
        assert_eq!(late.expired(at(start, 899)), None);
        assert_eq!(late.expired(at(start, 900)), Some(Expiry::Deadline));
    }
}
