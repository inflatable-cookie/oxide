//! Test-only entry points that drive pool operations and inject faults.

use super::*;

#[cfg(test)]
pub(in crate::lease) fn prune_injected(pool: &Path) -> Result<(), LeaseError> {
    Pool::open(pool)?.prune_storage()
}

#[cfg(test)]
thread_local! {
    /// Use removable recovery policy with directory-backed test storage.
    pub(super) static DEFER_ABANDONED_HOLDS: std::cell::Cell<bool> = const {
        std::cell::Cell::new(false)
    };
    pub(super) static PASSIVE_OPEN_DELAY: std::cell::Cell<std::time::Duration> = const {
        std::cell::Cell::new(std::time::Duration::ZERO)
    };
    /// One injected Barge failure on the next legacy adoption attempt, so a
    /// test can prove a refused adoption quarantines its row instead of
    /// refusing every command.
    pub(super) static FAIL_ADOPTION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Callback invoked right before acquiring the pool lock after
    /// out-of-lock preparation, so tests can simulate concurrent inventory or
    /// ledger changes deterministically.
    pub(super) static BEFORE_LOCK_HOOK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
    /// Count of deferred Barge hold drops observed in `Pool::drop` after
    /// verifying the pool lock was already released.
    pub(super) static DEFERRED_HOLD_DROPS_UNLOCKED: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(in crate::lease) fn fail_next_adoption() {
    FAIL_ADOPTION.with(|flag| flag.set(true));
}

#[cfg(test)]
pub(super) fn run_before_lock_hook() {
    let hook = BEFORE_LOCK_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(mut hook) = hook {
        hook();
        BEFORE_LOCK_HOOK.with(|slot| {
            if slot.borrow().is_none() {
                *slot.borrow_mut() = Some(hook);
            }
        });
    }
}

#[cfg(test)]
pub(super) fn record_deferred_hold_drop_unlocked(count: usize) {
    DEFERRED_HOLD_DROPS_UNLOCKED.with(|total| total.set(total.get() + count));
}

#[cfg(test)]
pub(in crate::lease) fn take_deferred_hold_drops_unlocked() -> usize {
    DEFERRED_HOLD_DROPS_UNLOCKED.with(|total| total.replace(0))
}

#[cfg(test)]
pub(in crate::lease) fn with_before_lock_hook<T>(
    hook: impl FnOnce() + 'static,
    body: impl FnOnce() -> T,
) -> T {
    let mut once = Some(hook);
    with_repeating_before_lock_hook(
        move || {
            if let Some(hook) = once.take() {
                hook();
            }
        },
        body,
    )
}

#[cfg(test)]
pub(in crate::lease) fn with_repeating_before_lock_hook<T>(
    mut hook: impl FnMut() + 'static,
    body: impl FnOnce() -> T,
) -> T {
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            BEFORE_LOCK_HOOK.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
    BEFORE_LOCK_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            hook();
        }));
    });
    let _clear = Clear;
    body()
}

#[cfg(test)]
pub(in crate::lease) fn with_passive_open_delay<T>(
    delay: std::time::Duration,
    body: impl FnOnce() -> T,
) -> T {
    struct Restore(std::time::Duration);
    impl Drop for Restore {
        fn drop(&mut self) {
            PASSIVE_OPEN_DELAY.with(|slot| slot.set(self.0));
        }
    }
    let _restore = Restore(PASSIVE_OPEN_DELAY.with(|slot| slot.replace(delay)));
    body()
}

#[test]
fn removable_pool_opens_leave_an_abandoned_slot_held() {
    use super::super::tests::{request, Fixture};

    let fixture = Fixture::new("removable-abandoned");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let workspace = fixture.dir("workspace");
    let leased = managed::lease_measured(request(&pool, &project, &workspace, "crashed")).unwrap();
    let lease_id = leased.grant.lease_id.clone();
    drop(leased);

    // Exercise real Barge holds and both pool-open routes on scratch storage.
    DEFER_ABANDONED_HOLDS.set(true);
    let prepared = prelock::prepare_open(&pool, None).unwrap();
    assert!(prepared.recovered.is_empty());
    assert!(matches!(
        prepared.planned_ledger.slots[0].state,
        SlotPersistState::Held
    ));
    let view = managed::ledger_view(&pool).unwrap();
    assert_eq!(view.slots[0].state, SlotOccupancy::Held);
    assert_eq!(view.slots[0].lease_id.as_deref(), Some(lease_id.as_str()));
    let fallback = Pool::open_observed_fallback(&pool, Phase::Accounting).unwrap();
    assert_eq!(fallback.ledger_view().slots[0].state, SlotOccupancy::Held);
    drop(fallback);
    assert!(matches!(
        managed::lease_measured(request(&pool, &project, &workspace, "next")),
        Err(LeaseError::Busy)
    ));

    // The same abandoned hold is immediately eligible on a directory pool.
    DEFER_ABANDONED_HOLDS.set(false);
    assert_eq!(
        managed::ledger_view(&pool).unwrap().slots[0].state,
        SlotOccupancy::Idle
    );
}
