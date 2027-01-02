//! Handing a slot back: the ordinary release, the refused-share restore, the
//! untrusted discard and the owned child temporary directory's removal.
//!
//! Every path here runs after the caller saw its own writer group close, and
//! every one keeps the slot held when a later step cannot confirm closure.
//!
//! The caller's record lock and Barge hold fence the slot throughout. In order:
//!
//! 1. remove the temporary directory, flush the removable volume, size the slot;
//! 2. return the lease in the ledger, and make that durable;
//! 3. publish the origin and the idle record, and make those durable;
//! 4. drop the fences.
//!
//! The ledger goes first so a crash never leaves an idle record beside a held
//! slot, which nothing would recover. No lock is held across a disk sync:
//! admission covers only the renames of step 3 (oxide#538).

use super::{Gate, Lease, Phase, Record, RetryTicket, State, Store};
use crate::freshness::Built;
use oxide_storage::lease::admission_cost::front;
use oxide_storage::lease::managed::{
    evict_idle_slot, prepare_release, release_prepared, release_restoring, PreparedRelease,
};
use oxide_storage::lease::LeaseError;
use oxide_storage::timing;

use super::control_io::{lease_error, lock_release_admission};

/// What one release call did with the slot.
///
/// `Ok` alone is not enough for a caller's terminal report: a release may be
/// deliberately deferred and leave the lease held.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReleaseDisposition {
    /// The slot was handed back and its record marked idle.
    Released,
    /// The release was deliberately deferred. The lease stays held.
    Deferred,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ReleaseKind {
    Ordinary,
    FinishedChild,
}

/// A finished child can use normal recovery if its exact running record is
/// still present. Read control state only for a pool-lock timeout.
fn can_defer_release(
    held: &Lease,
    error: &LeaseError,
    load_record: impl FnOnce() -> Option<Record>,
) -> bool {
    matches!(error, LeaseError::PoolLockTimeout(_))
        && load_record().is_some_and(|record| {
            record.lease_id.as_deref() == Some(held.lease_id())
                && record.phase == Phase::Running
                && record.process_group.is_some_and(|group| group > 1)
                && record
                    .holder
                    .is_some_and(|holder| holder.pid == std::process::id())
        })
}

impl Store {
    /// Reactivate the original queue place while the lease still counts
    /// against the host limit. Return the slot even if the reactivation fails.
    pub(crate) fn refuse_for_retry(
        &self,
        mut held: Lease,
        retrying: bool,
    ) -> Result<Option<RetryTicket>, String> {
        let retry = held.retry_ticket.take().filter(|_| retrying);
        let ready = retry.as_ref().map_or(Ok(()), |ticket| {
            let _admission = lock_release_admission(
                &self.control,
                &self.pool,
                Some(crate::budget::UNBUDGETED_LOCK_BOUND),
            )?;
            self.set_ticket_blocked(ticket.id, false)
        });
        if held.shared_from.is_some() {
            self.unshare(held)?;
        } else {
            self.discard(held)?;
        }
        ready.map(|()| retry)
    }

    /// Release after every writer in the group has exited, recording the
    /// slot's compile origin (`None`: untrusted from now on).
    #[allow(
        clippy::needless_pass_by_value,
        reason = "Release consumes the lease and drops its holds after settlement"
    )]
    pub fn release(
        &self,
        held: Lease,
        origin: Option<Built>,
    ) -> Result<ReleaseDisposition, String> {
        self.release_with_flush(
            held,
            origin,
            ReleaseKind::Ordinary,
            Self::sample_return_flush,
        )
    }

    /// Release after a finished child and positive writer-group closure.
    /// A pool-lock timeout can leave the exact lease for automatic recovery.
    pub(crate) fn release_finished(
        &self,
        held: Lease,
        origin: Option<Built>,
    ) -> Result<ReleaseDisposition, String> {
        self.release_with_flush(
            held,
            origin,
            ReleaseKind::FinishedChild,
            Self::sample_return_flush,
        )
    }

    /// [`Store::release`] with its removable flush supplied, so a test can
    /// observe the flush while the admission lock is free.
    #[allow(
        clippy::needless_pass_by_value,
        reason = "Release consumes the lease and drops its holds after settlement"
    )]
    pub(super) fn release_with_flush(
        &self,
        mut held: Lease,
        origin: Option<Built>,
        kind: ReleaseKind,
        flush: impl FnOnce(&Self) -> Result<std::time::Duration, LeaseError>,
    ) -> Result<ReleaseDisposition, String> {
        let _cost = front::track();
        let _timing = timing::span(timing::Phase::Release);
        if !oxide_storage::release_trace::phase("temporary directory removal", || {
            Self::discard_scratch(&held)
        }) {
            return Ok(ReleaseDisposition::Deferred);
        }
        // On a removable pool, the read-only release sizing walk is independent
        // of the volume flush while the slot stays exclusively fenced by its
        // record lock and Barge hold. Run them concurrently so sizing overlaps
        // the flush; if the flush fails, discard the size and retire as before.
        let (outcome, size) = if self.backend == super::Backend::ApfsVolume {
            let pool = &self.pool;
            let lease_id = held.lease_id.as_str();
            let root_hold = held.root_hold.as_ref();
            std::thread::scope(|scope| {
                let sizing = scope.spawn(|| prepare_release(pool, lease_id, root_hold));
                let outcome = oxide_storage::release_trace::phase("removable flush", || {
                    self.flush_outside_admission(flush)
                });
                let size =
                    timing::timed(timing::Phase::SlotSizing, || sizing.join().ok().flatten());
                let size = if outcome.as_ref().is_none_or(Result::is_ok) {
                    size
                } else {
                    None
                };
                (outcome, size)
            })
        } else {
            let outcome = oxide_storage::release_trace::phase("removable flush", || {
                self.flush_outside_admission(flush)
            });
            let size = if outcome.as_ref().is_none_or(Result::is_ok) {
                prepare_release(&self.pool, &held.lease_id, held.root_hold.as_ref())
            } else {
                None
            };
            (outcome, size)
        };
        #[cfg(test)]
        super::release_size_tests::after_sizing();
        if outcome.as_ref().is_some_and(Result::is_err) {
            let _control = timing::span(timing::Phase::ReleaseControl);
            if !self.record_flush(Gate::Returning(None), &held.slot_id, held.record, outcome)? {
                return Ok(ReleaseDisposition::Deferred);
            }
            unreachable!("a failed flush always retires the slot");
        }
        if let Err(error) = release_prepared(&self.pool, &held.lease_id, size.as_ref()) {
            let _control = timing::span(timing::Phase::ReleaseControl);
            if outcome.is_some() {
                let _ =
                    self.record_flush(Gate::Returning(None), &held.slot_id, held.record, outcome);
            }
            if kind == ReleaseKind::FinishedChild
                && can_defer_release(&held, &error, || {
                    self.load()
                        .ok()?
                        .records
                        .into_iter()
                        .find(|record| record.id == held.record)
                })
            {
                // Keep the running record and its exact lease/group binding.
                // Dropping the guard lets ordinary recovery verify closure
                // and custody before it settles the record and ledger.
                crate::summary::eprint_warning(&format!(
                    "warning: slot {} release deferred: {error}; a later oxide command will recover it once its writers are confirmed closed",
                    held.slot_id
                ));
                return Ok(ReleaseDisposition::Deferred);
            }
            return Err(lease_error("could not release the slot", &error));
        }
        let record = oxide_storage::release_trace::phase("origin and control write", || {
            self.publish_idle(
                Gate::Returning(None),
                &held,
                outcome.as_ref(),
                origin.as_ref(),
                State::touch,
            )
        })?;
        if let (Some(record), Some(graph)) = (record, held.completed_graph.take()) {
            self.record_graph(&held, &record, graph);
        }
        // Nothing writes to the slot root after the sizing walk: the writer
        // group is closed, and the steps above touch only control files.
        let root_size = size.as_ref().map(PreparedRelease::release_size);
        drop(size);
        held.close(root_size);
        Ok(ReleaseDisposition::Released)
    }

    /// Mark a returned slot's record idle, with the origin its use mark now
    /// trusts. The caller's lease keeps the slot fenced until both are durable.
    /// Any mix of old and new files a crash leaves is safe: an origin whose
    /// mark does not match the record is never trusted.
    fn publish_idle(
        &self,
        gate: Gate,
        held: &Lease,
        outcome: Option<&Result<std::time::Duration, LeaseError>>,
        origin: Option<&Built>,
        change: impl Fn(&mut State, usize) -> Result<(), String>,
    ) -> Result<Option<Record>, String> {
        let _control = timing::span(timing::Phase::ReleaseControl);
        let (record, _) = self.publish_update(
            gate,
            |state| {
                if let Some(outcome) = outcome {
                    // A failed flush never reaches here, so there is no notice.
                    let _ = self.record_return_flush(state, &held.slot_id, held.record, outcome);
                }
                let Some(index) = state
                    .records
                    .iter()
                    .position(|record| record.id == held.record)
                else {
                    return Ok((None, None));
                };
                state.settle_idle(index);
                change(state, index)?;
                let record = state.records[index].clone();
                let staged = self.stage_origin(record.id, record.last_used, origin)?;
                Ok((Some(record), Some(staged)))
            },
            |(_, staged)| match staged.take() {
                Some(staged) => self.publish_origin(held.record, staged),
                None => Ok(None),
            },
        )?;
        Ok(record)
    }

    /// The gate refused a slot taken from another checkout before Cargo ran:
    /// release it and give it back, origin unchanged.
    pub fn unshare(&self, held: Lease) -> Result<(), String> {
        let _cost = front::track();
        let _timing = timing::span(timing::Phase::Release);
        if !Self::discard_scratch(&held) {
            return Ok(());
        }
        let outcome = self.flush_outside_admission(Self::sample_return_flush);
        let size = if outcome.as_ref().is_none_or(Result::is_ok) {
            prepare_release(&self.pool, &held.lease_id, held.root_hold.as_ref())
        } else {
            None
        };
        let gate = Gate::Returning(Some(crate::budget::UNBUDGETED_LOCK_BOUND));
        if outcome.as_ref().is_some_and(Result::is_err) {
            let _control = timing::span(timing::Phase::ReleaseControl);
            if !self.record_flush(gate, &held.slot_id, held.record, outcome)? {
                return Ok(());
            }
            unreachable!("a failed flush always retires the slot");
        }
        release_restoring(
            &self.pool,
            &held.lease_id,
            size.as_ref(),
            held.previous_workspace.as_deref(),
        )
        .map_err(|error| lease_error("could not release the slot", &error))?;
        self.publish_idle(
            gate,
            &held,
            outcome.as_ref(),
            held.prior.unchanged().as_ref(),
            |state, index| {
                state.records[index].checkout.clone_from(&held.shared_from);
                Ok(())
            },
        )?;
        // The refused command never started Cargo, so the walk is still exact.
        let root_size = size.as_ref().map(PreparedRelease::release_size);
        drop(size);
        held.close(root_size);
        Ok(())
    }

    /// Remove the command's owned child temporary directory (oxide#136)
    /// before the slot can go idle. The caller has already seen its own
    /// process group empty; a failure is reported and never fails an
    /// otherwise successful command, and the slot's own accounting and
    /// deletion are unchanged, so a kept leftover is never counted twice.
    /// `false` means the owned directory could not be removed (another
    /// incarnation's, a foreign entry, an unreadable tree): the slot is not
    /// marked idle then, exactly as for an unconfirmed group closure, and a
    /// later command recovers it once its closure and ownership rules pass.
    pub(super) fn discard_scratch(held: &Lease) -> bool {
        let Some(scratch) = held.scratch.as_ref() else {
            return true;
        };
        match crate::child_temp::discard(scratch) {
            Ok(()) => true,
            Err(reason) => {
                crate::summary::eprint_warning(&format!(
                    "{reason}; slot {} stays held, and a later oxide command recovers it once its closure and ownership rules pass",
                    held.slot_id
                ));
                false
            }
        }
    }

    /// The gate cannot vouch for this checkout's own slot (no trusted record,
    /// or its history cannot be read): release it before Cargo and evict it
    /// whole, so the command builds cold instead of reusing it unchecked.
    pub fn discard(&self, mut held: Lease) -> Result<(), String> {
        let _cost = front::track();
        let _timing = timing::span(timing::Phase::Release);
        // This slot was never measured, so the plain drop lets Barge walk the
        // root rather than clear its known size. Do that outside admission
        // while the lease's record lock still fences recovery. A descriptor
        // inherited by a child still prevents Barge from evicting the root.
        drop(held.root_hold.take());
        // Even an evicted removable slot is flushed first: a failed flush
        // retires it held instead of releasing and deleting it.
        let outcome = self.flush_outside_admission(Self::sample_return_flush);
        let gate = Gate::Returning(Some(crate::budget::UNBUDGETED_LOCK_BOUND));
        if outcome.as_ref().is_some_and(Result::is_err) {
            let _control = timing::span(timing::Phase::ReleaseControl);
            if !self.record_flush(gate, &held.slot_id, held.record, outcome)? {
                return Ok(());
            }
            unreachable!("a failed flush always retires the slot");
        }
        release_prepared(&self.pool, &held.lease_id, None)
            .map_err(|error| lease_error("could not release the slot", &error))?;
        evict_idle_slot(&self.pool, &held.slot_id)
            .map_err(|error| lease_error("cannot evict an untrusted slot", &error))?;
        self.remove_unit_records(&held.slot_id);
        let _control = timing::span(timing::Phase::ReleaseControl);
        self.publish_update(
            gate,
            |state| {
                if let Some(outcome) = &outcome {
                    let _ = self.record_return_flush(state, &held.slot_id, held.record, outcome);
                }
                state.records.retain(|record| record.id != held.record);
                Ok(())
            },
            |()| Ok(None),
        )?;
        self.remove_record_files(held.record);
        Ok(())
    }
}
