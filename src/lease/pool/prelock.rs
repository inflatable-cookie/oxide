//! Out-of-lock admission preparation and under-lock revalidation.
//!
//! At the 256-slot ceiling, Barge root listings (`list_without_bytes`),
//! Barge hold resolution (`try_hold` / `hold`, which scan every root marker),
//! and per-slot existence checks scale with the pool's inventory size.
//! Running them before acquiring the exclusive pool lock — and re-checking
//! only the specific slot identities and ledger state under the lock — keeps
//! pool-lock holds O(1) in inventory size while preserving every admission,
//! eviction, and unknown-accounting invariant.

use super::{
    admission_cost, barge_label, canonical_existing_dir, check_control_writer, current_uid,
    describe_pins, ensure_private_dir, fs, legacy_writer_absent, max_barge_label_bytes,
    pool_storage, read_consistent_pair, read_ledger, refuse_foreign_pool_entries,
    refuse_retired_image_pool, require_holder, sizing, split_slot_dir, valid_slot_name, BTreeMap,
    BackingPaths, Duration, Instant, LeaseError, LeaseRequest, Ledger, MetadataExt, Path, PathBuf,
    PoolConfig, Profile, SlotPersistState, SlotRecord, ACCOUNTING_MAX_ELAPSED_MS,
    BUDGET_BACKEND_DIRECTORY_V1, MANAGED_NAME, MAX_SLOTS, SLOTS_NAME, VOLUME_BACKEND_APFS_V1,
};
use crate::storage::SlotFence;
use std::collections::BTreeSet;

/// Maximum retries when a concurrent ledger or protection change invalidates
/// an out-of-lock preparation before the under-lock commit.
pub(super) const MAX_CONCURRENT_RETRIES: usize = 4;

/// A previously held slot fenced out of lock after its owner died.
pub(super) struct RecoveredHold {
    pub(super) slot_id: u64,
    pub(super) incarnation: u64,
    pub(super) lease_id: Option<String>,
    pub(super) root_id: String,
    pub(super) dir: Option<String>,
    pub(super) hold: SlotFence,
}

/// An idle owned slot observed positively absent before taking the pool lock.
pub(super) struct MissingIdle {
    pub(super) slot_id: u64,
    pub(super) incarnation: u64,
    pub(super) dir: Option<String>,
    pub(super) root_id: String,
}

/// Out-of-lock preparation for a reconciling pool open.
pub(super) struct PreOpen {
    pub(super) pool_root: PathBuf,
    pub(super) config: PoolConfig,
    pub(super) payload_root: PathBuf,
    pub(super) storage: Option<crate::storage::PoolStorage>,
    pub(super) recovered: Vec<RecoveredHold>,
    pub(super) missing: Vec<MissingIdle>,
    /// `(slot_id, incarnation, lease_id, root_id)` of `Held` owned slots
    /// checked before taking the pool lock.
    pub(super) checked_held: BTreeSet<(u64, u64, Option<String>, Option<String>)>,
    /// `(slot_id, incarnation, dir)` of `Idle` owned slots checked for
    /// existence before taking the pool lock.
    pub(super) checked_idle: BTreeSet<(u64, u64, Option<String>)>,
    /// Passive ledger as read before the lock, with `recovered` and `missing`
    /// applied virtually for pre-lease planning.
    pub(super) planned_ledger: Ledger,
}

/// One candidate idle slot chosen out-of-lock for ceiling eviction.
#[derive(Clone, Debug)]
pub(super) struct VictimCandidate {
    pub(super) slot_id: u64,
    pub(super) incarnation: u64,
    pub(super) root_id: String,
}

/// A complete size observation whose ledger row and root identity must still
/// match when it is recorded.
pub(super) struct PreparedSize {
    pub(super) slot: SlotRecord,
    pub(super) root_identity: (u64, u64),
    /// A recovered root's hold is already carried by `PreOpen`.
    pub(super) hold: Option<SlotFence>,
    pub(super) record: serde_json::Value,
}

impl PreparedSize {
    pub(super) fn still_current(&self, slot: &SlotRecord, payload: &Path) -> bool {
        if slot.id != self.slot.id
            || slot.incarnation != self.slot.incarnation
            || slot.last_lease_id != self.slot.last_lease_id
            || slot.dir != self.slot.dir
            || slot.root != self.slot.root
            || slot.owned != self.slot.owned
        {
            return false;
        }
        let Ok(path) = slot_path_under(payload, slot.id, slot.dir.as_deref()) else {
            return false;
        };
        size_root_identity(slot, &path) == Some(self.root_identity)
    }
}

/// A real lower-bound byte count from an incomplete out-of-lock walk, bound to
/// the exact slot generation and root identity and fenced by its exclusive
/// Barge hold through the locked admission check so no cooperative writer can
/// mutate the slot before the bytes are used.
pub(super) struct PreparedPartial {
    incarnation: u64,
    last_lease_id: String,
    dir: Option<String>,
    root: Option<String>,
    owned: bool,
    root_identity: (u64, u64),
    /// A recovered root's hold is already carried by `PreOpen`.
    pub(super) hold: Option<SlotFence>,
    pub(super) observed_bytes: u64,
}

impl PreparedPartial {
    pub(super) fn still_current(&self, slot: &SlotRecord, payload: &Path) -> bool {
        if !slot.is_idle()
            || slot.recorded_size().is_some()
            || slot.incarnation != self.incarnation
            || slot.last_lease_id != self.last_lease_id
            || slot.dir != self.dir
            || slot.root != self.root
            || slot.owned != self.owned
        {
            return false;
        }
        let Ok(path) = slot_path_under(payload, slot.id, slot.dir.as_deref()) else {
            return false;
        };
        size_root_identity(slot, &path) == Some(self.root_identity)
    }
}

/// Out-of-lock preparation for [`managed::lease_measured`].
pub(super) enum PreLease {
    /// A compatible idle owned slot whose Barge hold was already acquired.
    Warm {
        slot_id: u64,
        incarnation: u64,
        root_id: String,
        hold: barge::Hold,
    },
    /// Every compatible idle owned slot for `(project, profile)` was Barge-held.
    BargeHeld {
        slot_id: u64,
        checked: BTreeSet<(u64, u64)>,
    },
    /// Complete observations and their holds, to be committed before
    /// preparing the next attempt's eviction and fresh root.
    RecordSizes(BTreeMap<u64, PreparedSize>),
    /// A fresh Barge root created and held out-of-lock, with an optional
    /// pre-selected ceiling victim and any real observed bytes from partial
    /// resumable walks of unrecorded idle slots (bound to slot identity and
    /// generation for under-lock revalidation).
    Fresh {
        root: barge::Root,
        hold: barge::Hold,
        ceiling_victim: Option<VictimCandidate>,
        partial_bytes: BTreeMap<u64, PreparedPartial>,
    },
    /// Every slot at `MAX_SLOTS` was held or pinned when diagnosed out-of-lock.
    CeilingRefusal {
        diagnosis: String,
        snapshot: Vec<(u64, u64, SlotPersistState)>,
    },
    /// No out-of-lock lease work was needed (e.g. busy, legacy pending, or
    /// passive read unavailable so the locked path will report the error).
    None,
}

/// Outcome of an under-lock open or commit attempt that may retry after a
/// concurrent inventory or ledger change.
pub(super) enum LockedOutcome<T> {
    Done(T),
    Retry,
}

/// Compute a slot's path from a payload root without holding the pool lock.
pub(super) fn slot_path_under(
    payload_root: &Path,
    id: u64,
    dir: Option<&str>,
) -> Result<PathBuf, LeaseError> {
    if id == 0 {
        return Err(LeaseError::UnknownAccounting);
    }
    let slots = payload_root.join(SLOTS_NAME);
    match dir {
        None => Ok(slots.join(id.to_string())),
        Some(dir) => {
            let (folder, leaf) = split_slot_dir(dir, id).ok_or(LeaseError::UnknownAccounting)?;
            Ok(slots.join(folder).join(leaf))
        }
    }
}

fn passive_payload_root(root: &Path, config: &PoolConfig) -> Option<PathBuf> {
    let paths = BackingPaths::under(root);
    match config.backend.as_str() {
        BUDGET_BACKEND_DIRECTORY_V1 => Some(paths.mount),
        VOLUME_BACKEND_APFS_V1 => {
            let volume = config.volume.as_ref()?;
            crate::volume::relative_components(&volume.payload_dir).ok()?;
            Some(volume.mount_point.join(&volume.payload_dir))
        }
        _ => None,
    }
}

/// Run the inventory-scaling parts of `Pool::open` before acquiring the pool
/// lock: O(1) per-held-slot lock probes, abandoned-hold acquisition, and
/// idle-slot existence checks. Returns `None` when the pool cannot be read
/// passively (e.g. brand-new or corrupt pool), letting the locked open handle
/// and report the exact error.
pub(super) fn prepare_open(root: &Path, releasing: Option<&str>) -> Option<PreOpen> {
    let _phase = admission_cost::front::span(admission_cost::front::Phase::Prelock);
    let root = canonical_existing_dir(root, true).ok()?;
    // Match `Pool::open`'s refusal order: never touch Barge state under a
    // foreign or retired pool directory.
    refuse_foreign_pool_entries(&root).ok()?;
    refuse_retired_image_pool(&root).ok()?;
    // Respect the writer-generation fence before touching Barge state.
    check_control_writer(&root.join(MANAGED_NAME)).ok()?;
    let (config, ledger) = read_consistent_pair(&root).ok()?;
    let payload_root = passive_payload_root(&root, &config)?;
    // Only open Barge storage out-of-lock when the control directory already
    // exists, so a refused open never creates `oxide-managed`.
    let storage = if root.join(MANAGED_NAME).is_dir() {
        pool_storage(&root, &config).ok().flatten()
    } else {
        None
    };

    let mut recovered = Vec::new();
    let mut checked_held = BTreeSet::new();
    let held_candidates = if config.reconciles_abandoned_holds() {
        ledger.slots.as_slice()
    } else {
        &[]
    };
    for slot in held_candidates {
        if slot.state != SlotPersistState::Held
            || releasing == slot.lease_id.as_deref()
            || !slot.owned
        {
            continue;
        }
        let Some(root_id) = slot.root.as_deref() else {
            continue;
        };
        checked_held.insert((
            slot.id,
            slot.incarnation,
            slot.lease_id.clone(),
            slot.root.clone(),
        ));
        let Ok(path) = slot_path_under(&payload_root, slot.id, slot.dir.as_deref()) else {
            continue;
        };
        admission_cost::front::count(|sample| sample.entry_probes += 1);
        if let Some(hold) = crate::storage::try_slot_fence(&path, slot.area_folder(), root_id) {
            recovered.push(RecoveredHold {
                slot_id: slot.id,
                incarnation: slot.incarnation,
                lease_id: slot.lease_id.clone(),
                root_id: root_id.to_owned(),
                dir: slot.dir.clone(),
                hold,
            });
        }
    }

    let mut missing = Vec::new();
    let mut checked_idle = BTreeSet::new();
    for slot in &ledger.slots {
        if !(slot.owned && slot.is_idle()) {
            continue;
        }
        let Some(root_id) = slot.root.as_deref() else {
            continue;
        };
        checked_idle.insert((slot.id, slot.incarnation, slot.dir.clone()));
        let Ok(path) = slot_path_under(&payload_root, slot.id, slot.dir.as_deref()) else {
            continue;
        };
        admission_cost::front::count(|sample| sample.entry_probes += 1);
        if fs::symlink_metadata(&path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            missing.push(MissingIdle {
                slot_id: slot.id,
                incarnation: slot.incarnation,
                dir: slot.dir.clone(),
                root_id: root_id.to_owned(),
            });
        }
    }

    let mut planned_ledger = ledger;
    for rec in &recovered {
        if let Some(slot) = planned_ledger.slots.iter_mut().find(|slot| {
            slot.id == rec.slot_id
                && slot.incarnation == rec.incarnation
                && slot.state == SlotPersistState::Held
                && slot.lease_id == rec.lease_id
                && slot.root.as_deref() == Some(rec.root_id.as_str())
        }) {
            slot.state = SlotPersistState::Idle;
            slot.lease_id = None;
            slot.retain_historical_size();
            slot.hold_intent = None;
        }
    }
    if !missing.is_empty() {
        planned_ledger.slots.retain(|slot| {
            !missing
                .iter()
                .any(|item| item.slot_id == slot.id && item.incarnation == slot.incarnation)
        });
    }

    Some(PreOpen {
        pool_root: root,
        config,
        payload_root,
        storage,
        recovered,
        missing,
        checked_held,
        checked_idle,
        planned_ledger,
    })
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum EvictionTier {
    Throwaway,
    Orphan,
    Other,
}

/// Advisory checkout observations, bounded by the pool's slot ceiling.
#[derive(Default)]
pub(super) struct EvictionOrder {
    orphans: BTreeMap<(u64, u64), (PathBuf, PathBuf, EvictionTier)>,
}

impl EvictionOrder {
    pub(super) fn observe(
        pre: &PreOpen,
        observe_throwaways: impl FnOnce() -> BTreeMap<PathBuf, PathBuf>,
    ) -> Self {
        let orphans: Vec<_> = pre
            .planned_ledger
            .slots
            .iter()
            .filter(|slot| slot.is_idle())
            .take(MAX_SLOTS)
            .filter(|slot| {
                fs::symlink_metadata(&slot.workspace)
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            })
            .collect();
        if orphans.is_empty() {
            return Self::default();
        }
        let throwaways = observe_throwaways();
        let orphans = orphans
            .into_iter()
            .map(|slot| {
                let tier = if throwaways.get(&slot.project) == Some(&slot.workspace) {
                    EvictionTier::Throwaway
                } else {
                    EvictionTier::Orphan
                };
                (
                    (slot.id, slot.incarnation),
                    (slot.project.clone(), slot.workspace.clone(), tier),
                )
            })
            .collect();
        Self { orphans }
    }

    pub(super) fn key(&self, slot: &SlotRecord) -> (EvictionTier, u64, u64) {
        let tier = self
            .orphans
            .get(&(slot.id, slot.incarnation))
            .filter(|(project, workspace, _)| {
                *project == slot.project && *workspace == slot.workspace
            })
            .map_or(EvictionTier::Other, |(_, _, tier)| *tier);
        (tier, slot.rank, slot.id)
    }
}

/// Prepare warm reuse, ceiling eviction selection, or fresh root creation
/// before acquiring the pool lock.
pub(super) fn prepare_lease(
    request: &LeaseRequest,
    pre_open: &PreOpen,
    allow_missing_project: bool,
    eviction_order: &EvictionOrder,
) -> Result<PreLease, LeaseError> {
    let _phase = admission_cost::front::span(admission_cost::front::Phase::Prelock);
    let Some(storage) = pre_open.storage.as_ref() else {
        return Ok(PreLease::None);
    };
    let project = match canonical_existing_dir(&request.project, false) {
        Ok(project) => project,
        // A new front-door record's affinity directory is created when
        // its claim is published. Only its verified parent can supply a
        // prospective path, and the locked grant still verifies the directory.
        Err(_) if allow_missing_project => {
            let Some(parent) = request.project.parent() else {
                return Ok(PreLease::None);
            };
            let Ok(parent) = canonical_existing_dir(parent, false) else {
                return Ok(PreLease::None);
            };
            let Some(name) = request.project.file_name() else {
                return Ok(PreLease::None);
            };
            let path = parent.join(name);
            if !fs::symlink_metadata(&path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            {
                return Ok(PreLease::None);
            }
            path
        }
        Err(_) => return Ok(PreLease::None),
    };
    if canonical_existing_dir(&request.workspace, false).is_err()
        || require_holder(&request.holder).is_err()
    {
        return Ok(PreLease::None);
    }
    if request.budget_bytes == Some(0) {
        return Ok(PreLease::None);
    }
    let ledger = &pre_open.planned_ledger;
    if ledger
        .slots
        .iter()
        .any(|slot| slot.holder == request.holder && slot.state == SlotPersistState::Held)
    {
        return Ok(PreLease::None);
    }
    if ledger.slots.iter().any(|slot| {
        slot.state == SlotPersistState::Held
            && slot.project == project
            && slot.profile == request.profile
    }) {
        return Ok(PreLease::None);
    }

    // 1. Try warm reuse outside the pool lock.
    match takeable_idle_compatible_out_of_lock(Some(storage), ledger, &project, request.profile)? {
        PreIdleCompatible::Ready {
            slot_id,
            incarnation,
            root_id,
            hold,
        } => {
            return Ok(PreLease::Warm {
                slot_id,
                incarnation,
                root_id,
                hold,
            });
        }
        PreIdleCompatible::BargeHeld { slot_id, checked } => {
            return Ok(PreLease::BargeHeld { slot_id, checked });
        }
        PreIdleCompatible::None => {}
    }

    // Legacy idle compatible slot will refuse under the lock; no fresh root needed.
    if ledger.slots.iter().any(|slot| {
        slot.is_idle()
            && !slot.owned
            && !slot.adoption_refused
            && slot.project == project
            && slot.profile == request.profile
    }) {
        return Ok(PreLease::None);
    }

    if let Some(layout) = &request.layout {
        if !valid_slot_name(&layout.profile) {
            return Ok(PreLease::None);
        }
    }

    // 2. If at the slot ceiling (after any explicit `replace_slot`), select an
    //    unprotected victim in eviction order or diagnose the refusal out-of-lock.
    let effective_slots = ledger
        .slots
        .len()
        .saturating_sub(usize::from(request.replace_slot.is_some()));
    let mut ceiling_victim = None;
    if effective_slots >= MAX_SLOTS {
        let mut candidates: Vec<_> = ledger
            .slots
            .iter()
            .filter(|slot| {
                slot.is_idle()
                    && slot.owned
                    && slot.root.is_some()
                    && Some(slot.id) != request.replace_slot
            })
            .collect();
        candidates.sort_unstable_by_key(|slot| eviction_order.key(slot));
        for slot in candidates {
            let Some(root_id) = slot.root.as_deref() else {
                continue;
            };
            let Ok(path) = slot_path_under(&pre_open.payload_root, slot.id, slot.dir.as_deref())
            else {
                continue;
            };
            if crate::storage::slot_is_unprotected(&path, slot.area_folder(), root_id) {
                ceiling_victim = Some(VictimCandidate {
                    slot_id: slot.id,
                    incarnation: slot.incarnation,
                    root_id: root_id.to_owned(),
                });
                break;
            }
        }
        if ceiling_victim.is_none() {
            let diagnosis =
                diagnose_ceiling_refusal_out_of_lock(storage, ledger, &pre_open.payload_root)?;
            let snapshot = ledger
                .slots
                .iter()
                .map(|slot| (slot.id, slot.incarnation, slot.state))
                .collect();
            return Ok(PreLease::CeilingRefusal {
                diagnosis,
                snapshot,
            });
        }
    }

    let slots_dir = pre_open.payload_root.join(SLOTS_NAME);
    if !slots_dir.is_dir() {
        return Ok(PreLease::None);
    }
    let (sizes, partial_bytes) = prepare_sizes(request, pre_open);
    if !sizes.is_empty() {
        return Ok(PreLease::RecordSizes(sizes));
    }

    // 3. Pre-create and pre-hold the fresh Barge root outside the pool lock.
    let budget = max_barge_label_bytes(&slots_dir);
    let root = storage
        .create(&barge_label(request.layout.as_ref(), budget))
        .map_err(LeaseError::Barge)?;
    let prepare_result = ensure_private_dir(&root.path.join("build"))
        .and_then(|()| storage.hold(&root.id).map_err(LeaseError::Barge));
    match prepare_result {
        Ok(hold) => Ok(PreLease::Fresh {
            root,
            hold,
            ceiling_victim,
            partial_bytes,
        }),
        Err(error) => {
            let _ = storage.evict_in(None, &root.id);
            Err(error)
        }
    }
}

/// Identify a Barge-owned root, or a plain legacy directory whose Oxide
/// holder is known absent. A foreign or unfinished Barge adoption supplies
/// no authority to sample a legacy directory.
pub(super) fn size_root_identity(slot: &SlotRecord, path: &Path) -> Option<(u64, u64)> {
    if slot.owned {
        return crate::storage::slot_root_identity(path, slot.area_folder(), slot.root.as_deref()?);
    }
    if slot.root.is_some()
        || !legacy_writer_absent(&slot.holder)
        || fs::canonicalize(path).ok()?.as_path() != path
        || !fs::symlink_metadata(path.join(".barge-root.json"))
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return None;
    }
    let metadata = fs::symlink_metadata(path).ok()?;
    (metadata.is_dir() && metadata.uid() == current_uid() && metadata.mode() & 0o022 == 0)
        .then_some((metadata.dev(), metadata.ino()))
}

/// Measure unrecorded idle roots only for a fresh admission. An exclusive
/// hold fences Barge writers from the walk through the ledger commit (or the
/// locked admission check for a partial observation). At most one previously
/// timed-out slot is attempted per admission in round-robin order, and one
/// aggregate deadline bounds the entire sizing pass; zero bytes are ever
/// carried across separate Barge holds.
fn prepare_sizes(
    request: &LeaseRequest,
    pre: &PreOpen,
) -> (BTreeMap<u64, PreparedSize>, BTreeMap<u64, PreparedPartial>) {
    admission_cost::front::count(|sample| sample.sizing_passes += 1);
    let _phase = admission_cost::front::span(admission_cost::front::Phase::Sizing);
    #[cfg(test)]
    let base_budget_ms = sizing::deadline_override_ms().unwrap_or(ACCOUNTING_MAX_ELAPSED_MS);
    #[cfg(not(test))]
    let base_budget_ms = ACCOUNTING_MAX_ELAPSED_MS;

    let mut escalated = Vec::new();
    let mut fresh_candidates = Vec::new();
    let mut max_seq = 0_u64;
    for slot in &pre.planned_ledger.slots {
        if !(slot.is_idle()
            && slot.recorded_size().is_none()
            && Some(slot.id) != request.replace_slot)
        {
            continue;
        }
        let Ok(path) = slot_path_under(&pre.payload_root, slot.id, slot.dir.as_deref()) else {
            continue;
        };
        let Some(root_identity) = size_root_identity(slot, &path) else {
            continue;
        };
        let (timeouts, seq) =
            sizing::load_escalation(&pre.pool_root, &pre.config.store_id, slot, root_identity);
        max_seq = max_seq.max(seq);
        if timeouts > 0 {
            escalated.push((slot, path, root_identity, timeouts, seq));
        } else {
            fresh_candidates.push((slot, path, root_identity, 0_u32, 0_u64));
        }
    }
    // Round-robin fairness: scan previously timed-out candidates in
    // least-recently-attempted order, skipping any that are currently
    // Barge-held or whose root identity changed, and select at most one
    // available escalated slot per admission under one aggregate deadline.
    escalated.sort_by_key(|(slot, _, _, _, seq)| (*seq, slot.id));
    let acquire_hold = |slot: &SlotRecord, path: &Path, identity| -> Option<Option<SlotFence>> {
        let Some(root) = slot.root.as_deref().filter(|_| slot.owned) else {
            return Some(None);
        };
        if let Some(rec) = pre.recovered.iter().find(|rec| rec.slot_id == slot.id) {
            return (rec.hold.identity == identity).then_some(None);
        }
        let hold = crate::storage::try_slot_fence(path, slot.area_folder(), root)?;
        (hold.identity == identity).then_some(Some(hold))
    };

    let mut selected = Vec::with_capacity(fresh_candidates.len() + 1);
    let mut aggregate_budget_ms = base_budget_ms;
    for (slot, path, root_identity, timeouts, seq) in escalated {
        let Some(hold) = acquire_hold(slot, &path, root_identity) else {
            continue;
        };
        if size_root_identity(slot, &path) != Some(root_identity) {
            continue;
        }
        aggregate_budget_ms = sizing::escalated_budget_ms(timeouts, base_budget_ms);
        selected.push((slot, path, root_identity, timeouts, seq, Some(hold)));
        break;
    }
    for (slot, path, root_identity, timeouts, seq) in fresh_candidates {
        selected.push((slot, path, root_identity, timeouts, seq, None));
    }

    let started = Instant::now();
    let aggregate_deadline = started + Duration::from_millis(aggregate_budget_ms);
    let total = selected.len();
    let mut next_seq = max_seq.saturating_add(1);
    let mut prepared = BTreeMap::new();
    let mut partial_bytes = BTreeMap::new();
    for (index, (slot, path, root_identity, timeouts, _seq, pre_hold)) in
        selected.into_iter().enumerate()
    {
        let now = Instant::now();
        if now >= aggregate_deadline {
            break;
        }
        let remaining_slots = u32::try_from(total - index).unwrap_or(u32::MAX).max(1);
        let remaining_ms = u64::try_from(
            aggregate_deadline
                .saturating_duration_since(now)
                .as_millis(),
        )
        .unwrap_or(aggregate_budget_ms);
        let slot_deadline = if timeouts > 0 {
            aggregate_deadline
        } else {
            let slice_ms = remaining_ms / u64::from(remaining_slots);
            (now + Duration::from_millis(slice_ms)).min(aggregate_deadline)
        };
        let hold = if let Some(hold) = pre_hold {
            hold
        } else {
            let Some(hold) = acquire_hold(slot, &path, root_identity) else {
                continue;
            };
            if size_root_identity(slot, &path) != Some(root_identity) {
                continue;
            }
            hold
        };
        let max_entries = sizing::pass_max_entries(timeouts);
        match sizing::walk_slot_tree_fenced(&path, root_identity, slot_deadline, max_entries) {
            sizing::WalkOutcome::Complete {
                logical_bytes,
                entries,
            } => {
                if size_root_identity(slot, &path) == Some(root_identity) {
                    sizing::remove_escalation(&pre.pool_root, slot.id);
                    if let Some(record) = sizing::observed_record(slot, logical_bytes, entries) {
                        prepared.insert(
                            slot.id,
                            PreparedSize {
                                slot: slot.clone(),
                                root_identity,
                                hold,
                                record,
                            },
                        );
                    }
                }
            }
            sizing::WalkOutcome::Partial { observed_bytes } => {
                if size_root_identity(slot, &path) == Some(root_identity) {
                    sizing::save_escalation(
                        &pre.pool_root,
                        &pre.config.store_id,
                        slot,
                        root_identity,
                        timeouts.saturating_add(1),
                        next_seq,
                    );
                    next_seq = next_seq.saturating_add(1);
                    if observed_bytes > 0 {
                        partial_bytes.insert(
                            slot.id,
                            PreparedPartial {
                                incarnation: slot.incarnation,
                                last_lease_id: slot.last_lease_id.clone(),
                                dir: slot.dir.clone(),
                                root: slot.root.clone(),
                                owned: slot.owned,
                                root_identity,
                                hold,
                                observed_bytes,
                            },
                        );
                    }
                }
            }
            sizing::WalkOutcome::Unreadable { observed_bytes } => {
                sizing::remove_escalation(&pre.pool_root, slot.id);
                if size_root_identity(slot, &path) == Some(root_identity) && observed_bytes > 0 {
                    partial_bytes.insert(
                        slot.id,
                        PreparedPartial {
                            incarnation: slot.incarnation,
                            last_lease_id: slot.last_lease_id.clone(),
                            dir: slot.dir.clone(),
                            root: slot.root.clone(),
                            owned: slot.owned,
                            root_identity,
                            hold,
                            observed_bytes,
                        },
                    );
                }
            }
        }
    }
    (prepared, partial_bytes)
}

/// Release any out-of-lock hold or unused fresh root **after** the pool lock
/// has been dropped. A fresh root is evicted only when the durable ledger does
/// not name it, matching `Pool::discard_unrecorded_root`.
pub(super) fn discard_unused_pre_lease(
    pool_root: &Path,
    storage: Option<&crate::storage::PoolStorage>,
    pre_lease: PreLease,
) {
    let _phase = admission_cost::front::span(admission_cost::front::Phase::HoldDrop);
    match pre_lease {
        PreLease::Warm { hold, .. } => drop(hold),
        PreLease::Fresh { root, hold, .. } => {
            drop(hold);
            let recorded = match read_ledger(pool_root) {
                Ok(ledger) => ledger
                    .slots
                    .iter()
                    .any(|slot| slot.root.as_deref() == Some(root.id.as_str())),
                Err(_) => true,
            };
            if !recorded {
                if let Some(storage) = storage {
                    let _ = storage.evict_in(None, &root.id);
                }
            }
        }
        PreLease::BargeHeld { .. }
        | PreLease::RecordSizes(_)
        | PreLease::CeilingRefusal { .. }
        | PreLease::None => {}
    }
}

#[allow(
    clippy::large_enum_variant,
    reason = "The selected slot keeps its Barge hold inline until the lease is decided"
)]
pub(super) enum PreIdleCompatible {
    Ready {
        slot_id: u64,
        incarnation: u64,
        root_id: String,
        hold: barge::Hold,
    },
    BargeHeld {
        slot_id: u64,
        checked: BTreeSet<(u64, u64)>,
    },
    None,
}

pub(super) fn takeable_idle_compatible_out_of_lock(
    storage: Option<&crate::storage::PoolStorage>,
    ledger: &Ledger,
    project: &Path,
    profile: Profile,
) -> Result<PreIdleCompatible, LeaseError> {
    let mut held_by_area: BTreeMap<Option<&str>, Option<BTreeSet<String>>> = BTreeMap::new();
    let mut barge_held = None;
    let mut checked = BTreeSet::new();
    for slot in &ledger.slots {
        if !(slot.is_idle() && slot.owned && slot.project == project && slot.profile == profile) {
            continue;
        }
        let Some(root) = slot.root.as_deref() else {
            continue;
        };
        checked.insert((slot.id, slot.incarnation));
        let storage = storage.ok_or(LeaseError::UnknownAccounting)?;
        let folder = slot.area_folder();
        if held_by_area
            .get(&folder)
            .and_then(|ids| ids.as_ref())
            .is_some_and(|ids| ids.contains(root))
        {
            barge_held.get_or_insert(slot.id);
            continue;
        }
        let hold = if barge_held.is_some() {
            storage.try_hold_once_in(folder, root)
        } else {
            storage.try_hold_in(folder, root)
        }
        .map_err(LeaseError::Barge)?;
        if let Some(hold) = hold {
            return Ok(PreIdleCompatible::Ready {
                slot_id: slot.id,
                incarnation: slot.incarnation,
                root_id: root.to_owned(),
                hold,
            });
        }
        barge_held.get_or_insert(slot.id);
        if held_by_area.is_empty() {
            for candidate in &ledger.slots {
                if !(candidate.is_idle()
                    && candidate.owned
                    && candidate.project == project
                    && candidate.profile == profile
                    && candidate.root.is_some())
                {
                    continue;
                }
                let candidate_folder = candidate.area_folder();
                held_by_area
                    .entry(candidate_folder)
                    .or_insert_with(|| storage.held_root_ids_in(candidate_folder).ok());
            }
        }
    }
    Ok(match barge_held {
        Some(slot_id) => PreIdleCompatible::BargeHeld { slot_id, checked },
        None => PreIdleCompatible::None,
    })
}

fn diagnose_ceiling_refusal_out_of_lock(
    storage: &crate::storage::PoolStorage,
    ledger: &Ledger,
    payload_root: &Path,
) -> Result<String, LeaseError> {
    let protection: BTreeMap<PathBuf, barge::RootInfo> = storage
        .list_protection()
        .map_err(LeaseError::EvictionIncomplete)?
        .into_iter()
        .map(|info| (info.path.clone(), info))
        .collect();
    ceiling_refusal(ledger, &protection, |slot| {
        slot_path_under(payload_root, slot.id, slot.dir.as_deref())
    })
}

pub(super) fn ceiling_refusal(
    ledger: &Ledger,
    protection: &BTreeMap<PathBuf, barge::RootInfo>,
    path_for: impl Fn(&SlotRecord) -> Result<PathBuf, LeaseError>,
) -> Result<String, LeaseError> {
    let mut held = 0;
    let mut pinned = 0;
    let mut unavailable = 0;
    let mut pending = 0;
    let mut pins = BTreeMap::new();
    for slot in &ledger.slots {
        let path = path_for(slot)?;
        let info = protection
            .get(&path)
            .filter(|info| slot.root.as_deref() == Some(&info.id));
        let is_held = slot.state == SlotPersistState::Held || info.is_some_and(|info| info.held);
        let is_pinned = info.is_some_and(|info| info.pinned);
        held += usize::from(is_held);
        pinned += usize::from(is_pinned);
        unavailable += usize::from(!is_held && !is_pinned);
        pending += usize::from(
            !slot.owned
                && !slot.adoption_refused
                && slot.is_idle()
                && legacy_writer_absent(&slot.holder),
        );
        if let Some(info) = info.filter(|info| info.pinned) {
            let reason = crate::storage::slot_pin_reason(&path, slot.area_folder(), &info.id)
                .ok()
                .flatten()
                .unwrap_or_else(|| "unknown".to_owned());
            *pins.entry(reason).or_insert(0) += 1;
        }
    }
    let reasons = describe_pins(&pins, 8);
    Ok(format!(
        "{MAX_SLOTS}-slot ceiling: {held} held, {pinned} pinned, {unavailable} other unavailable ({pending} pending legacy adoption); pin reasons {reasons}"
    ))
}
