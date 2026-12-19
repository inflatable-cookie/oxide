//! Settling what a dead or removable command left behind.
//!
//! The own-command recovery rule ([`settle`]) and the boot-session closure
//! facts live here, with the removable-volume flush, quarantine and lost-slot
//! deletion they feed. Nothing here deletes a slot whose writers are not
//! positively closed.

use super::control_io::{idle_slot_evicted_message, lease_error, probe_lock, Probe};
use super::{Backend, Flush, Lease, Lost, Phase, Record, Recovery, State, Store};
use crate::process;
use oxide_storage::lease::managed::{
    describe_volume, evict_held_slot, evict_idle_slot, flush_volume, hold_for_recovery,
    prepare_release, recover, release_prepared, snapshot,
};
use oxide_storage::lease::{LeaseError, LedgerSlot, SlotOccupancy};
use oxide_storage::volume::Binding;
use std::path::Path;

/// What a command may do with a non-idle record whose lock it could take,
/// so no Oxide process holds it.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum Settle {
    /// Its slot is not held: settle the record without releasing a lease.
    Reset,
    /// Recover its held lease: Cargo never started, or its recorded process
    /// group is empty.
    Recover,
    /// Keep the slot held: Cargo may still run, or the held lease is not the
    /// one this record took.
    Keep,
}

/// How a held lease left by a dead command can return to the pool.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Return {
    /// Cargo never started: the next command recovers it.
    NeverStarted,
    /// The next command recovers it once this process group is empty.
    GroupEmpty(i32),
    /// Cargo's group was never recorded: only an explicit recover.
    GroupUnrecorded,
    /// The held lease is not provably the record's own (for example a record
    /// from an earlier build without a holder): only an explicit recover.
    NotOwn,
}

/// The held lease must be the record's own: its lease ID, or before that was
/// saved, its unique lease holder string.
pub(super) fn return_path(record: &Record, slot: &LedgerSlot) -> Return {
    let own = match (&record.lease_id, &record.holder) {
        (Some(lease_id), _) => slot.lease_id.as_ref() == Some(lease_id),
        (None, Some(holder)) => slot.holder.as_ref() == Some(&holder.lease_holder),
        (None, None) => false,
    };
    match (own, record.phase, record.process_group) {
        (false, _, _) => Return::NotOwn,
        (true, Phase::Acquiring, _) => Return::NeverStarted,
        (true, Phase::Running, Some(group)) => Return::GroupEmpty(group),
        (true, Phase::Running | Phase::Spawning | Phase::Idle | Phase::Retired, _) => {
            Return::GroupUnrecorded
        }
    }
}

/// Why the writers of a record retired by a lost volume cannot be taken as
/// positively closed, from this process's view; `None` when they can. The
/// holder waited for its own group to be empty before releasing; a record of
/// another process, an exec tool (which may start processes outside its
/// group) or a rustc wrapper Cargo was allowed to run (a server may outlive
/// the group) is not closed. A record whose Cargo never started has no
/// writer.
pub(super) fn unclosed_writers(record: &Record) -> Option<String> {
    if record.phase == Phase::Acquiring {
        return None;
    }
    let holder = record.holder.as_ref()?;
    if holder.pid != std::process::id() {
        return Some(format!("its writers belong to oxide pid {}", holder.pid));
    }
    if let Some(command) = &holder.command {
        return Some(format!(
            "{command} may have started processes outside its group"
        ));
    }
    if !crate::wrapper::Policy::from_env().bypasses() {
        return Some("an inherited rustc wrapper was allowed and may outlive the build".to_owned());
    }
    let workspace_wrapper = [
        "RUSTC_WORKSPACE_WRAPPER",
        "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
    ]
    .iter()
    .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()));
    workspace_wrapper
        .then(|| "a workspace rustc wrapper was set and may outlive the build".to_owned())
}

/// The safety margin a recorded holder start must precede the boot session
/// by. A restart ends every process, but the boot instant and a holder start
/// are wall-clock milliseconds from the same host, and macOS sets the wall
/// clock from the RTC or network during early boot. The kernel's boot time
/// (`kern.boottime`) then moves with later clock adjustments, so a holder
/// from the current session never falls behind it; 60 s absorbs the
/// early-boot clock set and millisecond truncation while leaving any start
/// within the last minute before boot unknown.
pub(super) const BOOT_MARGIN_MS: u64 = 60_000;

/// The boot session's start for a closure decision, or `None` when unknown.
/// Unknown is the safe answer: it never closes a slot.
pub(super) fn boot_session() -> Option<u64> {
    process::boot_ms()
}

/// Whether the record's holder started before the current boot session, so a
/// restart ended every process that could still write through its slot. An
/// unknown boot time, a missing or zero start and a start inside the safety
/// margin are not closure; elapsed time, PID absence and device
/// disappearance never are either.
pub(super) fn started_before_boot(record: &Record, boot_ms: Option<u64>) -> bool {
    let Some(boot) = boot_ms else {
        return false;
    };
    let Some(holder) = record
        .holder
        .as_ref()
        .filter(|holder| holder.started_ms > 0)
    else {
        return false;
    };
    holder
        .started_ms
        .checked_add(BOOT_MARGIN_MS)
        .is_some_and(|started| started < boot)
}

/// Whether a lost record's writers are positively closed: the holding command
/// saw its own group empty, or the current boot session began after its
/// holder started. [`unclosed_writers`] records the first reason at loss;
/// this is the one later fact that can close it.
pub(super) fn lost_writers_closed(record: &Record, boot_ms: Option<u64>) -> bool {
    match record.lost.as_ref() {
        Some(lost) if lost.unclosed.is_none() => true,
        Some(_) => started_before_boot(record, boot_ms),
        None => false,
    }
}

/// Whether a quarantined lost record is closed by the boot session alone: its
/// recorded reason still stands, but a restart ended its writers.
pub(super) fn closed_by_boot(record: &Record, boot_ms: Option<u64>) -> bool {
    record
        .lost
        .as_ref()
        .is_some_and(|lost| lost.unclosed.is_some())
        && started_before_boot(record, boot_ms)
}

/// The own-command recovery rule. `held` is the held slot on the record's
/// private project, if any. `group_empty` is `killpg(pgid, 0)` reporting
/// `ESRCH`; a surviving member or a reused group keeps the slot held.
pub(super) fn settle(
    record: &Record,
    held: Option<&LedgerSlot>,
    group_empty: impl Fn(i32) -> bool,
) -> Settle {
    let Some(slot) = held else {
        return Settle::Reset;
    };
    match return_path(record, slot) {
        Return::NeverStarted => Settle::Recover,
        Return::GroupEmpty(group) if group_empty(group) => Settle::Recover,
        Return::GroupEmpty(_) | Return::GroupUnrecorded | Return::NotOwn => Settle::Keep,
    }
}

fn recovery_index(state: &State, expected: &Record) -> Result<usize, String> {
    state
        .records
        .iter()
        .position(|record| record == expected)
        .ok_or_else(|| format!("Oxide record {} changed during recovery", expected.id))
}

fn recovery_event(record: &Record, slot: &LedgerSlot) -> Result<Recovery, String> {
    let holder = record
        .holder
        .as_ref()
        .ok_or("a recovered record has no holder")?;
    Ok(Recovery {
        slot_id: slot.slot_id.clone(),
        lease_id: slot.lease_id.clone().ok_or("held slot has no lease ID")?,
        checkout: record.checkout.clone(),
        holder_pid: holder.pid,
        holder_started_ms: holder.started_ms,
        process_group: record.process_group,
        recovered_ms: process::now_ms(),
        recovered_by: std::process::id(),
    })
}

fn recovery_flush_slot<'a>(record: &'a Record, slot: Option<&'a LedgerSlot>) -> Option<&'a str> {
    // A claim can die before it has a slot. With neither a row nor a
    // recovery event, there is no slot to return.
    slot.map(|slot| slot.slot_id.as_str()).or_else(|| {
        record
            .pending_recovery
            .as_ref()
            .map(|event| event.slot_id.as_str())
    })
}

impl Store {
    fn recovery_action(&self, record: &Record, slot: Option<&LedgerSlot>) -> Settle {
        let held = slot.filter(|slot| slot.state == SlotOccupancy::Held);
        // An older pool open could have marked the slot idle before the
        // recorded group closed. Keep that affinity fenced in this case.
        if self.backend == Backend::ApfsVolume
            && slot.is_some()
            && held.is_none()
            && record
                .process_group
                .is_some_and(|group| !process::group_empty(group))
        {
            return Settle::Keep;
        }
        settle(record, held, process::group_empty)
    }

    fn recovery_slots(&self) -> Result<Vec<LedgerSlot>, String> {
        if self.backend == Backend::ApfsVolume {
            // Read the durable rows even if the removable volume has gone.
            // The backing and root are verified before any transition.
            snapshot(&self.pool)
                .map(|snapshot| snapshot.slots)
                .map_err(|error| lease_error("cannot read the recovery ledger", &error))
        } else {
            self.ledger().map(|view| view.slots)
        }
    }

    /// The removable-volume flush a slot takes before it can go idle, run
    /// without admission. The caller holds the slot's record lock, which keeps
    /// the slot fenced and its writers closed. `None` means the backend needs
    /// no flush. The outcome goes to [`Store::record_flush`] under admission,
    /// so a flush that fails or never returns cannot hold admission hostage.
    pub(super) fn flush_outside_admission(
        &self,
        flush: impl FnOnce(&Self) -> Result<std::time::Duration, LeaseError>,
    ) -> Option<Result<std::time::Duration, LeaseError>> {
        (self.backend == Backend::ApfsVolume).then(|| flush(self))
    }

    /// The production return flush, timed for the admission-cost accounting.
    pub(super) fn sample_return_flush(&self) -> Result<std::time::Duration, LeaseError> {
        use oxide_storage::lease::admission_cost::front;

        let _timing = oxide_storage::timing::span(oxide_storage::timing::Phase::Flush);
        let _flush = front::span(front::Phase::Flush);
        flush_volume(&self.pool)
    }

    /// Record a flush outcome from [`Store::flush_outside_admission`]. The
    /// caller holds admission. `None` (no flush needed) records nothing and is
    /// `Ok(true)`. `Ok(false)` means the slot was retired and the caller must
    /// not release it. A failed or unknown flush retires the slot:
    /// the record becomes [`Phase::Retired`], the lease stays held, and the
    /// retirement records [`Lost`] when the volume itself is gone, so the slot
    /// is deleted or quarantined once the volume returns. This is a
    /// durability step after writer closure, not a closure proof.
    pub(super) fn record_flush(
        &self,
        slot_id: &str,
        record: u64,
        outcome: Option<Result<std::time::Duration, LeaseError>>,
    ) -> Result<bool, String> {
        let Some(outcome) = outcome else {
            return Ok(true);
        };
        let mut state = self.load()?;
        let flushed = self.record_return_flush(&mut state, slot_id, record, &outcome);
        self.save(&state)?;
        Ok(flushed)
    }

    pub(super) fn record_return_flush(
        &self,
        state: &mut State,
        slot_id: &str,
        record: u64,
        outcome: &Result<std::time::Duration, LeaseError>,
    ) -> bool {
        let flushed = match outcome {
            Ok(elapsed) => {
                state.log_flush(Flush {
                    slot_id: slot_id.to_owned(),
                    at_ms: process::now_ms(),
                    micros: Some(u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX)),
                    error: None,
                    lost: false,
                });
                true
            }
            Err(error) => {
                let lost = !self.volume_present();
                state.log_flush(Flush {
                    slot_id: slot_id.to_owned(),
                    at_ms: process::now_ms(),
                    micros: None,
                    error: Some(error.to_string()),
                    lost,
                });
                if let Some(entry) = state.records.iter_mut().find(|entry| entry.id == record) {
                    if lost {
                        let unclosed = unclosed_writers(entry);
                        let found = Lost {
                            slot_id: slot_id.to_owned(),
                            at_ms: process::now_ms(),
                            unclosed,
                        };
                        crate::summary::eprint_warning(&format!(
                            "removable volume gone; slot {slot_id} is {}",
                            found.describe(false)
                        ));
                        entry.retired = Some(found.describe(false));
                        entry.lost = Some(found);
                    } else {
                        crate::summary::eprint_error(&format!(
                            "removable volume flush failed for slot {slot_id} ({error}); the slot is retired and stays held, never reused"
                        ));
                        entry.process_group = None;
                        entry.retired = Some(format!("flush before release failed: {error}"));
                    }
                    entry.phase = Phase::Retired;
                }
                false
            }
        };
        flushed
    }

    /// The removal stop could not confirm the group closed: quarantine the
    /// slot as lost, held and never reused or deleted.
    pub fn quarantine_lost(&self, held: &Lease, why: &str) -> Result<(), String> {
        let _admission = self.admission()?;
        let mut state = self.load()?;
        if let Some(entry) = state
            .records
            .iter_mut()
            .find(|entry| entry.id == held.record)
        {
            let found = Lost {
                slot_id: held.slot_id.clone(),
                at_ms: process::now_ms(),
                unclosed: Some(why.to_owned()),
            };
            crate::summary::eprint_warning(&format!(
                "removable volume gone; slot {} is {}",
                held.slot_id,
                found.describe(false)
            ));
            entry.phase = Phase::Retired;
            entry.retired = Some(found.describe(false));
            entry.lost = Some(found);
        }
        self.save(&state)
    }

    /// Whether the recorded removable volume still opens at its mount root.
    pub(super) fn volume_present(&self) -> bool {
        describe_volume(&self.pool).is_ok_and(|volume| {
            Binding::open(&volume.mount_point, Some(&volume.volume_uuid)).is_ok()
        })
    }

    /// Delete a slot lost with the volume only after writer closure and while
    /// holding its record lock. A later boot closes even quarantined writers.
    fn discard_lost_owned(
        &self,
        record: &Record,
        slots: &[LedgerSlot],
        boot: Option<u64>,
    ) -> Result<bool, String> {
        // A group recorded in an earlier boot session cannot still be
        // this slot's writer: the number may belong to an unrelated
        // process now, so only a group of the current session is checked.
        let boot_closed = closed_by_boot(record, boot);
        if !boot_closed
            && record
                .process_group
                .is_some_and(|group| !process::group_empty(group))
        {
            return Ok(false);
        }
        let project = self.affinity_dir(record.id);
        let reported = if boot_closed {
            let elapsed = boot
                .zip(record.holder.as_ref())
                .map_or(0, |(boot, holder)| {
                    boot.saturating_sub(holder.started_ms) / 1_000
                });
            format!(
                "lost before this boot (holder started {elapsed} s before boot; a restart ends every process)"
            )
        } else {
            record.process_group.map_or_else(
                || "held when the removable volume was lost (Cargo never started)".to_owned(),
                |group| {
                    format!("held when the removable volume was lost (Cargo group {group} empty)")
                },
            )
        };
        if let Some(slot) = slots.iter().find(|slot| slot.project == project) {
            if record
                .lost
                .as_ref()
                .is_none_or(|lost| lost.slot_id != slot.slot_id)
            {
                return Err("the lost record no longer names its ledger slot".to_owned());
            }
            if slot.state == SlotOccupancy::Held {
                let lease_id = slot
                    .lease_id
                    .as_deref()
                    .ok_or("held slot has no lease ID")?;
                evict_held_slot(&self.pool, &slot.slot_id, lease_id)
                    .map_err(|error| format!("cannot delete a lost slot: {error}"))?;
                crate::summary::eprint_note(&format!(
                    "evicted held slot {}; {reported}",
                    slot.slot_id
                ));
            } else {
                evict_idle_slot(&self.pool, &slot.slot_id)
                    .map_err(|error| lease_error("cannot delete a lost slot", &error))?;
                crate::summary::eprint_note(&idle_slot_evicted_message(&slot.slot_id, &reported));
            }
        }
        Ok(true)
    }

    /// Check recovery candidates before competing for slot admission. The
    /// exclusive record lock is held from the identity check through the
    /// journal, flush, ledger transition and final control publication.
    pub(super) fn recover_for_slot(
        &self,
        state: &State,
        stamp: Option<&super::control_io::FileStamp>,
    ) -> Result<bool, String> {
        self.recover_for_slot_with(state, stamp, Self::sample_return_flush)
    }

    /// [`Store::recover_for_slot`] with its removable flush supplied, so a test
    /// can observe the flush while admission is free. Each settled record gets
    /// one flush; the flush runs outside admission.
    pub(super) fn recover_for_slot_with(
        &self,
        state: &State,
        stamp: Option<&super::control_io::FileStamp>,
        flush: impl Fn(&Self) -> Result<std::time::Duration, LeaseError>,
    ) -> Result<bool, String> {
        use super::control_io::file_still_current;
        use oxide_storage::lease::admission_cost::front;

        let _recovery = front::span(front::Phase::Recovery);
        front::count(|sample| sample.control_records += state.records.len());
        let boot = (self.backend == Backend::ApfsVolume)
            .then(boot_session)
            .flatten();
        let mut changed = false;
        for record in &state.records {
            let lost = self.backend == Backend::ApfsVolume
                && record.phase == Phase::Retired
                && lost_writers_closed(record, boot);
            if !record.active() && !lost {
                continue;
            }
            let Probe::Free(_owner) = probe_lock(&self.lock_path(record.id), true)? else {
                continue;
            };
            if !changed && !file_still_current(stamp, &self.control.join("state.json"))? {
                return Ok(true);
            }
            // After a publication, other records from the original census
            // are just hints. Their current identity must match under custody.
            if changed && !self.load()?.records.iter().any(|current| current == record) {
                continue;
            }
            // The record could have become unlocked after an earlier
            // ledger read. Inspect its lease only after taking custody.
            let slots = self.recovery_slots()?;
            if lost {
                if self.discard_lost_owned(record, &slots, boot)? {
                    let mut detached = record.clone();
                    detached.checkout = None;
                    self.update_slot_state(|state| {
                        // A concurrent clean may detach a retired affinity.
                        let index = state
                            .records
                            .iter()
                            .position(|current| current == record || current == &detached)
                            .ok_or("the lost Oxide record changed during recovery")?;
                        state.records.remove(index);
                        Ok(())
                    })?;
                    self.remove_record_files(record.id);
                    changed = true;
                }
                continue;
            }
            let project = self.affinity_dir(record.id);
            let slot = slots.iter().find(|slot| slot.project == project);
            let recovery = match self.recovery_action(record, slot) {
                Settle::Keep => continue,
                Settle::Recover => Some(recovery_event(
                    record,
                    slot.ok_or("a recovered record has no held slot")?,
                )?),
                Settle::Reset => None,
            };
            let (_root_hold, hold_error) = match slot {
                Some(slot) if self.backend == Backend::ApfsVolume => {
                    match hold_for_recovery(&self.pool, slot) {
                        Ok(hold) => (hold, None),
                        Err(LeaseError::Busy) => continue,
                        Err(error) => (None, Some(error)),
                    }
                }
                _ => (None, None),
            };
            let mut journaled = None;
            if let Some(recovery) = &recovery {
                self.update_slot_state(|state| {
                    let index = recovery_index(state, record)?;
                    state.records[index].pending_recovery = Some(recovery.clone());
                    Ok(())
                })?;
                let mut entry = record.clone();
                entry.pending_recovery = Some(recovery.clone());
                journaled = Some(entry);
            }
            let current = journaled.as_ref().unwrap_or(record);
            if let Some(slot_id) =
                recovery_flush_slot(current, slot).filter(|_| self.backend == Backend::ApfsVolume)
            {
                // The active record fences even an already-idle row. Keep
                // its lock across the flush and take admission for the receipt.
                let outcome = hold_error.map_or_else(|| flush(self), Err);
                if !self.flush_recovery(current, slot_id, &outcome)? {
                    changed = true;
                    continue;
                }
            }
            if let Some(recovery) = &recovery {
                recover(&self.pool, &recovery.lease_id)
                    .map_err(|error| lease_error("cannot recover a settled slot", &error))?;
                crate::summary::eprint_note(&format!(
                    "recovered slot {} after oxide pid {} died ({})",
                    recovery.slot_id,
                    recovery.holder_pid,
                    recovery.process_group.map_or_else(
                        || "Cargo never started".to_owned(),
                        |group| format!("Cargo group {group} empty")
                    ),
                ));
            }
            self.settle_recovered(current, current.pending_recovery.as_ref())?;
            changed = true;
        }
        Ok(changed)
    }

    fn flush_recovery(
        &self,
        record: &Record,
        slot_id: &str,
        outcome: &Result<std::time::Duration, LeaseError>,
    ) -> Result<bool, String> {
        self.update_slot_state(|state| {
            recovery_index(state, record)?;
            Ok(self.record_return_flush(state, slot_id, record.id, outcome))
        })
    }

    fn settle_recovered(&self, record: &Record, recovery: Option<&Recovery>) -> Result<(), String> {
        self.update_slot_state(|state| {
            let index = recovery_index(state, record)?;
            if let Some(recovery) = recovery {
                state.log_recovery(recovery.clone());
            }
            state.settle_idle(index);
            Ok(())
        })?;
        Ok(())
    }

    /// Own-command crash recovery: a non-idle record whose lock is free has
    /// no live Oxide owner. [`settle`] decides whether its held lease can be
    /// recovered; each recovery is logged for `oxide status`. Returns
    /// whether any record was settled without a subsequent save.
    pub(super) fn recover_settled_or_defer(
        &self,
        state: &mut State,
        checkout: &Path,
    ) -> Result<(bool, bool), String> {
        let deferred = std::cell::Cell::new(false);
        // A busy removable root can still have an inherited Barge hold.
        // Only this checkout's deferred recoveries need to delay its clean.
        let scope = (self.backend == Backend::ApfsVolume).then_some(checkout);
        let changed = self.recover_settled_with(state, scope, |_store, _slot, _record| {
            if self.backend != Backend::ApfsVolume {
                return Ok(true);
            }
            // The flush runs outside admission, in `recover_for_slot`. This
            // sweep leaves the record journaled and skips it (`false`).
            deferred.set(true);
            Ok(false)
        })?;
        Ok((changed, deferred.get()))
    }

    /// [`Store::recover_settled_or_defer`] with the settlement decision supplied, so a
    /// test can make the flush reload a state that moved or dropped records.
    /// Candidates are named by record ID, never by position: the flush reloads
    /// `state`, so any index taken before it can be stale.
    pub(super) fn recover_settled_with(
        &self,
        state: &mut State,
        checkout: Option<&Path>,
        flush: impl Fn(&Store, &str, u64) -> Result<bool, String>,
    ) -> Result<bool, String> {
        let mut needs_save = false;
        let mut view: Option<Vec<LedgerSlot>> = None;
        let candidates: Vec<u64> = state
            .records
            .iter()
            .filter(|record| {
                record.active()
                    && checkout.is_none_or(|checkout| record.checkout.as_deref() == Some(checkout))
            })
            .map(|record| record.id)
            .collect();
        for id in candidates {
            let Some(index) = state.records.iter().position(|entry| entry.id == id) else {
                continue;
            };
            let record = &state.records[index];
            if !record.active() {
                continue;
            }
            let Probe::Free(_owner) = probe_lock(&self.lock_path(record.id), true)? else {
                continue;
            };
            if view.is_none() {
                view = Some(self.recovery_slots()?);
            }
            let project = self.affinity_dir(record.id);
            let slots = view.as_deref().unwrap_or_default();
            let held = slots
                .iter()
                .find(|slot| slot.project == project && slot.state == SlotOccupancy::Held);
            let slot = held.or_else(|| {
                (self.backend == Backend::ApfsVolume)
                    .then(|| slots.iter().find(|slot| slot.project == project))
                    .flatten()
            });
            match self.recovery_action(record, slot) {
                Settle::Keep => continue,
                Settle::Reset => {
                    if self.backend == Backend::ApfsVolume {
                        if let Some(slot_id) = recovery_flush_slot(record, slot) {
                            flush(self, slot_id, id)?;
                            continue;
                        }
                    }
                    // A crash after the ledger recovery but before the log
                    // update left the event pending; the slot is no longer
                    // held, so the recovery took effect.
                    if let Some(recovery) = state.records[index].pending_recovery.take() {
                        state.log_recovery(recovery);
                    }
                }
                Settle::Recover => {
                    let slot = held.ok_or("a recovered record has no held slot")?;
                    let recovery = recovery_event(record, slot)?;
                    // Write ahead: callers hold the admission lock, and the
                    // event is durable before the ledger changes.
                    state.records[index].pending_recovery = Some(recovery.clone());
                    self.save(state)?;
                    needs_save = false;
                    let flushed = flush(self, &recovery.slot_id, id)?;
                    // The flush saved its receipt (and any retirement);
                    // continue from that state so it is not overwritten.
                    *state = self.load()?;
                    // The reload is authoritative: it may have moved or dropped
                    // records (a failed flush retires one), so no index taken
                    // before it is trusted. This record is re-located by ID for
                    // both the flushed and the unflushed path (oxide#337, oxide#356).
                    if !flushed {
                        continue;
                    }
                    let Some(index) = state.records.iter().position(|entry| entry.id == id) else {
                        continue;
                    };
                    recover(&self.pool, &recovery.lease_id)
                        .map_err(|error| lease_error("cannot recover a settled slot", &error))?;
                    crate::summary::eprint_note(&format!(
                        "recovered slot {} after oxide pid {} died ({})",
                        recovery.slot_id,
                        recovery.holder_pid,
                        match recovery.process_group {
                            Some(group) => format!("Cargo group {group} empty"),
                            None => "Cargo never started".to_owned(),
                        }
                    ));
                    state.log_recovery(recovery);
                    state.settle_idle(index);
                    self.save(state)?;
                    view = None;
                    continue;
                }
            }
            state.settle_idle(index);
            needs_save = true;
        }
        Ok(needs_save)
    }

    /// Explicit release of an interrupted slot that automatic recovery keeps
    /// held: Cargo's group was never recorded, or the lease is not provably
    /// the record's. It replaces the retired standalone CLI's `recover`.
    /// The caller asserts nothing still writes in the slot; Oxide still
    /// refuses while any live command holds the record or the slot is
    /// retired, and logs the release like an automatic recovery.
    pub fn recover_interrupted(&self, slot_id: &str) -> Result<(), String> {
        self.recover_interrupted_with(slot_id, Self::sample_return_flush)
    }

    /// [`Store::recover_interrupted`] with its removable flush supplied, so a
    /// test can observe the flush while admission is free. The write-ahead
    /// event and the final settlement run under admission; the flush runs
    /// between them, outside admission, while the record lock still fences the
    /// slot.
    pub(super) fn recover_interrupted_with(
        &self,
        slot_id: &str,
        flush: impl FnOnce(&Self) -> Result<std::time::Duration, LeaseError>,
    ) -> Result<(), String> {
        let admission = self.admission()?;
        let mut state = self.load()?;
        let slots = self.recovery_slots()?;
        let slot = slots
            .iter()
            .find(|slot| slot.slot_id == slot_id && slot.state == SlotOccupancy::Held)
            .ok_or_else(|| format!("slot {slot_id} is not held in {}", self.pool.display()))?;
        let lease_id = slot
            .lease_id
            .clone()
            .ok_or("the held slot has no lease ID")?;
        let index = state
            .records
            .iter()
            .position(|record| record.active() && self.affinity_dir(record.id) == slot.project)
            .ok_or_else(|| format!("slot {slot_id} has no interrupted oxide command record"))?;
        let record = &state.records[index];
        if record.retired.is_some() {
            return Err(format!(
                "slot {slot_id} is retired after a failed flush and stays held"
            ));
        }
        let Probe::Free(_owner) = probe_lock(&self.lock_path(record.id), true)? else {
            return Err(format!("a live oxide command holds slot {slot_id}"));
        };
        if matches!(
            return_path(record, slot),
            Return::NeverStarted | Return::GroupEmpty(_)
        ) {
            return Err(format!(
                "slot {slot_id} is recovered automatically by the next command once its Cargo group is empty"
            ));
        }
        let recovery = Recovery {
            slot_id: slot.slot_id.clone(),
            lease_id,
            checkout: record.checkout.clone(),
            holder_pid: record.holder.as_ref().map_or(0, |holder| holder.pid),
            holder_started_ms: record.holder.as_ref().map_or(0, |holder| holder.started_ms),
            process_group: record.process_group,
            recovered_ms: process::now_ms(),
            recovered_by: std::process::id(),
        };
        state.records[index].pending_recovery = Some(recovery.clone());
        self.save(&state)?;
        let record_id = state.records[index].id;
        // The record lock (`_owner`) fences the slot across the flush.
        drop(admission);
        let root_hold = if self.backend == Backend::ApfsVolume {
            hold_for_recovery(&self.pool, slot)
        } else {
            Ok(None)
        };
        let (root_hold, outcome) = match root_hold {
            Ok(hold) => (hold, self.flush_outside_admission(flush)),
            Err(LeaseError::Busy) => return Err(format!("slot {slot_id}'s Barge root is busy")),
            Err(error) => (None, Some(Err(error))),
        };
        // Closure here is the caller's claim, not an observation, so this sample
        // is never handed to Barge as exact: the root hold drops plainly.
        let size = if outcome.as_ref().is_none_or(Result::is_ok) {
            prepare_release(&self.pool, &recovery.lease_id, root_hold.as_ref())
        } else {
            None
        };
        let _admission = self.admission()?;
        if outcome.as_ref().is_some_and(Result::is_err)
            && !self.record_flush(&recovery.slot_id, record_id, outcome.clone())?
        {
            return Err(format!(
                "slot {slot_id} stays held: the removable volume flush failed"
            ));
        }
        release_prepared(&self.pool, &recovery.lease_id, size.as_ref())
            .map_err(|error| lease_error("cannot recover the slot", &error))?;
        let _control_timing =
            oxide_storage::timing::span(oxide_storage::timing::Phase::ReleaseControl);
        let mut state = self.load()?;
        if let Some(outcome) = outcome {
            let _ = self.record_return_flush(&mut state, &recovery.slot_id, record_id, &outcome);
        }
        // The pre-flush index is not an identity across the reload (the flush
        // and its receipt write may have moved or dropped records), so
        // re-locate this record by ID (oxide#337).
        let index = state
            .records
            .iter()
            .position(|record| record.id == record_id)
            .ok_or_else(|| format!("slot {slot_id}'s record vanished while it was recovered"))?;
        state.records[index].pending_recovery = None;
        state.log_recovery(recovery);
        state.settle_idle(index);
        self.save(&state)
    }
}
