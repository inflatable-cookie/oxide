//! Lease allocation: idle reuse, fresh slot roots, and the admission charges and accounting the reserve reads.

use super::{
    admission_cost, barge_label, canonical_existing_dir, ensure_private_dir, fs,
    legacy_writer_absent, max_barge_label_bytes, prelock, read_ledger, require_holder,
    valid_slot_name, AccountingCoverage, AccountingScan, BTreeMap, Evicted, Instant,
    LeaseEnvironment, LeaseError, LeaseGrant, LeaseRequest, Leased, MetadataExt, Path, PathBuf,
    Phase, Pool, PoolStatus, Profile, SlotOccupancy, SlotPersistState, SlotRecord, SlotStatus,
    UnmeasuredSlot, LEASE_VERSION, MAX_SLOTS, SLOTS_NAME,
};

/// The two sizes one slot walk produces.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct TreeTotals {
    /// File lengths on the slot's own filesystem: Oxide's recorded size.
    logical: u64,
    /// What [`barge::root::tree_bytes`] counts, for Barge's own record.
    allocated: u64,
}

/// Walk a closing slot once for Oxide's ledger record and for the size its
/// Barge hold is released with. `None` unless the walk saw the whole tree.
pub(super) fn observed_size(
    slot: &SlotRecord,
    path: &Path,
    deadline: Instant,
) -> Option<(serde_json::Value, barge::os::TreeSize)> {
    let _sizing = admission_cost::front::span(admission_cost::front::Phase::Sizing);
    let _timing = crate::timing::span(crate::timing::Phase::SlotSizing);
    let (totals, entries) = slot_tree_bytes(path, deadline)?;
    let record = super::sizing::observed_record(slot, totals.logical, entries)?;
    Some((
        record,
        barge::os::TreeSize {
            bytes: totals.allocated,
            approximate: false,
        },
    ))
}

/// Logical and allocated bytes below `path`, read-only, bounded by a deadline: `None` when
/// the walk could not finish or an entry could not be read, so an unknown
/// figure is never reported as a measured one.
fn slot_tree_bytes(path: &Path, deadline: Instant) -> Option<(TreeTotals, u64)> {
    #[cfg(test)]
    crate::storage::observe_pool_walk(crate::storage::PoolWalk::Measure(path.to_path_buf()));

    if Instant::now() >= deadline {
        return None;
    }
    let root = fs::symlink_metadata(path).ok()?;
    let parent = fs::symlink_metadata(path.parent()?).ok()?;
    if !root.is_dir() || !parent.is_dir() || parent.dev() != root.dev() {
        return None;
    }
    admission_cost::walked(1);
    let mut entries = 0_u64;
    let mut files = 0_u64;
    let totals = walk_slot_tree(path, root.dev(), deadline, &mut entries, &mut files);
    admission_cost::counted_walk_entries(entries, files);
    Some((totals?, entries))
}

/// The allocated total follows [`barge::root::tree_bytes`]: every entry that is
/// not a folder or a symlink counts its 512-byte blocks once per name, the root
/// marker included, and a folder on another filesystem counts nothing. The
/// limits here are tighter than Barge's, and hitting one returns `None`.
#[allow(
    unsafe_code,
    clippy::unnecessary_cast,
    clippy::cast_sign_loss,
    reason = "Descriptor-relative directory walk avoids per-entry PathBuf allocations and full-path lstat traversals"
)]
fn walk_slot_tree(
    path: &Path,
    device: u64,
    deadline: Instant,
    entries: &mut u64,
    files: &mut u64,
) -> Option<TreeTotals> {
    use std::ffi::{CStr, CString};
    use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    struct DirStream(*mut libc::DIR);
    impl Drop for DirStream {
        fn drop(&mut self) {
            // SAFETY: `self.0` is a valid non-null `DIR*` returned by `fdopendir`.
            unsafe {
                libc::closedir(self.0);
            }
        }
    }

    fn walk_dir_fd(
        fd: OwnedFd,
        depth: usize,
        device: u64,
        deadline: Instant,
        entries: &mut u64,
        files: &mut u64,
        totals: &mut TreeTotals,
    ) -> Option<()> {
        if Instant::now() >= deadline {
            return None;
        }
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `fd` is an open directory descriptor and `st` is writable.
        if unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: `fstat` succeeded and initialized `st`.
        let st = unsafe { st.assume_init() };
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR || (st.st_dev as u64) != device {
            return None;
        }
        let raw = fd.into_raw_fd();
        // SAFETY: `raw` is an owned directory fd; on failure we close it ourselves.
        let dir_ptr = unsafe { libc::fdopendir(raw) };
        if dir_ptr.is_null() {
            // SAFETY: `fdopendir` failed and did not take ownership of `raw`.
            unsafe {
                libc::close(raw);
            }
            return None;
        }
        let stream = DirStream(dir_ptr);
        // SAFETY: `stream.0` is a valid open `DIR*`.
        let dir_fd = unsafe { libc::dirfd(stream.0) };
        if dir_fd < 0 {
            return None;
        }
        let mut subdirs: Vec<CString> = Vec::new();
        loop {
            // Reset errno before `readdir` to distinguish EOF from error.
            #[cfg(target_os = "macos")]
            // SAFETY: `__error()` returns a valid thread-local errno pointer on macOS.
            unsafe {
                *libc::__error() = 0;
            }
            #[cfg(target_os = "linux")]
            // SAFETY: `__errno_location()` returns a valid thread-local errno pointer on Linux.
            unsafe {
                *libc::__errno_location() = 0;
            }
            // SAFETY: `stream.0` is a valid open `DIR*`.
            let entry = unsafe { libc::readdir(stream.0) };
            if entry.is_null() {
                if std::io::Error::last_os_error().raw_os_error() != Some(0) {
                    return None;
                }
                break;
            }
            // SAFETY: `d_name` is a NUL-terminated C string within the dirent.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            if name == c"." || name == c".." {
                continue;
            }
            if (*entries).trailing_zeros() >= 8 && Instant::now() >= deadline {
                return None;
            }
            if *entries >= crate::inventory::DEFAULT_MAX_ENTRIES {
                return None;
            }
            *entries += 1;
            let mut child_st = std::mem::MaybeUninit::<libc::stat>::uninit();
            // SAFETY: `dir_fd` is valid, `name` is NUL-terminated, `child_st` is writable.
            if unsafe {
                libc::fstatat(
                    dir_fd,
                    name.as_ptr(),
                    child_st.as_mut_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } != 0
            {
                return None;
            }
            // SAFETY: `fstatat` succeeded and initialized `child_st`.
            let child_st = unsafe { child_st.assume_init() };
            let kind = child_st.st_mode & libc::S_IFMT;
            if kind == libc::S_IFLNK {
                continue;
            }
            if kind != libc::S_IFDIR {
                let blocks = u64::try_from(child_st.st_blocks).unwrap_or(0);
                totals.allocated = totals.allocated.saturating_add(blocks.saturating_mul(512));
            }
            if (child_st.st_dev as u64) != device {
                continue;
            }
            if kind == libc::S_IFDIR {
                if depth >= crate::inventory::DEFAULT_MAX_DEPTH {
                    return None;
                }
                subdirs.push(name.to_owned());
            } else {
                *files = files.saturating_add(1);
                let len = u64::try_from(child_st.st_size).unwrap_or(0);
                totals.logical = totals.logical.saturating_add(len);
            }
        }
        let open_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        for name in subdirs {
            // SAFETY: `dir_fd` is valid and `name` is NUL-terminated.
            let child_raw = unsafe { libc::openat(dir_fd, name.as_ptr(), open_flags) };
            if child_raw < 0 {
                return None;
            }
            // SAFETY: `child_raw` is a newly opened owned file descriptor.
            let child_fd = unsafe { OwnedFd::from_raw_fd(child_raw) };
            walk_dir_fd(
                child_fd,
                depth + 1,
                device,
                deadline,
                entries,
                files,
                totals,
            )?;
        }
        Some(())
    }

    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let open_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `c_path` is a valid NUL-terminated path and `open_flags` are valid flags.
    let raw = unsafe { libc::open(c_path.as_ptr(), open_flags) };
    if raw < 0 {
        return None;
    }
    // SAFETY: `raw` is a newly opened owned file descriptor.
    let root_fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut totals = TreeTotals::default();
    walk_dir_fd(root_fd, 0, device, deadline, entries, files, &mut totals)?;
    (Instant::now() < deadline).then_some(totals)
}

/// Coverage for a complete logical observation, or an unknown figure.
fn barge_scan(bytes: Option<u64>) -> AccountingScan {
    AccountingScan {
        coverage: if bytes.is_some() {
            AccountingCoverage::Complete
        } else {
            AccountingCoverage::Unknown
        },
        gaps: Vec::new(),
        vanished: 0,
        entries_visited: u64::from(bytes.is_some()),
        elapsed_ms: 0,
        max_entries: 0,
        max_depth: 0,
        max_elapsed_ms: 0,
    }
}

/// The occupancy a ledger row reports.
pub(super) fn occupancy(slot: &SlotRecord) -> SlotOccupancy {
    match slot.state {
        SlotPersistState::Held => SlotOccupancy::Held,
        SlotPersistState::Idle => SlotOccupancy::Idle,
        SlotPersistState::Evicting => SlotOccupancy::Abandoned,
    }
}

pub(super) fn describe_pins(pins: &BTreeMap<String, usize>, limit: usize) -> String {
    if pins.is_empty() {
        return "none".to_owned();
    }
    let mut reasons: Vec<_> = pins
        .iter()
        .take(limit)
        .map(|(reason, count)| format!("{count} \"{reason}\""))
        .collect();
    if pins.len() > limit {
        reasons.push(format!("{} more reasons", pins.len() - limit));
    }
    reasons.join(", ")
}

#[cfg(test)]
pub(in crate::lease) fn check_ample_reserve(pool: &Path, account: &Path) -> Result<(), LeaseError> {
    use crate::storage::{PoolBacking, PoolStorage, Storage};
    use std::sync::Arc;
    const UUID: &str = "01234567-89ab-cdef-0123-456789abcdef";
    const RESERVE: u64 = 4 << 20;
    let storage = Storage::open_with(
        account.to_path_buf(),
        Arc::new(barge::FakeOs::with_volume(
            pool.to_path_buf(),
            UUID,
            RESERVE + 1,
        )),
        Arc::new(barge::ManualClock::new(1_000)),
    )
    .unwrap();
    let mut opened = Pool::open_observed(pool, Phase::Reserve)?;
    opened.storage = Some(
        PoolStorage::from_storage(
            storage,
            &PoolBacking::volume(pool, UUID, "payload", 8 << 20, RESERVE, RESERVE / 2),
        )
        .unwrap(),
    );
    opened.evict_for_reserve(None)
}

/// Real observed bytes and soft-budget unmeasured reserves for one admission.
struct AdmissionCharges {
    observed: BTreeMap<u64, u64>,
    unmeasured_reserve: BTreeMap<u64, u64>,
    unmeasured: Vec<UnmeasuredSlot>,
}

/// Result of probing idle compatible owned slots for a `(project, profile)` pair.
enum IdleCompatible {
    Ready {
        slot_id: u64,
        incarnation: u64,
        hold: Box<barge::Hold>,
    },
    BargeHeld(u64),
    None,
}

impl Pool {
    pub(super) fn lease(&mut self, request: &LeaseRequest) -> Result<Leased, LeaseError> {
        self.pending_hold = None;
        let mut leased = self.lease_inner(request)?;
        leased.hold = self.pending_hold.take();
        self.attach_eviction_notes(&mut leased);
        Ok(leased)
    }

    /// Commit a lease using out-of-lock preparation (`pre_lease`), re-checking
    /// every ledger and protection invariant under the pool lock. On concurrent
    /// change, leaves any unused hold or fresh root in `pre_lease` so the
    /// caller drops the pool lock before releasing or discarding it.
    pub(super) fn lease_with_prelock(
        &mut self,
        request: &LeaseRequest,
        pre_lease: &mut prelock::PreLease,
        allow_retry: bool,
    ) -> Result<prelock::LockedOutcome<Leased>, LeaseError> {
        self.pending_hold = None;
        if let Some(budget) = request.budget_bytes {
            if budget == 0 {
                return Err(LeaseError::InvalidInput("budget must be positive"));
            }
            self.budget = budget;
        }
        if let (Some(storage), Some(reserve)) = (self.storage.as_ref(), request.reserve_bytes) {
            admission_cost::in_phase(Phase::Reserve, || storage.set_reserve(reserve))
                .map_err(LeaseError::Barge)?;
        }
        let project = canonical_existing_dir(&request.project, false)?;
        let workspace = canonical_existing_dir(&request.workspace, false)?;
        require_holder(&request.holder)?;
        if let Some(existing) = self.find_holder_lease(&request.holder) {
            if existing.state == SlotPersistState::Held {
                return Err(LeaseError::Busy);
            }
        }
        if let Some(held) = self
            .ledger
            .slots
            .iter()
            .find(|slot| {
                slot.state == SlotPersistState::Held
                    && slot.project == project
                    && slot.profile == request.profile
            })
            .cloned()
        {
            if !held.owned {
                return Err(LeaseError::LegacyWriterUnverified(held.id));
            }
            if held.holder != request.holder {
                return Err(LeaseError::Busy);
            }
        }

        let prepared = std::mem::replace(pre_lease, prelock::PreLease::None);
        match prepared {
            prelock::PreLease::RecordSizes(sizes) => {
                self.record_prepared_sizes(sizes)?;
                Ok(prelock::LockedOutcome::Retry)
            }
            prelock::PreLease::Warm {
                slot_id,
                incarnation,
                root_id,
                hold,
            } => {
                let still_matches = self.slot(slot_id).is_some_and(|slot| {
                    slot.is_idle()
                        && slot.owned
                        && slot.incarnation == incarnation
                        && slot.root.as_deref() == Some(root_id.as_str())
                        && slot.project == project
                        && slot.profile == request.profile
                });
                if !still_matches {
                    if allow_retry {
                        *pre_lease = prelock::PreLease::Warm {
                            slot_id,
                            incarnation,
                            root_id,
                            hold,
                        };
                        return Ok(prelock::LockedOutcome::Retry);
                    }
                    self.deferred_hold_drops.push(hold);
                    // Unwind the claim before probing again. Pool::drop
                    // releases this stale hold after releasing the pool lock.
                    return Ok(prelock::LockedOutcome::Retry);
                }
                if self
                    .storage
                    .as_ref()
                    .is_some_and(crate::storage::PoolStorage::is_removable)
                {
                    if let Err(error) = admission_cost::in_phase(Phase::Reserve, || {
                        self.evict_for_reserve(Some(slot_id))
                    }) {
                        *pre_lease = prelock::PreLease::Warm {
                            slot_id,
                            incarnation,
                            root_id,
                            hold,
                        };
                        return Err(error);
                    }
                }
                let (grant, previous_workspace) = match self.take_idle_with_hold(
                    slot_id,
                    incarnation,
                    hold,
                    project,
                    workspace,
                    request,
                ) {
                    Ok(taken) => taken,
                    Err(error) => {
                        if let Some(hold) = self.pending_hold.take() {
                            *pre_lease = prelock::PreLease::Warm {
                                slot_id,
                                incarnation,
                                root_id,
                                hold,
                            };
                        }
                        return Err(error);
                    }
                };
                let mut leased = Leased {
                    grant,
                    hold: self.pending_hold.take(),
                    measured: None,
                    admission_note: None,
                    unmeasured: Vec::new(),
                    previous_workspace: Some(previous_workspace),
                };
                self.attach_eviction_notes(&mut leased);
                Ok(prelock::LockedOutcome::Done(leased))
            }
            prelock::PreLease::BargeHeld { slot_id, checked } => {
                let same_candidates = self
                    .ledger
                    .slots
                    .iter()
                    .filter(|slot| {
                        slot.is_idle()
                            && slot.owned
                            && slot.project == project
                            && slot.profile == request.profile
                            && slot.root.is_some()
                    })
                    .all(|slot| checked.contains(&(slot.id, slot.incarnation)))
                    && self.slot(slot_id).is_some_and(|slot| {
                        slot.is_idle()
                            && slot.owned
                            && slot.project == project
                            && slot.profile == request.profile
                            && slot.root.is_some()
                    });
                let still_held = same_candidates
                    && self.slot(slot_id).is_some_and(|slot| {
                        slot.root.as_deref().is_some_and(|root_id| {
                            self.slot_path(slot_id).ok().is_none_or(|path| {
                                !matches!(
                                    crate::storage::slot_hold_is_locked(&path, root_id),
                                    Ok(false)
                                )
                            })
                        })
                    });
                if still_held {
                    return Err(LeaseError::BargeHeld(slot_id));
                }
                if allow_retry {
                    return Ok(prelock::LockedOutcome::Retry);
                }
                let mut leased = self.lease_inner(request)?;
                leased.hold = self.pending_hold.take();
                self.attach_eviction_notes(&mut leased);
                Ok(prelock::LockedOutcome::Done(leased))
            }
            prelock::PreLease::CeilingRefusal {
                diagnosis,
                snapshot,
            } => {
                let has_compatible_idle = self.ledger.slots.iter().any(|slot| {
                    slot.is_idle() && slot.project == project && slot.profile == request.profile
                });
                let oldest_became_evictable = self
                    .ledger
                    .slots
                    .iter()
                    .filter(|slot| slot.is_idle() && slot.owned && slot.root.is_some())
                    .min_by_key(|slot| (slot.rank, slot.id))
                    .is_some_and(|slot| {
                        slot.root.as_deref().is_some_and(|root_id| {
                            self.slot_path(slot.id).is_ok_and(|path| {
                                crate::storage::slot_is_unprotected(
                                    &path,
                                    slot.area_folder(),
                                    root_id,
                                )
                            })
                        })
                    });
                let unchanged = !has_compatible_idle
                    && !oldest_became_evictable
                    && self.ledger.slots.len() >= MAX_SLOTS
                    && self.ledger.slots.len() == snapshot.len()
                    && self.ledger.slots.iter().zip(snapshot.iter()).all(
                        |(slot, (id, inc, state))| {
                            slot.id == *id && slot.incarnation == *inc && slot.state == *state
                        },
                    );
                if unchanged {
                    if self
                        .storage
                        .as_ref()
                        .is_some_and(crate::storage::PoolStorage::is_removable)
                    {
                        admission_cost::in_phase(Phase::Reserve, || self.evict_for_reserve(None))?;
                        if self.ledger.slots.len() < MAX_SLOTS {
                            return Ok(if allow_retry {
                                prelock::LockedOutcome::Retry
                            } else {
                                let mut leased = self.lease_inner(request)?;
                                leased.hold = self.pending_hold.take();
                                self.attach_eviction_notes(&mut leased);
                                prelock::LockedOutcome::Done(leased)
                            });
                        }
                    }
                    return Err(LeaseError::SlotCeiling(diagnosis));
                }
                if allow_retry {
                    return Ok(prelock::LockedOutcome::Retry);
                }
                let mut leased = self.lease_inner(request)?;
                leased.hold = self.pending_hold.take();
                self.attach_eviction_notes(&mut leased);
                Ok(prelock::LockedOutcome::Done(leased))
            }
            prelock::PreLease::Fresh {
                root,
                hold,
                ceiling_victim,
                partial_bytes,
            } => {
                let has_compatible_owned = self.ledger.slots.iter().any(|slot| {
                    slot.is_idle()
                        && slot.owned
                        && slot.project == project
                        && slot.profile == request.profile
                        && slot.root.is_some()
                });
                if has_compatible_owned {
                    *pre_lease = prelock::PreLease::Fresh {
                        root,
                        hold,
                        ceiling_victim,
                        partial_bytes,
                    };
                    if allow_retry {
                        return Ok(prelock::LockedOutcome::Retry);
                    }
                    let mut leased = self.lease_inner(request)?;
                    leased.hold = self.pending_hold.take();
                    self.attach_eviction_notes(&mut leased);
                    return Ok(prelock::LockedOutcome::Done(leased));
                }
                if let Some(legacy) = self.ledger.slots.iter().find(|slot| {
                    slot.is_idle()
                        && !slot.owned
                        && !slot.adoption_refused
                        && slot.project == project
                        && slot.profile == request.profile
                }) {
                    *pre_lease = prelock::PreLease::Fresh {
                        root,
                        hold,
                        ceiling_victim,
                        partial_bytes,
                    };
                    return Err(if legacy_writer_absent(&legacy.holder) {
                        LeaseError::LegacyAdoptionPending(legacy.id)
                    } else {
                        LeaseError::LegacyWriterUnverified(legacy.id)
                    });
                }
                if self
                    .storage
                    .as_ref()
                    .is_some_and(crate::storage::PoolStorage::is_removable)
                {
                    if let Err(error) =
                        admission_cost::in_phase(Phase::Reserve, || self.evict_for_reserve(None))
                    {
                        *pre_lease = prelock::PreLease::Fresh {
                            root,
                            hold,
                            ceiling_victim,
                            partial_bytes,
                        };
                        return Err(error);
                    }
                }
                if let Err(error) = self
                    .ensure_capacity_policy()
                    .and_then(|()| self.next_rank().map(|_| ()))
                {
                    *pre_lease = prelock::PreLease::Fresh {
                        root,
                        hold,
                        ceiling_victim,
                        partial_bytes,
                    };
                    return Err(error);
                }
                self.allocate_with_prelock(
                    project,
                    workspace,
                    request,
                    root,
                    hold,
                    ceiling_victim,
                    partial_bytes,
                    pre_lease,
                    allow_retry,
                )
            }
            prelock::PreLease::None => {
                let mut leased = self.lease_inner(request)?;
                leased.hold = self.pending_hold.take();
                self.attach_eviction_notes(&mut leased);
                Ok(prelock::LockedOutcome::Done(leased))
            }
        }
    }

    pub(super) fn record_prepared_sizes(
        &mut self,
        mut sizes: BTreeMap<u64, prelock::PreparedSize>,
    ) -> Result<(), LeaseError> {
        // Keep exclusive custody until the ledger write. The next pass
        // starts after releasing these holds so they cannot mask a victim.
        self.deferred_fences
            .extend(sizes.values_mut().filter_map(|size| size.hold.take()));
        self.commit_prepared_sizes(sizes)
    }

    fn attach_eviction_notes(&mut self, leased: &mut Leased) {
        if !self.eviction_notes.is_empty() {
            let note = self.eviction_notes.join("; ");
            leased.admission_note = Some(match leased.admission_note.take() {
                Some(existing) => format!("{existing}; {note}"),
                None => note,
            });
        }
    }

    fn lease_inner(&mut self, request: &LeaseRequest) -> Result<Leased, LeaseError> {
        if let Some(budget) = request.budget_bytes {
            if budget == 0 {
                return Err(LeaseError::InvalidInput("budget must be positive"));
            }
            self.budget = budget;
        }
        if let (Some(storage), Some(reserve)) = (self.storage.as_ref(), request.reserve_bytes) {
            admission_cost::in_phase(Phase::Reserve, || storage.set_reserve(reserve))
                .map_err(LeaseError::Barge)?;
        }
        let project = canonical_existing_dir(&request.project, false)?;
        let workspace = canonical_existing_dir(&request.workspace, false)?;
        require_holder(&request.holder)?;
        if let Some(existing) = self.find_holder_lease(&request.holder) {
            if existing.state == SlotPersistState::Held {
                // The same holder already owns this generation. A second grant
                // would carry no hold of its own, so it could outlive the
                // original holder and leave the root unprotected; refuse it and
                // let the caller finish its existing lease first.
                return Err(LeaseError::Busy);
            }
        }
        if let Some(held) = self
            .ledger
            .slots
            .iter()
            .find(|slot| {
                slot.state == SlotPersistState::Held
                    && slot.project == project
                    && slot.profile == request.profile
            })
            .cloned()
        {
            if !held.owned {
                return Err(LeaseError::LegacyWriterUnverified(held.id));
            }
            if held.holder != request.holder {
                return Err(LeaseError::Busy);
            }
        }
        let candidate = self.takeable_idle_compatible(&project, request.profile)?;
        if matches!(candidate, IdleCompatible::None) {
            if let Some(legacy) = self.ledger.slots.iter().find(|slot| {
                slot.is_idle()
                    && !slot.owned
                    && !slot.adoption_refused
                    && slot.project == project
                    && slot.profile == request.profile
            }) {
                return Err(if legacy_writer_absent(&legacy.holder) {
                    LeaseError::LegacyAdoptionPending(legacy.id)
                } else {
                    LeaseError::LegacyWriterUnverified(legacy.id)
                });
            }
        }
        let reuse_id = match &candidate {
            IdleCompatible::Ready { slot_id, .. } => Some(*slot_id),
            IdleCompatible::BargeHeld(slot_id) => return Err(LeaseError::BargeHeld(*slot_id)),
            IdleCompatible::None => None,
        };
        if self
            .storage
            .as_ref()
            .is_some_and(crate::storage::PoolStorage::is_removable)
        {
            admission_cost::in_phase(Phase::Reserve, || self.evict_for_reserve(reuse_id))?;
        }
        if let IdleCompatible::Ready {
            slot_id,
            incarnation,
            hold,
        } = candidate
        {
            let (grant, previous_workspace) =
                self.take_idle_with_hold(slot_id, incarnation, *hold, project, workspace, request)?;
            return Ok(Leased {
                grant,
                hold: None,
                measured: None,
                admission_note: None,
                unmeasured: Vec::new(),
                previous_workspace: Some(previous_workspace),
            });
        }
        self.ensure_capacity_policy()?;
        self.next_rank()?;
        let (grant, unmeasured) = self.allocate(project, workspace, request)?;
        Ok(Leased {
            grant,
            hold: None,
            measured: None,
            admission_note: self.admission_note.take(),
            unmeasured,
            previous_workspace: None,
        })
    }

    /// Find an idle compatible owned slot whose Barge hold is not currently held
    /// by another process, skipping any Barge-held slots so a lingering child's
    /// inherited hold does not mask a reusable sibling slot.
    fn takeable_idle_compatible(
        &self,
        project: &Path,
        profile: Profile,
    ) -> Result<IdleCompatible, LeaseError> {
        Ok(
            match prelock::takeable_idle_compatible_out_of_lock(
                self.storage.as_ref(),
                &self.ledger,
                project,
                profile,
            )? {
                prelock::PreIdleCompatible::Ready {
                    slot_id,
                    incarnation,
                    hold,
                    ..
                } => IdleCompatible::Ready {
                    slot_id,
                    incarnation,
                    hold: Box::new(hold),
                },
                prelock::PreIdleCompatible::BargeHeld { slot_id, .. } => {
                    IdleCompatible::BargeHeld(slot_id)
                }
                prelock::PreIdleCompatible::None => IdleCompatible::None,
            },
        )
    }

    fn take_idle_with_hold(
        &mut self,
        slot_id: u64,
        incarnation: u64,
        hold: barge::Hold,
        project: PathBuf,
        workspace: PathBuf,
        request: &LeaseRequest,
    ) -> Result<(LeaseGrant, PathBuf), LeaseError> {
        self.pending_hold = Some(hold);
        let lease_id = self.mint_lease_id(slot_id, incarnation)?;
        let previous_workspace = {
            let slot = self
                .slot_mut(slot_id)
                .ok_or(LeaseError::UnknownAccounting)?;
            if slot.state != SlotPersistState::Idle {
                return Err(LeaseError::Busy);
            }
            slot.state = SlotPersistState::Held;
            slot.project = project;
            let previous_workspace = std::mem::replace(&mut slot.workspace, workspace);
            slot.holder.clone_from(&request.holder);
            slot.lease_id = Some(lease_id.clone());
            slot.last_lease_id = lease_id;
            // A held slot never borrows or keeps an idle observation, and it
            // never keeps a rename intent from its idle generation.
            slot.recorded = None;
            slot.hold_intent = None;
            previous_workspace
        };
        self.stamp_rank(slot_id)?;
        self.persist_revised()?;
        let slot = self.slot(slot_id).ok_or(LeaseError::UnknownAccounting)?;
        Ok((self.grant_from(slot, true)?, previous_workspace))
    }

    #[allow(clippy::too_many_arguments)]
    #[allow(
        clippy::needless_pass_by_value,
        reason = "Allocation owns the preflight replacement candidate for the transaction"
    )]
    fn allocate_with_prelock(
        &mut self,
        project: PathBuf,
        workspace: PathBuf,
        request: &LeaseRequest,
        root: barge::Root,
        hold: barge::Hold,
        ceiling_victim: Option<prelock::VictimCandidate>,
        mut partial_bytes: BTreeMap<u64, prelock::PreparedPartial>,
        pre_lease: &mut prelock::PreLease,
        allow_retry: bool,
    ) -> Result<prelock::LockedOutcome<Leased>, LeaseError> {
        let mut stash = Some((root, hold));
        let restore =
            |pre_lease: &mut prelock::PreLease,
             stash: &mut Option<(barge::Root, barge::Hold)>,
             partial: &mut BTreeMap<u64, prelock::PreparedPartial>| {
                if let Some((root, hold)) = stash.take() {
                    *pre_lease = prelock::PreLease::Fresh {
                        root,
                        hold,
                        ceiling_victim: None,
                        partial_bytes: std::mem::take(partial),
                    };
                }
            };
        if let Some(victim) = request.replace_slot {
            match self.retire_idle_slot(victim) {
                Ok(kept) => self.note_eviction(kept),
                Err(error) => {
                    restore(pre_lease, &mut stash, &mut partial_bytes);
                    return Err(error);
                }
            }
        }
        if self.ledger.slots.len() >= MAX_SLOTS {
            match admission_cost::in_phase(Phase::Eviction, || {
                self.make_slot_room_with_prelock(ceiling_victim.as_ref(), allow_retry)
            }) {
                Ok(prelock::LockedOutcome::Done(())) => {}
                Ok(prelock::LockedOutcome::Retry) => {
                    restore(pre_lease, &mut stash, &mut partial_bytes);
                    return Ok(prelock::LockedOutcome::Retry);
                }
                Err(error) => {
                    restore(pre_lease, &mut stash, &mut partial_bytes);
                    return Err(error);
                }
            }
        }
        if allow_retry
            && partial_bytes.iter().any(|(id, obs)| {
                self.slot(*id)
                    .is_some_and(|slot| !obs.still_current(slot, self.backing.payload_root()))
            })
        {
            restore(pre_lease, &mut stash, &mut partial_bytes);
            return Ok(prelock::LockedOutcome::Retry);
        }
        let charges = self.admission_charges(&partial_bytes);
        if let Err(error) = self.evict_for_budget(&charges) {
            restore(pre_lease, &mut stash, &mut partial_bytes);
            return Err(error);
        }
        let unmeasured = charges.unmeasured;
        let slot_id = self.ledger.next_slot;
        if slot_id == 0 {
            restore(pre_lease, &mut stash, &mut partial_bytes);
            return Err(LeaseError::UnknownAccounting);
        }
        let incarnation = 1_u64;
        let lease_id = match self.mint_lease_id(slot_id, incarnation) {
            Ok(id) => id,
            Err(error) => {
                restore(pre_lease, &mut stash, &mut partial_bytes);
                return Err(error);
            }
        };
        if let Some(layout) = &request.layout {
            if !valid_slot_name(&layout.profile) {
                restore(pre_lease, &mut stash, &mut partial_bytes);
                return Err(LeaseError::InvalidInput("invalid slot profile name"));
            }
        }
        // Keep partial observations fenced through the ledger commit.
        self.deferred_fences
            .extend(partial_bytes.values_mut().filter_map(|obs| obs.hold.take()));
        let (root, hold) = stash.take().expect("fresh root stashed before commit");
        let root_id = Some(root.id.clone());
        let dir = Some(root.folder.clone());
        self.ledger.slots.push(SlotRecord {
            id: slot_id,
            incarnation,
            state: SlotPersistState::Held,
            project,
            workspace,
            profile: request.profile,
            holder: request.holder.clone(),
            lease_id: Some(lease_id.clone()),
            last_lease_id: lease_id,
            dir,
            root: root_id,
            owned: true,
            adoption_refused: false,
            rank: 0,
            recorded: None,
            capture: None,
            hold_intent: None,
        });
        let record = (|| -> Result<(), LeaseError> {
            self.ledger.next_slot = slot_id.checked_add(1).ok_or(LeaseError::LedgerExhausted)?;
            self.stamp_rank(slot_id)?;
            self.persist_revised()
        })();
        if let Err(error) = record {
            // Put the unused fresh root back so it is discarded AFTER the pool
            // lock drops (checked against the durable ledger).
            *pre_lease = prelock::PreLease::Fresh {
                root,
                hold,
                ceiling_victim: None,
                partial_bytes: BTreeMap::new(),
            };
            return Err(error);
        }
        let slot = self.slot(slot_id).ok_or(LeaseError::UnknownAccounting)?;
        let grant = self.grant_from(slot, false)?;
        let mut leased = Leased {
            grant,
            hold: Some(hold),
            measured: None,
            admission_note: self.admission_note.take(),
            unmeasured,
            previous_workspace: None,
        };
        self.attach_eviction_notes(&mut leased);
        Ok(prelock::LockedOutcome::Done(leased))
    }

    pub(super) fn allocate(
        &mut self,
        project: PathBuf,
        workspace: PathBuf,
        request: &LeaseRequest,
    ) -> Result<(LeaseGrant, Vec<UnmeasuredSlot>), LeaseError> {
        if let Some(victim) = request.replace_slot {
            // A committed rename whose trash copy stayed is progress, and the
            // grant reports what it kept instead of dropping the note
            // (oxide#337).
            let kept = self.retire_idle_slot(victim)?;
            self.note_eviction(kept);
        }
        // Count eviction is independent of the byte budget.
        if self.ledger.slots.len() >= MAX_SLOTS {
            admission_cost::in_phase(Phase::Eviction, || self.make_slot_room())?;
        }
        let charges = self.admission_charges(&BTreeMap::new());
        self.evict_for_budget(&charges)?;
        let unmeasured = charges.unmeasured;
        let slot_id = self.ledger.next_slot;
        if slot_id == 0 {
            return Err(LeaseError::UnknownAccounting);
        }
        let incarnation = 1_u64;
        let lease_id = self.mint_lease_id(slot_id, incarnation)?;
        if let Some(layout) = &request.layout {
            if !valid_slot_name(&layout.profile) {
                return Err(LeaseError::InvalidInput("invalid slot profile name"));
            }
        }
        // A new slot is a Barge root: the library mints the id and path,
        // writes the ownership marker and gives us the cooperative hold that
        // keeps the root through the command. Every mutating open has a
        // storage authority; one that does not cannot allocate.
        let storage = self.storage.clone().ok_or(LeaseError::UnknownAccounting)?;
        let slots_dir = self.backing.payload_root().join(SLOTS_NAME);
        let budget = max_barge_label_bytes(&slots_dir);
        let root = storage
            .create(&barge_label(request.layout.as_ref(), budget))
            .map_err(LeaseError::Barge)?;
        // From here on this is a marked Barge root with no ledger row. A
        // failure before the row is durable drops the hold and evicts the
        // fresh id again, so no marked root is ever left behind.
        if let Err(error) = self.prepare_fresh_root(&storage, &root) {
            self.discard_unrecorded_root(&storage, &root.id);
            return Err(error);
        }
        let root_id = Some(root.id.clone());
        let dir = Some(root.folder);
        self.ledger.slots.push(SlotRecord {
            id: slot_id,
            incarnation,
            state: SlotPersistState::Held,
            project,
            workspace,
            profile: request.profile,
            holder: request.holder.clone(),
            lease_id: Some(lease_id.clone()),
            last_lease_id: lease_id,
            dir,
            root: root_id.clone(),
            owned: true,
            adoption_refused: false,
            rank: 0,
            recorded: None,
            capture: None,
            hold_intent: None,
        });
        let record = (|| -> Result<(), LeaseError> {
            self.ledger.next_slot = slot_id.checked_add(1).ok_or(LeaseError::LedgerExhausted)?;
            self.stamp_rank(slot_id)?;
            self.persist_revised()
        })();
        if let Err(error) = record {
            // The row never became durable, so the fresh root has none: evict it
            // rather than leave a marked root no ledger names.
            if let (Some(storage), Some(root)) = (self.storage.clone(), root_id.clone()) {
                self.discard_unrecorded_root(&storage, &root);
            }
            return Err(error);
        }
        let slot = self.slot(slot_id).ok_or(LeaseError::UnknownAccounting)?;
        let grant = self.grant_from(slot, false)?;
        Ok((grant, unmeasured))
    }

    /// Finish a fresh root: its build directory exists and this admission holds
    /// it for the life of the command.
    fn prepare_fresh_root(
        &mut self,
        storage: &crate::storage::PoolStorage,
        root: &barge::Root,
    ) -> Result<(), LeaseError> {
        ensure_private_dir(&root.path.join("build"))?;
        let hold = storage.hold(&root.id).map_err(LeaseError::Barge)?;
        self.pending_hold = Some(hold);
        Ok(())
    }

    /// Drop a root this admission created but could not record. The hold this
    /// admission took is released first, and the root is evicted only when the
    /// durable ledger does not name it: a root that may be recorded is kept,
    /// because deleting it would strand a live row.
    fn discard_unrecorded_root(&mut self, storage: &crate::storage::PoolStorage, root: &str) {
        self.pending_hold = None;
        let recorded = match read_ledger(&self.root) {
            Ok(ledger) => ledger
                .slots
                .iter()
                .any(|slot| slot.root.as_deref() == Some(root)),
            Err(_) => true,
        };
        if !recorded {
            // The same pool-area eviction the other paths use, so the admission
            // cost observation counts this root's deletion walk.
            let _ = storage.evict_in(None, root);
        }
    }

    fn grant_from(&self, slot: &SlotRecord, reused_slot: bool) -> Result<LeaseGrant, LeaseError> {
        let lease_id = slot.lease_id.clone().ok_or(LeaseError::UnknownAccounting)?;
        let build = self.slot_path(slot.id)?.join("build");
        Ok(LeaseGrant {
            version: LEASE_VERSION,
            lease_id,
            store_id: self.config.store_id.clone(),
            slot_id: slot.id.to_string(),
            incarnation: slot.incarnation.to_string(),
            project: slot.project.clone(),
            workspace: slot.workspace.clone(),
            profile: slot.profile,
            holder: slot.holder.clone(),
            state: SlotOccupancy::Held,
            reused_slot,
            env: LeaseEnvironment {
                cargo_build_build_dir: build,
                cargo_target_dir: slot.workspace.join("target"),
            },
        })
    }

    fn commit_prepared_sizes(
        &mut self,
        mut sizes: BTreeMap<u64, prelock::PreparedSize>,
    ) -> Result<(), LeaseError> {
        let mut changed = false;
        for slot in &mut self.ledger.slots {
            if !slot.is_idle() || slot.recorded_size().is_some() {
                continue;
            }
            let Some(sample) = sizes.remove(&slot.id) else {
                continue;
            };
            if !sample.still_current(slot, self.backing.payload_root()) {
                // This locked pass will retry without persisting the batch.
                return Ok(());
            }
            slot.recorded = Some(sample.record);
            changed = true;
        }
        if changed {
            self.persist_revised()?;
        }
        Ok(())
    }

    /// Charge the ledger after count evictions.
    ///
    /// Accounting separates real observed bytes from soft-budget reserves:
    /// - `observed`: recorded logical bytes for measured slots, real bytes
    ///   already counted by a partial resumable walk for partially-walked idle
    ///   slots, and `0` for unwalked slots. Only `observed` bytes can trigger
    ///   byte-pressure eviction of measured idle slots; no slot is ever evicted
    ///   on a guessed size.
    /// - `unmeasured_reserve`: a soft-budget admission reserve added on top of
    ///   `observed` during the post-eviction headroom check. It is a soft
    ///   admission policy (not a physical upper bound on unreadable directories;
    ///   real free-space safety comes from the host-reserve watchdog and the
    ///   filesystem). Unmeasured idle slots reserve `max(max_measured, budget /
    ///   12, 1)` on top of their real partial bytes; held in-progress slots
    ///   reserve `max(max_measured, 1)`.
    fn admission_charges(
        &self,
        partial_bytes: &BTreeMap<u64, prelock::PreparedPartial>,
    ) -> AdmissionCharges {
        const UNMEASURED_IDLE_RESERVE_DIVISOR: u64 = 12;
        let mut observed = BTreeMap::new();
        let mut missing = Vec::new();
        let mut max_measured = 0_u64;
        for slot in &self.ledger.slots {
            if let Some(record) = slot.recorded_size() {
                observed.insert(slot.id, record.logical_bytes);
                max_measured = max_measured.max(record.logical_bytes);
            } else {
                let partial = if slot.is_idle() {
                    partial_bytes
                        .get(&slot.id)
                        .filter(|obs| obs.still_current(slot, self.backing.payload_root()))
                        .map_or(0, |obs| obs.observed_bytes)
                } else {
                    0
                };
                observed.insert(slot.id, partial);
                missing.push((
                    slot.id,
                    slot.is_idle(),
                    UnmeasuredSlot {
                        slot_id: slot.id.to_string(),
                        incarnation: slot.incarnation.to_string(),
                        dir: slot.dir.clone(),
                    },
                ));
            }
        }
        let idle_share = self.budget / UNMEASURED_IDLE_RESERVE_DIVISOR;
        let idle_reserve = max_measured.max(idle_share).max(1);
        let held_estimate = max_measured.max(1);
        let mut unmeasured_reserve = BTreeMap::new();
        let unmeasured = missing
            .into_iter()
            .map(|(id, is_idle, slot)| {
                if is_idle {
                    unmeasured_reserve.insert(id, idle_reserve);
                } else {
                    // Held builds in progress keep the oxide#186 estimate in
                    // the eviction charge so idle slots can still make room
                    // for active builds.
                    observed.insert(id, held_estimate);
                }
                slot
            })
            .collect();
        AdmissionCharges {
            observed,
            unmeasured_reserve,
            unmeasured,
        }
    }

    /// Evict measured idle slots only when real observed bytes reach the pool
    /// budget, then verify soft-budget headroom including unmeasured-slot
    /// reserves without evicting any slot on a guessed size.
    fn evict_for_budget(&mut self, charges: &AdmissionCharges) -> Result<(), LeaseError> {
        loop {
            let observed_total = self
                .ledger
                .slots
                .iter()
                .map(|slot| charges.observed[&slot.id])
                .fold(0_u64, u64::saturating_add);
            if observed_total < self.budget {
                break;
            }
            match self.evict_one_idle_listed(Phase::Eviction, |id| {
                !charges
                    .unmeasured
                    .iter()
                    .any(|slot| slot.slot_id == id.to_string())
            })? {
                Evicted::None => {
                    return Err(if charges.unmeasured.is_empty() {
                        LeaseError::Full
                    } else {
                        LeaseError::CapacityCharged {
                            measured: Some(observed_total),
                            limit: Some(self.budget),
                            unmeasured: charges.unmeasured.clone(),
                        }
                    });
                }
                Evicted::Retired => {}
                Evicted::KeptTrash(kept) => self.note_eviction(Some(kept)),
            }
        }
        if !charges.unmeasured.is_empty() {
            let total = self
                .ledger
                .slots
                .iter()
                .map(|slot| {
                    charges.observed[&slot.id].saturating_add(
                        charges
                            .unmeasured_reserve
                            .get(&slot.id)
                            .copied()
                            .unwrap_or(0),
                    )
                })
                .fold(0_u64, u64::saturating_add);
            if total >= self.budget {
                return Err(LeaseError::CapacityCharged {
                    measured: Some(total),
                    limit: Some(self.budget),
                    unmeasured: charges.unmeasured.clone(),
                });
            }
        }
        Ok(())
    }

    /// Passive status reads recorded sizes. Explicit measurement supplies the
    /// caller's deadline and walks one recorded slot at a time.
    pub(super) fn accounted(&self, measure: bool) -> PoolStatus {
        let mut slots = Vec::new();
        let mut incomplete = 0_u64;
        let mut total = 0_u64;
        let mut evicting = false;
        for slot in &self.ledger.slots {
            evicting |= measure && slot.state == SlotPersistState::Evicting;
            let measured = if measure {
                self.deadline.and_then(|deadline| {
                    self.slot_path(slot.id)
                        .ok()
                        .and_then(|path| slot_tree_bytes(&path, deadline))
                        .map(|(totals, _)| totals.logical)
                })
            } else {
                slot.recorded_size().map(|record| record.logical_bytes)
            };
            if measured.is_none() {
                incomplete += 1;
            }
            total = total.saturating_add(measured.unwrap_or(0));
            slots.push(SlotStatus {
                slot_id: slot.id.to_string(),
                incarnation: slot.incarnation.to_string(),
                state: occupancy(slot),
                project: slot.project.clone(),
                workspace: slot.workspace.clone(),
                profile: slot.profile,
                holder: (!slot.holder.is_empty()).then(|| slot.holder.clone()),
                lease_id: slot.lease_id.clone(),
                dir: slot.dir.clone(),
                rank: slot.rank,
                logical_bytes: measured,
                unique_allocated_bytes: None,
                accounting: barge_scan(measured),
            });
        }
        let coverage = if evicting {
            AccountingCoverage::Unknown
        } else if incomplete == 0 {
            AccountingCoverage::Complete
        } else {
            AccountingCoverage::Partial
        };
        let full =
            (coverage == AccountingCoverage::Complete).then_some(total >= self.config.cap_bytes);
        PoolStatus {
            version: LEASE_VERSION,
            store_id: self.config.store_id.clone(),
            backend: self.config.backend.clone(),
            cap_bytes: self.config.cap_bytes,
            payload_logical_bytes: (incomplete == 0).then_some(total),
            payload_unique_allocated_bytes: None,
            coverage,
            payload_accounting: barge_scan((incomplete == 0).then_some(total)),
            full,
            slots,
        }
    }
}

#[cfg(test)]
mod walk_tests {
    use super::*;

    #[test]
    fn slot_tree_refuses_entry_and_depth_limits() {
        let root =
            crate::test_fixture::temp_dir().join(format!("oxide-walk-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        fs::write(root.join("entry"), b"x").unwrap();
        let device = fs::metadata(&root).unwrap().dev();
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        let mut entries = crate::inventory::DEFAULT_MAX_ENTRIES;
        let mut files = 0;
        assert_eq!(
            walk_slot_tree(&root, device, deadline, &mut entries, &mut files),
            None
        );
        let mut path = root.clone();
        for _ in 0..=crate::inventory::DEFAULT_MAX_DEPTH {
            path.push("d");
            fs::create_dir(&path).unwrap();
        }
        assert_eq!(slot_tree_bytes(&root, deadline), None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn walk_slot_tree_counts_regular_files_and_skips_symlinks() {
        use std::os::unix::fs::symlink;

        let base =
            crate::test_fixture::temp_dir().join(format!("oxide-walk-sym-{}", std::process::id()));
        let slot = base.join("slot");
        let nested = slot.join("nested");
        let outside = base.join("outside");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&outside).unwrap();

        fs::write(slot.join("a.bin"), b"12345").unwrap();
        fs::write(nested.join("b.bin"), b"1234567890").unwrap();
        fs::write(outside.join("secret.bin"), vec![b'z'; 4096]).unwrap();

        // Both file and directory symlinks must be skipped without following.
        symlink(outside.join("secret.bin"), slot.join("file-link")).unwrap();
        symlink(&outside, slot.join("dir-link")).unwrap();
        symlink(&slot, nested.join("loop-link")).unwrap();

        let device = fs::metadata(&slot).unwrap().dev();
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        let mut entries = 0;
        let mut files = 0;
        let totals = walk_slot_tree(&slot, device, deadline, &mut entries, &mut files).unwrap();
        assert_eq!(
            totals.logical, 15,
            "only regular files inside slot are summed"
        );
        assert_eq!(files, 2, "symlinks must not count as regular files");
        assert_eq!(
            entries, 6,
            "nested dir + a.bin + file-link + dir-link + b.bin + loop-link"
        );

        fs::remove_dir_all(base).unwrap();
    }
    #[test]
    fn allocated_total_matches_barge_on_every_entry_kind() {
        use std::os::unix::fs::symlink;

        let base = crate::test_fixture::temp_dir()
            .join(format!("oxide-walk-alloc-{}", std::process::id()));
        let slot = base.join("slot");
        let nested = slot.join("build/debug/deps");
        fs::create_dir_all(&nested).unwrap();
        fs::write(
            slot.join(".barge-root.json"),
            b"{\"schema\":\"barge.root/1\"}",
        )
        .unwrap();
        fs::write(nested.join("lib.rlib"), vec![b'x'; 10_000]).unwrap();
        fs::hard_link(nested.join("lib.rlib"), slot.join("build/lib.rlib")).unwrap();
        fs::write(nested.join("empty"), b"").unwrap();
        let sparse = fs::File::create(slot.join("sparse")).unwrap();
        sparse.set_len(64 << 20).unwrap();
        std::os::unix::fs::FileExt::write_at(&sparse, b"end", (64 << 20) - 3).unwrap();
        drop(sparse);
        let outside = base.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("big"), vec![b'y'; 100_000]).unwrap();
        symlink(&outside, slot.join("dir-link")).unwrap();
        symlink(outside.join("big"), nested.join("file-link")).unwrap();

        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        let (totals, _) = slot_tree_bytes(&slot, deadline).unwrap();
        let barge = barge::root::tree_bytes(&slot);
        assert!(!barge.approximate);
        assert_eq!(totals.allocated, barge.bytes);
        let marker = fs::metadata(slot.join(".barge-root.json")).unwrap().len();
        assert_eq!(
            totals.logical,
            marker + 2 * 10_000 + (64 << 20),
            "Oxide's own size stays the sum of file lengths"
        );
        assert!(
            totals.allocated < totals.logical,
            "the sparse file counts what it occupies"
        );

        fs::remove_dir_all(base).unwrap();
    }
}
