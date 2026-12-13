//! `oxide clean --slots`: retire this checkout's idle slots that no other
//! checkout has used.
//!
//! The ledger records two facts about a slot's users: its affinity checkout
//! (`Record::checkout`, cleared by `oxide clean`) and the compile origin its
//! last command left (`origins/<record>.json`, trusted only while no command
//! ran since). A slot retires only when it has a trusted origin and every
//! recorded user is this checkout. Anything the ledger cannot vouch for is
//! kept, with its reason.
//!
//! Retirement is the library's idle eviction: the ledger row is dropped under
//! the pool lock, Barge refuses a held or pinned root, and the trash settles
//! afterwards. This module adds no deletion of its own.
//!
//! Limit: a slot keeps one affinity and one origin. A checkout that borrowed
//! the slot and was then superseded by a later compile leaves no record, so
//! this rule cannot see that earlier use.

use super::control_io::{lease_error, probe_lock, Probe};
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
}

/// A slot the command kept, with the reason.
#[derive(Debug, Eq, PartialEq)]
pub struct Kept {
    pub slot_id: String,
    pub reason: String,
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
    /// Retire every idle slot whose recorded users are only `checkout`.
    /// `dry_run` decides and reports, and changes nothing. Barge holds and pins
    /// are checked by the eviction itself, so a dry run cannot see them.
    pub fn retire_sole_use_slots(
        &self,
        checkout: &Path,
        dry_run: bool,
    ) -> Result<SlotClean, String> {
        let mut clean = self.decide_and_evict(checkout, dry_run)?;
        if !dry_run && !clean.retired.is_empty() {
            // Trash is deleted with no admission lock held, so a large tree
            // never blocks another command.
            clean.trash_kept.extend(
                settle_pending_evictions(&self.pool).map_err(|error| {
                    lease_error("cannot settle the retired slots' trash", &error)
                })?,
            );
        }
        Ok(clean)
    }

    fn decide_and_evict(&self, checkout: &Path, dry_run: bool) -> Result<SlotClean, String> {
        let _admission = self.admission()?;
        let mut state = self.load()?;
        if state.cleans.iter().any(|clean| clean.checkout == checkout) {
            return Err(
                "a clean is running for this checkout; run `oxide clean --slots` again when it finishes"
                    .to_owned(),
            );
        }
        let mut slots = self.ledger()?.slots;
        slots.sort_by(|a, b| by_slot_id(&a.slot_id, &b.slot_id));
        let mut clean = SlotClean::default();
        let mut retiring = Vec::new();
        for slot in slots {
            match self.verdict(&state, checkout, &slot)? {
                Verdict::Keep(reason) => clean.kept.push(Kept {
                    slot_id: slot.slot_id,
                    reason,
                }),
                Verdict::Retire(record) => {
                    let bytes = slot.recorded.map(|fact| fact.logical_bytes);
                    if dry_run {
                        clean.retired.push(Retired {
                            slot_id: slot.slot_id,
                            bytes,
                        });
                    } else {
                        retiring.push((slot.slot_id, bytes, record));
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
                    clean.trash_kept.extend(trash_kept);
                    clean.retired.push(Retired { slot_id, bytes });
                    forgotten.push(record);
                }
                // Barge refused the root or the slot changed since the check.
                Err(LeaseError::Busy) => clean.kept.push(Kept {
                    slot_id,
                    reason:
                        "a Barge hold or pin, or a lease taken since the check; eviction refused"
                            .to_owned(),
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
            for id in forgotten {
                self.forget_record(&mut state, id);
            }
            self.save(&state)?;
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(clean),
        }
    }

    /// Whether this ledger slot retires for `checkout`, or why it is kept.
    fn verdict(
        &self,
        state: &State,
        checkout: &Path,
        slot: &LedgerSlot,
    ) -> Result<Verdict, String> {
        let Some(record) = self.record_for(state, slot) else {
            return Ok(Verdict::Keep("no Oxide record names it".to_owned()));
        };
        match slot.state {
            SlotOccupancy::Idle => {}
            SlotOccupancy::Held => return Ok(Verdict::Keep("held by a command".to_owned())),
            SlotOccupancy::Abandoned => {
                return Ok(Verdict::Keep(
                    "abandoned; recovery settles it before it can be retired".to_owned(),
                ))
            }
        }
        if record.phase == Phase::Retired {
            return Ok(Verdict::Keep(
                "retired after a lost or failed removable flush; recovery settles it".to_owned(),
            ));
        }
        if record.phase != Phase::Idle || record.pending_recovery.is_some() {
            return Ok(Verdict::Keep(
                "a command or recovery is still settling it".to_owned(),
            ));
        }
        if matches!(probe_lock(&self.lock_path(record.id), false)?, Probe::Held) {
            return Ok(Verdict::Keep(
                "its record lock is held by a command".to_owned(),
            ));
        }
        let Some(built) = self.trusted_origin(record) else {
            return Ok(Verdict::Keep(
                "no trusted compile origin, so other checkouts cannot be ruled out".to_owned(),
            ));
        };
        let owners = [record.checkout.as_deref(), Some(origin_owner(&built))];
        if let Some(other) = owners
            .into_iter()
            .flatten()
            .find(|owner| *owner != checkout)
        {
            return Ok(Verdict::Keep(format!(
                "also recorded for another checkout: {}",
                other.display()
            )));
        }
        Ok(Verdict::Retire(record.id))
    }

    /// The control record of a ledger slot, matched by its affinity directory.
    fn record_for<'a>(&self, state: &'a State, slot: &LedgerSlot) -> Option<&'a Record> {
        state
            .records
            .iter()
            .find(|record| self.affinity_dir(record.id) == slot.project)
    }
}
