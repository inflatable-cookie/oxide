//! `oxide clean --slots`: retire this checkout's idle slots that no other
//! checkout has used.
//!
//! The ledger records two facts about a slot's users: its affinity checkout
//! (`Record::checkout`, cleared by `oxide clean`) and the compile origin its
//! last command left (`origins/<record>.json`, trusted only while no command
//! ran since). A slot retires only when it has a trusted origin and every
//! recorded user is this checkout. Anything the ledger cannot vouch for is
//! kept, with its reason. A slot that no Oxide record ties to this checkout is
//! another checkout's or no one's, so it is not reported at all.
//!
//! Each pool is decided on its own ledger and control state. The caller runs
//! this over the internal pool and, when one is registered, the removable pool;
//! removable slot numbers are the removable pool's own, so the report names them.
//!
//! Retirement is the library's idle eviction: the ledger row is dropped under
//! the pool lock, Barge refuses a held or pinned root, and the trash settles
//! afterwards. This module adds no deletion of its own.
//!
//! Limit: a slot keeps one affinity and one origin. A checkout that borrowed
//! the slot and was then superseded by a later compile leaves no record, so
//! this rule cannot see that earlier use.

use super::control_io::{lease_error, open_admission_file, probe_lock, try_admission, Probe};
use super::{Phase, Record, State, Store};
use crate::freshness::Built;
use oxide_storage::lease::managed::{evict_idle_slot, settle_pending_evictions};
use oxide_storage::lease::{LeaseError, LedgerSlot, SlotOccupancy};
use std::path::Path;

/// A slot the command retired (or would retire, under `--dry-run`).
#[derive(Debug, Eq, PartialEq)]
pub struct Retired {
    pub slot_id: String,
    /// The recorded logical bytes, when the slot has an observation.
    pub bytes: Option<u64>,
    /// Numbered by the removable pool rather than the internal one.
    pub removable: bool,
}

/// A slot the command kept, with the reason.
#[derive(Debug, Eq, PartialEq)]
pub struct Kept {
    pub slot_id: String,
    pub reason: String,
    /// Numbered by the removable pool rather than the internal one.
    pub removable: bool,
}

/// How one pool takes part in a `--slots` run.
#[derive(Clone, Copy, Debug)]
pub struct Reach<'a> {
    /// The removable pool, whose slot numbers are its own.
    pub removable: bool,
    /// Why this pool's slots are kept, when its volume is away: nothing in it
    /// can be evicted now.
    pub away: Option<&'a str>,
}

/// What one `--slots` run found and did.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct SlotClean {
    pub retired: Vec<Retired>,
    pub kept: Vec<Kept>,
    /// Trash the settle pass could not delete. The slot is still retired.
    pub trash_kept: Vec<String>,
}

impl SlotClean {
    /// Recorded bytes across the retired slots, and how many of them had no
    /// recorded size.
    #[must_use]
    pub fn recorded_bytes(&self) -> (u64, usize) {
        self.retired
            .iter()
            .fold((0, 0), |(bytes, unknown), slot| match slot.bytes {
                Some(size) => (bytes + size, unknown),
                None => (bytes, unknown + 1),
            })
    }

    /// Add one pool's decisions to this run's.
    pub fn merge(&mut self, other: SlotClean) {
        self.retired.extend(other.retired);
        self.kept.extend(other.kept);
        self.trash_kept.extend(other.trash_kept);
    }
}

/// The decision for one ledger slot.
#[derive(Debug, Eq, PartialEq)]
enum Verdict {
    /// Retire it; the control record to forget afterwards.
    Retire(u64),
    Keep(String),
}

/// The checkout a recorded origin compiled for.
fn origin_owner(built: &Built) -> &Path {
    match built {
        Built::Content(origin) => &origin.checkout,
        Built::Affine(owner) => owner,
    }
}

/// Slot IDs are numeric; sort them numerically so the report reads in order.
fn by_slot_id(a: &str, b: &str) -> std::cmp::Ordering {
    match (a.parse::<u64>(), b.parse::<u64>()) {
        (Ok(a), Ok(b)) => a.cmp(&b),
        _ => a.cmp(b),
    }
}

impl Store {
    /// Retire every idle slot of this pool whose recorded users are only
    /// `checkout`, as `reach` says this pool is reached. `dry_run` decides and
    /// reports, and changes nothing. Barge holds and pins are checked by the
    /// eviction itself, so a dry run cannot see them. The command reaches its
    /// pools through `retire_across`; this single-pool form is the tests' seam.
    #[cfg(test)]
    pub fn retire_in(
        &self,
        checkout: &Path,
        dry_run: bool,
        reach: Reach<'_>,
    ) -> Result<SlotClean, String> {
        retire_across(&[(self, reach)], checkout, dry_run)
    }

    /// Refuse when a clean is running for `checkout` in this pool. Caller
    /// already holds this pool's admission lock.
    fn refuse_while_cleaning(&self, checkout: &Path) -> Result<(), String> {
        let state = self.load()?;
        if state.cleans.iter().any(|clean| clean.checkout == checkout) {
            return Err(
                "a clean is running for this checkout; run `oxide clean --slots` again when it finishes"
                    .to_owned(),
            );
        }
        Ok(())
    }

    fn decide_and_evict(
        &self,
        checkout: &Path,
        dry_run: bool,
        reach: Reach<'_>,
    ) -> Result<SlotClean, String> {
        let mut state = self.load()?;
        // An away pool cannot be opened in full: its volume is not there to
        // verify. Nothing in it is evicted, so its membership comes from the
        // passive snapshot, which reads the recorded ledger without a volume.
        let mut slots = match reach.away {
            Some(_) => {
                oxide_storage::lease::managed::snapshot(&self.pool)
                    .map_err(|error| lease_error("cannot read the pool", &error))?
                    .slots
            }
            None => self.ledger()?.slots,
        };
        slots.sort_by(|a, b| by_slot_id(&a.slot_id, &b.slot_id));
        let mut clean = SlotClean::default();
        let mut retiring = Vec::new();
        for slot in slots {
            let Some(verdict) = self.verdict(&state, checkout, &slot)? else {
                continue;
            };
            match verdict {
                Verdict::Keep(reason) => clean.kept.push(Kept {
                    slot_id: slot.slot_id,
                    reason,
                    removable: reach.removable,
                }),
                Verdict::Retire(record) => {
                    if let Some(reason) = reach.away {
                        clean.kept.push(Kept {
                            slot_id: slot.slot_id,
                            reason: reason.to_owned(),
                            removable: reach.removable,
                        });
                    } else {
                        let bytes = slot.recorded.map(|fact| fact.logical_bytes);
                        if dry_run {
                            clean.retired.push(Retired {
                                slot_id: slot.slot_id,
                                bytes,
                                removable: reach.removable,
                            });
                        } else {
                            retiring.push((slot.slot_id, bytes, record));
                        }
                    }
                }
            }
        }
        if dry_run {
            return Ok(clean);
        }
        let mut forgotten = Vec::new();
        let mut failure = None;
        for (slot_id, bytes, record) in retiring {
            match evict_idle_slot(&self.pool, &slot_id) {
                Ok(trash_kept) => {
                    self.remove_unit_records(&slot_id);
                    clean.trash_kept.extend(trash_kept);
                    clean.retired.push(Retired {
                        slot_id,
                        bytes,
                        removable: reach.removable,
                    });
                    forgotten.push(record);
                }
                // Barge refused the root or the slot changed since the check.
                Err(LeaseError::Busy) => clean.kept.push(Kept {
                    slot_id,
                    reason:
                        "a Barge hold or pin, or a lease taken since the check; eviction refused"
                            .to_owned(),
                    removable: reach.removable,
                }),
                Err(error) => {
                    failure = Some(lease_error("cannot retire an idle slot", &error));
                    break;
                }
            }
        }
        // Forget the records of slots that were actually retired, even when a
        // later slot failed, so no record outlives its slot.
        if !forgotten.is_empty() {
            state
                .records
                .retain(|record| !forgotten.contains(&record.id));
            self.save(&state)?;
            for id in forgotten {
                self.remove_record_files(id);
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(clean),
        }
    }

    /// Whether this ledger slot retires for `checkout`, or why it is kept.
    /// `None` when no Oxide record ties the slot to `checkout` (by affinity or
    /// by its trusted origin): such a slot is not this checkout's to report.
    fn verdict(
        &self,
        state: &State,
        checkout: &Path,
        slot: &LedgerSlot,
    ) -> Result<Option<Verdict>, String> {
        let Some(record) = self.record_for(state, slot) else {
            return Ok(None);
        };
        let built = self.trusted_origin(record);
        let names_checkout = record.checkout.as_deref() == Some(checkout)
            || built
                .as_ref()
                .is_some_and(|built| origin_owner(built) == checkout);
        if !names_checkout {
            return Ok(None);
        }
        match slot.state {
            SlotOccupancy::Idle => {}
            SlotOccupancy::Held => return Ok(Some(Verdict::Keep("held by a command".to_owned()))),
            SlotOccupancy::Abandoned => {
                return Ok(Some(Verdict::Keep(
                    "abandoned; recovery settles it before it can be retired".to_owned(),
                )))
            }
        }
        if record.phase == Phase::Retired {
            return Ok(Some(Verdict::Keep(
                "retired after a lost or failed removable flush; recovery settles it".to_owned(),
            )));
        }
        if record.phase != Phase::Idle || record.pending_recovery.is_some() {
            return Ok(Some(Verdict::Keep(
                "a command or recovery is still settling it".to_owned(),
            )));
        }
        if matches!(probe_lock(&self.lock_path(record.id), false)?, Probe::Held) {
            return Ok(Some(Verdict::Keep(
                "its record lock is held by a command".to_owned(),
            )));
        }
        let Some(built) = built else {
            return Ok(Some(Verdict::Keep(
                "no trusted compile origin, so other checkouts cannot be ruled out".to_owned(),
            )));
        };
        let owners = [record.checkout.as_deref(), Some(origin_owner(&built))];
        if let Some(other) = owners
            .into_iter()
            .flatten()
            .find(|owner| *owner != checkout)
        {
            return Ok(Some(Verdict::Keep(format!(
                "also recorded for another checkout: {}",
                other.display()
            ))));
        }
        Ok(Some(Verdict::Retire(record.id)))
    }

    /// The control record of a ledger slot, matched by its affinity directory.
    fn record_for<'a>(&self, state: &'a State, slot: &LedgerSlot) -> Option<&'a Record> {
        state
            .records
            .iter()
            .find(|record| self.affinity_dir(record.id) == slot.project)
    }
}

/// Acquire the admission locks for all unique pools in order (internal first),
/// without retaining an earlier pool's gate while waiting for a later pool's
/// gate (oxide#528).
fn acquire_pool_admissions(
    pools: &[(&Store, Reach<'_>)],
) -> Result<Vec<oxide_storage::timing::AdmissionLock>, String> {
    let mut unique: Vec<&Store> = Vec::with_capacity(pools.len());
    for &(store, _) in pools {
        if !unique.iter().any(|seen| seen.control == store.control) {
            unique.push(store);
        }
    }
    if unique.len() <= 1 {
        return unique.into_iter().map(Store::admission).collect();
    }
    let mut acquired = None;
    crate::budget::lock_with("admission", || {
        let mut locks = Vec::with_capacity(unique.len());
        for &store in &unique {
            let file = open_admission_file(&store.control)?
                .ok_or_else(|| format!("{} does not exist", store.control.display()))?;
            let Some(lock) = try_admission(&store.control, file)? else {
                return Ok(false);
            };
            locks.push(lock);
        }
        for &store in &unique {
            store.fence_admission_state()?;
        }
        acquired = Some(locks);
        Ok(true)
    })?;
    Ok(acquired.expect("a successful paired pool admission holds every gate"))
}

/// Retire one checkout's sole-use idle slots across `pools`, in order. The
/// first pool is the internal pool. All pools' admission locks are acquired
/// together up front (internal first, releasing internal between attempts if
/// a later pool is busy) and held across the whole run: no clean can begin in
/// either pool between the refusal check and the last eviction.
pub fn retire_across(
    pools: &[(&Store, Reach<'_>)],
    checkout: &Path,
    dry_run: bool,
) -> Result<SlotClean, String> {
    if pools.is_empty() {
        return Ok(SlotClean::default());
    }
    let locks = acquire_pool_admissions(pools)?;
    for &(store, _) in pools {
        store.refuse_while_cleaning(checkout)?;
    }
    let mut clean = SlotClean::default();
    let mut settle = Vec::new();
    for &(store, reach) in pools {
        let part = store.decide_and_evict(checkout, dry_run, reach)?;
        if !dry_run && !part.retired.is_empty() {
            settle.push(store);
        }
        clean.merge(part);
        #[cfg(test)]
        pause_between_passes(checkout);
    }
    drop(locks);
    // Trash is deleted with no admission lock held, so a large tree never
    // blocks another command.
    for store in settle {
        clean.trash_kept.extend(
            settle_pending_evictions(&store.pool)
                .map_err(|error| lease_error("cannot settle the retired slots' trash", &error))?,
        );
    }
    Ok(clean)
}

/// A test-only pause between one pool's pass and the next, for one checkout.
#[cfg(test)]
type PassPause = (std::path::PathBuf, Box<dyn FnOnce() + Send>);

#[cfg(test)]
static PASS_PAUSE: std::sync::Mutex<Option<PassPause>> = std::sync::Mutex::new(None);

/// Arrange for the next pass of `checkout`'s run to pause, running `pause` first.
#[cfg(test)]
pub(super) fn set_pass_pause(checkout: &Path, pause: Box<dyn FnOnce() + Send>) {
    *PASS_PAUSE.lock().unwrap() = Some((checkout.to_path_buf(), pause));
}

#[cfg(test)]
fn pause_between_passes(checkout: &Path) {
    let pending = {
        let mut slot = PASS_PAUSE.lock().unwrap();
        match slot.as_ref() {
            Some((for_checkout, _)) if for_checkout == checkout => slot.take(),
            _ => None,
        }
    };
    if let Some((_, pause)) = pending {
        pause();
    }
}
