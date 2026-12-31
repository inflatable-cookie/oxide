//! Front-door entry points: budget-only and removable-volume pools for the `oxide` command.

use super::super::backing::BackingPaths;
use super::super::{
    canonical_existing_dir, ensure_private_dir, io_error, LeaseError, Leased, LedgerSlot,
    LedgerView, MeasuredPool, PassiveSnapshot, PoolInfo, PoolStatus, ReleaseReceipt,
    VolumeDescription, ACCOUNTING_MAX_ELAPSED_MS, BUDGET_BACKEND_DIRECTORY_V1, CONFIG_NAME,
    LEASE_VERSION, LEDGER_NAME, LEDGER_VERSION, MANAGED_NAME, MAX_SLOTS, PAYLOAD_NAME, SLOTS_NAME,
    VOLUME_BACKEND_APFS_V1,
};
use super::publish::until_current;
use super::LeaseRequest;
use super::{describe_pins, Phase};
use super::{
    lock_pool, measure_within as measure_walks, open_budget_payload, prepare_new_pool, random_hex,
    read_config, read_consistent_pair, read_ledger, recorded_volume, refuse_foreign_pool_entries,
    refuse_occupied_init_directory, refuse_retired_image_pool, snapshot_of,
    verify_scratch_initializer, write_config, write_ledger, Ledger, LockPhase, Pool, PoolConfig,
    SlotPersistState, VolumeConfig,
};
use crate::lease::HeldEvictionFailure;
use crate::volume::Binding;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Create an `apfs-volume-v1` pool: config, ledger and lock in `pool`
/// (internal), payload in a new empty owner-only `payload_dir` on the
/// verified volume, created through the volume's descriptor. The budget
/// is an admission figure only.
pub fn init_volume_pool(
    pool: &Path,
    binding: &Binding,
    payload_dir: &str,
    budget_bytes: u64,
) -> Result<PoolInfo, LeaseError> {
    if budget_bytes == 0 {
        return Err(LeaseError::InvalidInput("budget must be positive"));
    }
    let pool = prepare_new_pool(pool)?;
    let _lock = lock_pool(&pool, LockPhase::Initialize)?;
    if pool.join(CONFIG_NAME).symlink_metadata().is_ok() {
        return Err(LeaseError::InvalidInput("pool already initialized"));
    }
    refuse_occupied_init_directory(&pool)?;
    let payload = binding
        .dir_path_at(payload_dir, true)
        .map_err(LeaseError::Io)?;
    let root = binding.mount_point().join(payload_dir);
    let first_entry = std::fs::read_dir(&root)
        .map_err(|error| LeaseError::Io(error.to_string()))?
        .next()
        .transpose()
        .map_err(io_error)?;
    if first_entry.is_some() {
        return Err(LeaseError::InvalidInput(
            "the volume's payload directory is not empty",
        ));
    }
    binding
        .dir_at(payload.as_fd(), SLOTS_NAME, true)
        .map_err(LeaseError::Io)?;
    let store_id = random_hex(16)?;
    let config = PoolConfig {
        version: LEASE_VERSION,
        backend: VOLUME_BACKEND_APFS_V1.to_owned(),
        store_id: store_id.clone(),
        cap_bytes: budget_bytes,
        image_bytes: 0,
        volume: Some(VolumeConfig {
            mount_point: binding.mount_point().to_path_buf(),
            volume_uuid: binding.uuid().to_owned(),
            payload_dir: payload_dir.to_owned(),
        }),
    };
    let ledger = Ledger {
        version: LEDGER_VERSION,
        store_id: store_id.clone(),
        cap_bytes: budget_bytes,
        next_slot: 1,
        next_lease: 1,
        capacity_policy: None,
        next_rank: None,
        holding: Vec::new(),
        slots: Vec::new(),
    };
    write_config(&pool, &config)?;
    write_ledger(&pool, &ledger)?;
    Ok(PoolInfo {
        version: LEASE_VERSION,
        store_id,
        backend: config.backend,
        cap_bytes: budget_bytes,
        verified_capacity_bytes: 0,
    })
}

/// Retire one recorded idle slot by ID. A slot another command has already
/// retired is a success: IDs are never reused, so it is the same slot.
pub fn evict_idle_slot(pool: &Path, slot_id: &str) -> Result<Vec<String>, LeaseError> {
    let _timing = crate::timing::span(crate::timing::Phase::Trash);
    until_current(|| {
        let mut pool = Pool::open(pool)?;
        let kept = pool.evict_idle(slot_id)?;
        pool.finish()?;
        Ok(kept)
    })
}

/// Retire one held slot by ID and its exact lease.
pub fn evict_held_slot(
    pool: &Path,
    slot_id: &str,
    lease_id: &str,
) -> Result<Vec<String>, HeldEvictionFailure> {
    let _timing = crate::timing::span(crate::timing::Phase::Trash);
    let mut pool = Pool::open_held_eviction(pool).map_err(HeldEvictionFailure::PreCommit)?;
    let kept = pool.evict_held(slot_id, lease_id)?;
    // Settling synced the ledger before it cleared the intent. Anything still
    // owed to the disk is reported, never left to the drop.
    pool.finish().map_err(|error| {
        HeldEvictionFailure::PostCommit(format!(
            "held eviction of slot {slot_id} requires settlement: {error}"
        ))
    })?;
    Ok(kept)
}

/// Evict every idle slot whose eviction this pool decided under its lock,
/// and report each trash deletion that did not finish. Barge owns the
/// eviction: its marker, hold and pin checks still decide. Call this with
/// no pool or front-door admission lock held, so a large tree's deletion
/// never blocks another admission.
pub fn settle_pending_evictions(pool: &Path) -> Result<Vec<String>, LeaseError> {
    super::pending::settle(pool)
}

/// Fast, lock-free check for whether `pool` has pending idle-eviction records
/// or remaining Barge `.trash/` entries to settle.
#[must_use]
pub fn has_pending_evictions_or_trash(pool: &Path) -> bool {
    super::pending::has_pending_work(pool)
}

/// Take the non-blocking per-pool lock that serializes detached trash-settle
/// workers. Returns `Ok(None)` when another detached worker is already active.
pub fn try_lock_trash_worker(pool: &Path) -> Result<Option<std::fs::File>, LeaseError> {
    super::pending::try_lock_worker(pool)
}

/// Persist bounded settle diagnostics from a detached worker so the next
/// command can report them.
pub fn record_trash_diagnostics(pool: &Path, messages: &[String]) {
    super::pending::record_diagnostics(pool, messages);
}

/// Atomically drain any persisted diagnostics left by a detached trash worker.
#[must_use]
pub fn take_trash_diagnostics(pool: &Path) -> Vec<String> {
    super::pending::take_diagnostics(pool)
}

/// A capability issued only by exclusive creation of the scratch leaf.
pub struct ScratchLeaf {
    path: PathBuf,
    file: std::fs::File,
}

/// Create one owner-only scratch leaf for a scratch pool.
pub fn create_scratch_leaf(pool: &Path) -> Result<ScratchLeaf, LeaseError> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(pool)
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                LeaseError::InvalidInput("scratch leaf already exists")
            } else {
                io_error(error)
            }
        })?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(pool)
        .map_err(io_error)?;
    Ok(ScratchLeaf {
        path: pool.to_path_buf(),
        file,
    })
}

impl ScratchLeaf {
    /// Compensate only while the path still names the held leaf.
    pub fn remove_if_owned(&self, binding: &[u8]) -> Result<(), LeaseError> {
        use std::os::unix::fs::MetadataExt;

        verify_scratch_initializer(&self.path, &self.file, binding, false)?;
        let current = std::fs::symlink_metadata(&self.path).map_err(io_error)?;
        let held = self.file.metadata().map_err(io_error)?;
        if !current.is_dir()
            || current.file_type().is_symlink()
            || current.dev() != held.dev()
            || current.ino() != held.ino()
        {
            return Err(LeaseError::InvalidInput(
                "scratch-incomplete: leaf identity changed",
            ));
        }
        let control = self.path.join("oxide-managed");
        let names = std::fs::read_dir(&control)
            .map_err(io_error)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<std::io::Result<Vec<_>>>()
            .map_err(io_error)?;
        if names.len() != 1 || names[0] != "scratch.json" {
            return Err(LeaseError::InvalidInput(
                "scratch-incomplete: unexpected entries",
            ));
        }
        std::fs::remove_file(control.join("scratch.json")).map_err(io_error)?;
        std::fs::remove_dir(&control).map_err(io_error)?;
        let current = std::fs::symlink_metadata(&self.path).map_err(io_error)?;
        if current.dev() != held.dev() || current.ino() != held.ino() {
            return Err(LeaseError::InvalidInput(
                "scratch-incomplete: leaf identity changed",
            ));
        }
        std::fs::remove_dir(&self.path).map_err(io_error)
    }
}

/// Initialize only a leaf exclusively created and prepared by this caller.
pub fn init_scratch_pool(
    leaf: &ScratchLeaf,
    binding: &[u8],
    budget_bytes: u64,
) -> Result<PoolInfo, LeaseError> {
    let pool = leaf.path.as_path();
    if budget_bytes == 0 {
        return Err(LeaseError::InvalidInput("budget must be positive"));
    }
    verify_scratch_initializer(pool, &leaf.file, binding, false)?;
    let _lock = lock_pool(pool, LockPhase::Initialize)?;
    verify_scratch_initializer(pool, &leaf.file, binding, true)?;
    init_budget_pool_locked(pool, budget_bytes)
}

/// Flush an `apfs-volume-v1` pool's volume and return the time the flush
/// took. The flush needs only the volume binding the pool's config names,
/// and [`Binding::flush`] verifies that binding before and after the flush.
/// It takes no pool lock: a full-volume flush must not hold back a lease or
/// release that is waiting for the pool lock. Any doubt about the volume is
/// an error.
pub fn flush_volume(pool: &Path) -> Result<Duration, LeaseError> {
    let config = read_config(pool)?;
    match config.backend.as_str() {
        VOLUME_BACKEND_APFS_V1 => {}
        BUDGET_BACKEND_DIRECTORY_V1 => {
            return Err(LeaseError::Unsupported(
                "the pool is not on a removable volume",
            ))
        }
        _ => return Err(LeaseError::BackingMismatch),
    }
    let volume = config.volume.as_ref().ok_or(LeaseError::BackingMismatch)?;
    // The same config checks `open_volume_payload` applies. The full open
    // still runs before any release, so a mismatched pool never releases.
    if config.version != LEASE_VERSION || config.cap_bytes == 0 || config.image_bytes != 0 {
        return Err(LeaseError::BackingMismatch);
    }
    let binding = Binding::open(&volume.mount_point, Some(&volume.volume_uuid))
        .map_err(|_| LeaseError::BackingMismatch)?;
    binding.flush().map_err(LeaseError::Io)
}

/// Create a budget-only directory pool. The budget is recorded once and
/// drives admission and whole-idle-slot eviction; nothing enforces it
/// while a build writes.
pub fn init_budget_pool(pool: &Path, budget_bytes: u64) -> Result<PoolInfo, LeaseError> {
    if budget_bytes == 0 {
        return Err(LeaseError::InvalidInput("budget must be positive"));
    }
    let pool = prepare_new_pool(pool)?;
    let _lock = lock_pool(&pool, LockPhase::Initialize)?;
    if pool.join(CONFIG_NAME).symlink_metadata().is_ok() {
        return Err(LeaseError::InvalidInput("pool already initialized"));
    }
    refuse_occupied_init_directory(&pool)?;
    init_budget_pool_locked(&pool, budget_bytes)
}

fn init_budget_pool_locked(pool: &Path, budget_bytes: u64) -> Result<PoolInfo, LeaseError> {
    if pool.join(CONFIG_NAME).symlink_metadata().is_ok() {
        return Err(LeaseError::InvalidInput("pool already initialized"));
    }
    let payload = pool.join(PAYLOAD_NAME);
    ensure_private_dir(&payload)?;
    ensure_private_dir(&payload.join(SLOTS_NAME))?;
    let store_id = random_hex(16)?;
    let config = PoolConfig {
        version: LEASE_VERSION,
        backend: BUDGET_BACKEND_DIRECTORY_V1.to_owned(),
        store_id: store_id.clone(),
        cap_bytes: budget_bytes,
        image_bytes: 0,
        volume: None,
    };
    let ledger = Ledger {
        version: LEDGER_VERSION,
        store_id: store_id.clone(),
        cap_bytes: budget_bytes,
        next_slot: 1,
        next_lease: 1,
        capacity_policy: None,
        next_rank: None,
        holding: Vec::new(),
        slots: Vec::new(),
    };
    write_config(pool, &config)?;
    write_ledger(pool, &ledger)?;
    Ok(PoolInfo {
        version: LEASE_VERSION,
        store_id,
        backend: config.backend,
        cap_bytes: budget_bytes,
        verified_capacity_bytes: 0,
    })
}

/// Take a lease, including the root's cooperative hold. The caller keeps
/// the hold for as long as it uses the root.
pub fn lease(request: LeaseRequest) -> Result<Leased, LeaseError> {
    lease_measured(request)
}

/// [`lease`], with this admission's accounting notes.
#[allow(
    clippy::needless_pass_by_value,
    reason = "Keep the owned request contract shared with lease"
)]
pub fn lease_measured(request: LeaseRequest) -> Result<Leased, LeaseError> {
    until_current(|| lease_once(&request))
}

fn lease_once(request: &LeaseRequest) -> Result<Leased, LeaseError> {
    use super::prelock::{
        discard_unused_pre_lease, prepare_lease, prepare_open, EvictionOrder, LockedOutcome,
        PreLease, MAX_CONCURRENT_RETRIES,
    };
    for _ in 0..MAX_CONCURRENT_RETRIES {
        let pre_open = prepare_open(&request.pool, None);
        let cleanup_storage = pre_open.as_ref().and_then(|pre| pre.storage.clone());
        let eviction_order = pre_open
            .as_ref()
            .map_or_default(|pre| EvictionOrder::observe(pre, BTreeMap::new));
        let mut pre_lease = match pre_open.as_ref() {
            Some(pre) => prepare_lease(request, pre, false, &eviction_order)?,
            None => PreLease::None,
        };
        let outcome = {
            match Pool::open_observed_with_prelock(&request.pool, Phase::Accounting, pre_open, true)
            {
                Ok(LockedOutcome::Done(mut pool)) => {
                    pool.eviction_order = eviction_order;
                    pool.lease_with_prelock(request, &mut pre_lease, true)
                        .and_then(|outcome| pool.finish().map(|()| outcome))
                }
                Ok(LockedOutcome::Retry) => Ok(LockedOutcome::Retry),
                Err(error) => Err(error),
            }
        };
        // PoolLock is guaranteed dropped before releasing any unused hold or
        // discarding any unused pre-created fresh root.
        discard_unused_pre_lease(&request.pool, cleanup_storage.as_ref(), pre_lease);
        match outcome? {
            LockedOutcome::Done(leased) => return Ok(leased),
            LockedOutcome::Retry => {}
        }
    }
    // Exhausted bounded retries: all pre-acquired holds and roots have already
    // been cleaned up outside the pool lock, so the explicit fallback cannot
    // self-contend on its own hold.
    let mut pool = Pool::open_observed_fallback(&request.pool, Phase::Accounting)?;
    let leased = pool.lease(request)?;
    pool.finish()?;
    Ok(leased)
}

/// The pool lock belongs to this prepared attempt. The front door can
/// check and publish its claim before using it, with no gap in the ledger
/// generation. Any admission flock must be taken nonblocking and dropped
/// before calling [`Self::commit`].
pub struct PreparedGrant<'a> {
    pool: &'a mut Pool,
    request: &'a LeaseRequest,
    prepared: &'a mut super::prelock::PreLease,
}

impl PreparedGrant<'_> {
    /// A changed protection check asks the caller to roll back the control
    /// claim and prepare again. The pool releases any stale warm hold
    /// outside its lock before the caller retries within its admission budget.
    ///
    /// `claimed` are the directories the control claim was just renamed into.
    /// They are synced before the grant is published, so no durable grant is
    /// left without its claim. The pool lock is released on return.
    pub fn commit(
        self,
        retries: usize,
        claimed: impl IntoIterator<Item = PathBuf>,
    ) -> Result<Option<Leased>, LeaseError> {
        self.commit_with_eviction_note(retries, claimed).0
    }

    /// Also return the eviction note for an attempt that retired a slot before
    /// refusing the grant or asking the caller to retry.
    pub fn commit_with_eviction_note(
        self,
        retries: usize,
        claimed: impl IntoIterator<Item = PathBuf>,
    ) -> (Result<Option<Leased>, LeaseError>, Option<String>) {
        let allow_retry = retries < super::prelock::MAX_CONCURRENT_RETRIES;
        for directory in claimed {
            self.pool.sync_before_ledger(directory);
        }
        let outcome = self
            .pool
            .lease_with_prelock(self.request, self.prepared, allow_retry);
        let outcome = match outcome {
            Ok(super::prelock::LockedOutcome::Done(leased)) => {
                self.pool.finish().map(|()| Some(leased))
            }
            Ok(super::prelock::LockedOutcome::Retry) | Err(LeaseError::LedgerMoved) => {
                self.pool.finish().map(|()| None)
            }
            Err(error) => Err(error),
        };
        (outcome, self.pool.take_eviction_note())
    }
}

/// Prepare one front-door attempt without admission held. Run the decision
/// with the pool lock held only when the selection view still matches.
/// Size observations are independently verified and published before a
/// claim, then preparation restarts. `None` asks the caller to retry.
pub fn with_current_lease<P, T>(
    pool_root: &Path,
    selection: &LedgerView,
    request: Option<&LeaseRequest>,
    prepare_decision: impl FnOnce() -> P,
    decide: impl FnOnce(P, Option<PreparedGrant<'_>>) -> T,
) -> Result<Option<T>, LeaseError> {
    with_current_lease_prioritizing(
        pool_root,
        selection,
        request,
        BTreeMap::new,
        prepare_decision,
        decide,
    )
}

/// As [`with_current_lease`], with advisory evidence from the front door.
/// The observer returns affinity directories and their recorded checkouts
/// for projects whose known checkouts are all positively absent. It runs
/// before either lock, and only when there is a request and an orphan candidate.
pub fn with_current_lease_prioritizing<P, T>(
    pool_root: &Path,
    selection: &LedgerView,
    request: Option<&LeaseRequest>,
    observe_throwaways: impl FnOnce() -> BTreeMap<PathBuf, PathBuf>,
    prepare_decision: impl FnOnce() -> P,
    decide: impl FnOnce(P, Option<PreparedGrant<'_>>) -> T,
) -> Result<Option<T>, LeaseError> {
    use super::prelock::{
        discard_unused_pre_lease, prepare_lease, prepare_open, EvictionOrder, LockedOutcome,
        PreLease,
    };

    if request.is_some_and(|request| request.pool != pool_root) {
        return Err(LeaseError::InvalidInput(
            "prepared lease belongs to another pool",
        ));
    }
    let pre_open = prepare_open(pool_root, None);
    let cleanup_storage = pre_open.as_ref().and_then(|pre| pre.storage.clone());
    let eviction_order = pre_open
        .as_ref()
        .filter(|_| request.is_some())
        .map_or_default(|pre| EvictionOrder::observe(pre, observe_throwaways));
    let mut prepared = match (request, pre_open.as_ref()) {
        (Some(request), Some(pre)) => prepare_lease(request, pre, true, &eviction_order)?,
        _ => PreLease::None,
    };
    let decision = prepare_decision();
    let outcome = (|| {
        let LockedOutcome::Done(mut pool) =
            Pool::open_observed_with_prelock(pool_root, Phase::Accounting, pre_open, true)?
        else {
            return Ok(None);
        };
        pool.eviction_order = eviction_order;
        let current = pool.ledger_view();
        if selection.store_id != current.store_id
            || selection.backend != current.backend
            || selection.cap_bytes != current.cap_bytes
            || selection.slots != current.slots
        {
            return Ok(None);
        }
        if matches!(prepared, PreLease::RecordSizes(_)) {
            let PreLease::RecordSizes(sizes) = std::mem::replace(&mut prepared, PreLease::None)
            else {
                unreachable!()
            };
            pool.record_prepared_sizes(sizes)?;
            pool.finish()?;
            return Ok(None);
        }
        let decided = decide(
            decision,
            request.map(|request| PreparedGrant {
                pool: &mut pool,
                request,
                prepared: &mut prepared,
            }),
        );
        pool.finish()?;
        Ok(Some(decided))
    })();
    discard_unused_pre_lease(pool_root, cleanup_storage.as_ref(), prepared);
    match outcome {
        // Another writer published while this open reconciled or recorded
        // sizes. The caller prepares again, as for any changed selection.
        Err(LeaseError::LedgerMoved) => Ok(None),
        outcome => outcome,
    }
}

/// A closing generation sampled while an exclusive root fence is kept alive.
pub struct PreparedRelease<'a> {
    config: PoolConfig,
    size: super::prelock::PreparedSize,
    tree: barge::os::TreeSize,
    _hold: Option<&'a barge::Hold>,
}

impl PreparedRelease<'_> {
    /// The size to release this root's Barge hold with, so Barge does not walk
    /// the root again. It is exact only while nothing writes to the root after
    /// the sample.
    #[must_use]
    pub fn release_size(&self) -> barge::ReleaseSize {
        barge::ReleaseSize::Measured(self.tree)
    }

    pub(super) fn record_if_current(
        &self,
        config: &PoolConfig,
        slot: &super::SlotRecord,
        payload: &Path,
    ) -> Option<serde_json::Value> {
        (&self.config == config
            && slot.state == SlotPersistState::Held
            && slot.lease_id == self.size.slot.lease_id
            && self.size.still_current(slot, payload))
        .then(|| self.size.record.clone())
    }
}

/// Sample an exact closing lease with both admission and pool locks free.
/// The caller has confirmed writer closure and retains the command record lock
/// through the return. A supplied hold is the exclusive hold for this lease.
/// Without one, only an available, verified Barge fence or a verified legacy
/// root can be measured. Any incomplete sample leaves the size unknown.
#[must_use]
pub fn prepare_release<'a>(
    pool: &Path,
    lease_id: &str,
    hold: Option<&'a barge::Hold>,
) -> Option<PreparedRelease<'a>> {
    crate::release_trace::phase("release walk", || {
        use super::prelock::{size_root_identity, slot_path_under, PreparedSize};

        let deadline =
            super::Instant::now() + Duration::from_millis(super::RELEASE_WALK_MAX_ELAPSED_MS);
        let opened = Pool::open_passive(pool, deadline).ok()?;
        super::check_control_writer(&opened.root.join(MANAGED_NAME)).ok()?;
        let slot = opened.ledger.slots.iter().find(|slot| {
            slot.state == SlotPersistState::Held
                && slot.lease_id.as_deref() == Some(lease_id)
                && slot.last_lease_id == lease_id
        })?;
        let path =
            slot_path_under(opened.backing.payload_root(), slot.id, slot.dir.as_deref()).ok()?;
        let root_identity = size_root_identity(slot, &path)?;
        let fence = match (slot.root.as_deref(), hold) {
            (Some(root), Some(hold))
                if hold.root_id() == root && hold.mode() == barge::Mode::Exclusive =>
            {
                None
            }
            (Some(root), None) => {
                let fence = crate::storage::try_slot_fence(&path, slot.area_folder(), root)?;
                if fence.identity != root_identity {
                    return None;
                }
                Some(fence)
            }
            (None, None) => None,
            _ => return None,
        };
        let (record, tree) = super::observed_size(slot, &path, deadline)?;
        Some(PreparedRelease {
            config: opened.config.clone(),
            size: PreparedSize {
                slot: slot.clone(),
                root_identity,
                hold: fence,
                record,
            },
            tree,
            _hold: hold,
        })
    })
}

/// Sample and return an exact lease after its writers have closed. The
/// managed caller must have flushed a removable volume after closure and kept
/// the record lock through the return.
pub fn release(pool: &Path, lease_id: &str) -> Result<ReleaseReceipt, LeaseError> {
    let prepared = prepare_release(pool, lease_id, None);
    release_prepared(pool, lease_id, prepared.as_ref())
}

/// Publish an exact return or recovery with a previously fenced sample, using
/// the same closure, flush and record-lock requirements as [`release`]. An
/// absent or stale sample is published as unknown.
pub fn release_prepared(
    pool: &Path,
    lease_id: &str,
    prepared: Option<&PreparedRelease<'_>>,
) -> Result<ReleaseReceipt, LeaseError> {
    release_restoring(pool, lease_id, prepared, None)
}

/// Release a lease and, when `workspace` is given, put it back as the slot's
/// recorded workspace in the same ledger write. A caller that gives an idle
/// slot back unused (the freshness gate refused it) passes the workspace
/// the slot held before the lease, so the ledger never names a checkout that
/// did not build there. Eviction uses the recorded workspace to identify
/// orphaned slots, so a refused try must not overwrite that fact.
pub fn release_restoring(
    pool: &Path,
    lease_id: &str,
    prepared: Option<&PreparedRelease<'_>>,
    workspace: Option<&Path>,
) -> Result<ReleaseReceipt, LeaseError> {
    until_current(|| {
        let mut pool = crate::release_trace::phase("pool open", || {
            Pool::open_for_release(pool, Some(lease_id))
        })?;
        let receipt = pool.release_or_recover(lease_id, prepared, workspace)?;
        pool.finish()?;
        Ok(receipt)
    })
}

/// Recover an exact lease. Admission-path recovery leaves the size unknown
/// so handing back a dead command's slot requires only metadata work.
pub fn recover(pool: &Path, lease_id: &str) -> Result<ReleaseReceipt, LeaseError> {
    release_prepared(pool, lease_id, None)
}

/// Fence a recovery candidate's Barge root before flushing. The caller keeps
/// the command record locked from the candidate read through settlement.
/// A contested hold or changed ledger row is busy. Only a legacy row that
/// has never had a Barge root can return without a hold.
pub fn hold_for_recovery(
    pool: &Path,
    candidate: &LedgerSlot,
) -> Result<Option<barge::Hold>, LeaseError> {
    let opened = Pool::open_passive(
        pool,
        std::time::Instant::now() + Duration::from_millis(ACCOUNTING_MAX_ELAPSED_MS),
    )?;
    let slot = opened
        .slot(candidate.slot_id.parse().map_err(|_| LeaseError::Busy)?)
        .filter(|slot| super::ledger_slot(slot) == *candidate)
        .ok_or(LeaseError::Busy)?;
    let Some(root) = slot.root.as_deref() else {
        return if slot.owned {
            Err(LeaseError::UnknownAccounting)
        } else {
            Ok(None)
        };
    };
    if !slot.owned {
        return Err(LeaseError::UnknownAccounting);
    }
    let storage = crate::storage::Storage::open(&opened.root.join(MANAGED_NAME))
        .map_err(LeaseError::Barge)?;
    let area = super::pool_backing(&opened.root, &opened.config)?
        .existing_pool_area(&storage, slot.area_folder())
        .map_err(LeaseError::Barge)?;
    let hold = area
        .try_hold_once(root, barge::Mode::Exclusive)
        .map_err(|error| LeaseError::Barge(error.to_string()))?
        .ok_or(LeaseError::Busy)?;
    let path = opened.slot_path(slot.id)?;
    if crate::storage::slot_root_identity(&path, slot.area_folder(), root).is_none() {
        return Err(LeaseError::UnknownAccounting);
    }
    Ok(Some(hold))
}

pub fn status(pool: &Path) -> Result<PoolStatus, LeaseError> {
    Ok(Pool::open_passive(
        pool,
        std::time::Instant::now() + Duration::from_millis(ACCOUNTING_MAX_ELAPSED_MS),
    )?
    .accounted(false))
}

/// Pin reasons for known slot paths, without a lock or root inventory.
pub fn pinned_roots(pool: &Path) -> Result<String, LeaseError> {
    let opened = Pool::open_passive(
        pool,
        std::time::Instant::now() + Duration::from_millis(ACCOUNTING_MAX_ELAPSED_MS),
    )?;
    let mut reasons = std::collections::BTreeMap::new();
    let mut unreadable = 0;
    for slot in &opened.ledger.slots {
        let Some(id) = slot.root.as_deref().filter(|_| slot.owned) else {
            continue;
        };
        match crate::storage::slot_pin_reason(&opened.slot_path(slot.id)?, slot.area_folder(), id) {
            Ok(Some(reason)) => *reasons.entry(reason).or_insert(0) += 1,
            Ok(None) => {}
            Err(()) => unreadable += 1,
        }
    }
    let mut line = format!(
        "pinned roots by reason: {}",
        describe_pins(&reasons, usize::MAX)
    );
    if unreadable != 0 {
        let _ = write!(line, " ({unreadable} unreadable)");
    }
    Ok(line)
}

/// Slot IDs of Barge-owned ledger slots whose Barge hold is currently held by
/// another process, read without taking the pool lock, reconciling or walking
/// slot trees.
pub fn barge_held_slots(pool: &Path) -> Result<std::collections::BTreeSet<String>, LeaseError> {
    use std::collections::BTreeSet;
    let opened = Pool::open_passive(
        pool,
        std::time::Instant::now() + Duration::from_millis(ACCOUNTING_MAX_ELAPSED_MS),
    )?;
    let folders: BTreeSet<Option<&str>> = opened
        .ledger
        .slots
        .iter()
        .filter(|slot| slot.owned && slot.root.is_some())
        .map(|slot| slot.area_folder())
        .collect();
    if folders.is_empty() {
        return Ok(BTreeSet::new());
    }
    let storage = crate::storage::Storage::open_read_only(&opened.root.join(MANAGED_NAME))
        .map_err(LeaseError::Barge)?;
    let backing = super::pool_backing(&opened.root, &opened.config)?;
    let mut held_roots = BTreeSet::new();
    for folder in folders {
        let area = backing
            .existing_pool_area(&storage, folder)
            .map_err(LeaseError::Barge)?;
        super::admission_cost::front::count(|sample| sample.inventories += 1);
        let listing = area
            .list_without_bytes()
            .map_err(|error| LeaseError::Barge(error.to_string()))?;
        for root in listing.roots {
            if root.held {
                held_roots.insert(root.id);
            }
        }
    }
    Ok(opened
        .ledger
        .slots
        .iter()
        .filter(|slot| {
            slot.owned
                && slot
                    .root
                    .as_deref()
                    .is_some_and(|root_id| held_roots.contains(root_id))
        })
        .map(|slot| slot.id.to_string())
        .collect())
}

/// Prepare a pool at the front door before leasing. Only pending legacy
/// rows enter the one-time adoption transition.
pub fn prepare_pool(pool: &Path) -> Result<LedgerView, LeaseError> {
    until_current(|| {
        let mut pool = Pool::open_observed(pool, Phase::Adoption)?;
        pool.adopt_legacy_roots()?;
        pool.finish()?;
        Ok(pool.ledger_view())
    })
}

/// Ledger membership without accounting walks; it takes the pool lock
/// and reconciles recorded evictions before returning.
pub fn ledger_view(pool: &Path) -> Result<LedgerView, LeaseError> {
    until_current(|| {
        let mut pool = Pool::open_observed(pool, Phase::Accounting)?;
        pool.finish()?;
        Ok(pool.ledger_view())
    })
}

/// Recorded identity and ledger membership of a pool, read with no lock,
/// no reconciliation, no creation and no write (oxide#128). A directory
/// pool's recorded payload root must still be the private, owner-only
/// directory the backend records; a removable pool's recorded volume is
/// reported as recorded and never probed, so an absent volume still
/// yields its ledger.
///
/// The config and ledger are read atomically each, so one snapshot may
/// straddle a concurrent replacement. A mismatched pair is re-read once;
/// a second mismatch is [`LeaseError::BackingMismatch`] and is never
/// repaired or waited for.
pub fn snapshot(pool: &Path) -> Result<PassiveSnapshot, LeaseError> {
    let root = canonical_existing_dir(pool, true)?;
    refuse_foreign_pool_entries(&root)?;
    refuse_retired_image_pool(&root)?;
    let (config, ledger) = read_consistent_pair(&root)?;
    let paths = BackingPaths::under(&root);
    let (payload, volume) = match config.backend.as_str() {
        BUDGET_BACKEND_DIRECTORY_V1 => (
            open_budget_payload(&root, &paths, &config)?
                .payload_root()
                .to_path_buf(),
            None,
        ),
        VOLUME_BACKEND_APFS_V1 => {
            let volume = recorded_volume(&paths, &config)?;
            let payload = volume.mount_point.join(&volume.payload_dir);
            (payload, Some(volume))
        }
        _ => return Err(LeaseError::BackingMismatch),
    };
    Ok(snapshot_of(&config, &ledger, payload, volume))
}

/// The bounded walker result of a pool, with no lock, no reconciliation
/// and no write (oxide#128). A recorded `Evicting` slot is walked as it
/// stands and makes coverage unknown, because this measurement never
/// finishes its deletion. Uses the existing entry, depth and elapsed
/// bounds.
pub fn measure(pool: &Path) -> Result<MeasuredPool, LeaseError> {
    measure_walks(pool, ACCOUNTING_MAX_ELAPSED_MS)
}

/// [`measure`] with a caller's remaining elapsed bound, clamped to the
/// existing accounting deadline. One `oxide status --measure` gives each
/// pool its share of one cumulative budget; inside a pool the payload and
/// every slot walk draw on that same deadline rather than each starting
/// a fresh bound.
pub fn measure_within(pool: &Path, max_elapsed_ms: u64) -> Result<MeasuredPool, LeaseError> {
    measure_walks(pool, max_elapsed_ms)
}

/// Read-only description of an `apfs-volume-v1` pool from its config and
/// ledger. It takes no lock, creates nothing, writes nothing and runs no
/// reconciliation, so a recorded deletion is reported as it stands. Every
/// write is an atomic rename, so a read sees the files before or after a
/// write. A missing config or ledger is [`LeaseError::NotFound`]; any
/// other refusal is the same shape check [`Pool::open`] makes.
pub fn describe_volume(pool: &Path) -> Result<VolumeDescription, LeaseError> {
    let root = canonical_existing_dir(pool, true)?;
    for name in [CONFIG_NAME, LEDGER_NAME] {
        let path = root.join(name);
        let metadata = path.symlink_metadata();
        match metadata {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(LeaseError::NotFound);
            }
            Err(error) => return Err(io_error(error)),
            Ok(_) => {}
        }
    }
    refuse_foreign_pool_entries(&root)?;
    let paths = BackingPaths::under(&root);
    if paths.image.symlink_metadata().is_ok()
        || paths.receipt.symlink_metadata().is_ok()
        || paths.mount.symlink_metadata().is_ok()
    {
        return Err(LeaseError::BackingMismatch);
    }
    let config = read_config(&root)?;
    if config.version != LEASE_VERSION
        || config.backend != VOLUME_BACKEND_APFS_V1
        || config.cap_bytes == 0
        || config.image_bytes != 0
    {
        return Err(LeaseError::BackingMismatch);
    }
    let volume = config.volume.ok_or(LeaseError::BackingMismatch)?;
    let ledger = read_ledger(&root)?;
    if ledger.store_id != config.store_id
        || ledger.cap_bytes != config.cap_bytes
        || ledger.slots.len() > MAX_SLOTS
    {
        return Err(LeaseError::BackingMismatch);
    }
    let evicting_slot_ids: Vec<String> = ledger
        .slots
        .iter()
        .filter(|slot| slot.state == SlotPersistState::Evicting)
        .map(|slot| slot.id.to_string())
        .collect();
    let evicting_slots = evicting_slot_ids.len();
    Ok(VolumeDescription {
        store_id: config.store_id,
        cap_bytes: config.cap_bytes,
        mount_point: volume.mount_point,
        volume_uuid: volume.volume_uuid,
        payload_dir: volume.payload_dir,
        evicting_slots,
        evicting_slot_ids,
    })
}
