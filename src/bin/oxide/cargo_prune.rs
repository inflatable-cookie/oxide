//! Conservative stale-unit pruning for Cargo build-dir layout v2 warm slots.
//!
//! Layout v2 (`<profile>/build/<pkg>/<16-hex>/{fingerprint,out,run}`) isolates
//! each Cargo compile or build-script unit in its own directory, unlike layout
//! v1's shared `deps/` and `.fingerprint/`. Over long-lived warm slots, old
//! feature flags, dependency versions and removed targets leave unused unit
//! directories behind.
//!
//! Safety rules:
//! - Runs only while the caller holds the slot's exclusive Barge root hold and
//!   only after Cargo's process group has positively closed on a clean build.
//! - Never follows symlinks (`O_NOFOLLOW`, `AT_SYMLINK_NOFOLLOW`), never crosses
//!   mount boundaries (`dev` check), and never touches foreign-owned entries.
//! - Leaves layout v1 slots (any member holding `deps/` or `.fingerprint/`, or
//!   lacking v2 units) and unknown/unrecognized entries completely untouched.
//! - Verifies an entire unit subtree before unlinking anything from it, so an
//!   unexpected symlink or mount boundary inside `out/` leaves the unit whole.
//! - Uses `atime` observation armed without modifying `mtime` (`UTIME_OMIT`),
//!   verified at runtime with an instant `futimens`+`pread` probe on the slot's
//!   own filesystem. Filesystems that disable `atime` (`noatime` or a failed
//!   probe) skip pruning completely.
//! - Bounds both elapsed time and walked/deleted entry counts so slot release
//!   never stalls.

mod backlog;
mod kache;
mod priority;
mod retention;

use crate::process;
use crate::store::Lease;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Units unused for at least seven days become eligible for pruning.
pub(crate) const STALE_UNIT_MAX_AGE: Duration = Duration::from_hours(168);
/// Window during which a warm check-only command (`check`/`clippy`, which
/// cannot emit superseded executables) skips redundant pre/post prune walks
/// when the slot's last complete activity record is fresh and no unit is near
/// `STALE_UNIT_MAX_AGE`.
const PRUNE_RECHECK_INTERVAL: Duration = Duration::from_hours(1);
/// Pre-Cargo arming deadline; keeps slot preparation bounded.
const PRE_ARM_MAX_ELAPSED: Duration = Duration::from_millis(200);
/// Post-Cargo pruning deadline; keeps slot release bounded.
const PRUNE_MAX_ELAPSED: Duration = Duration::from_millis(500);
/// Maximum profile member directories inspected per pass.
const PRUNE_MAX_PROFILES: usize = 16;
/// Maximum package directories inspected per profile member.
const PRUNE_MAX_PACKAGES: usize = 4_096;
/// Maximum unit directories inspected per slot pass.
const PRUNE_MAX_UNITS: usize = 16_384;
/// Maximum filesystem entries walked (inspection + verification) per pass.
const PRUNE_MAX_ENTRIES: usize = 50_000;
/// Maximum directory nesting depth inside a unit's `{fingerprint,out,run}` tree.
const PRUNE_MAX_DEPTH: usize = 32;
/// Maximum stale unit directories deleted in one closeout pass.
const PRUNE_MAX_DELETIONS: usize = 256;
/// Retain the two newest evidenced generations of each compile-unit identity.
const GENERATIONS_TO_KEEP: usize = 2;
/// Settle retention in small batches so a large package cannot consume the
/// entire pass before its first deletion.
const UNIT_BATCH_SIZE: usize = 16;
/// Maximum direct entries in a recognized `<meta>` directory or `fingerprint/`.
const MAX_UNIT_META_ENTRIES: usize = 16;
const MAX_FINGERPRINT_ENTRIES: usize = 64;

pub(crate) const UNITS_DIR: &str = "units";
const UNIT_RECORD_VERSION: u32 = 5;
const MAX_BUILD_WINDOWS: usize = 128;
const MAX_UNIT_RECORD_BYTES: u64 = 4 * 1024 * 1024;
const MAX_UNIT_RECORDS_PER_SLOT: usize = 16_384;
const UNIT_TEMP_MAX_AGE: Duration = Duration::from_hours(1);
const UNIT_ORPHAN_CLEANUP_MAX: usize = 8;

/// Pre-Cargo state carried through a leased build so closeout knows when the
/// build started, which layout-v2 units had `atime < mtime` armed, and each
/// unit's pre-arm `atime` (preserving use evidence from earlier skipped passes
/// before re-arming resets `atime` to `mtime - 1s`).
pub(crate) struct Session {
    pub(crate) build_started: SystemTime,
    pub(crate) armed_units: BTreeSet<String>,
    pub(crate) pre_arm_atime_ms: BTreeMap<String, u64>,
    prepared: ScanProgress,
    tracking_since_ms: Option<u64>,
    read_probes: BTreeMap<priority::PackagePath, Vec<priority::ReadProbe>>,
}

impl Session {
    fn new(build_started: SystemTime) -> Self {
        Self {
            build_started,
            armed_units: BTreeSet::new(),
            pre_arm_atime_ms: BTreeMap::new(),
            prepared: ScanProgress::default(),
            tracking_since_ms: None,
            read_probes: BTreeMap::new(),
        }
    }
}

/// Summary of one post-build pruning pass.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct PruneReport {
    pub(crate) pruned_units: usize,
    pub(crate) reclaimed_bytes: u64,
    pub(crate) stopped_by_bound: bool,
}

/// Explicit bounds for a pruning pass, parameterized for unit and integration
/// tests while production callers use [`Limits::production`].
#[derive(Clone, Copy, Debug)]
#[allow(
    clippy::struct_field_names,
    reason = "Every maximum applies to a different pruning resource"
)]
pub(crate) struct Limits {
    pub(crate) max_age: Duration,
    pub(crate) max_elapsed: Duration,
    pub(crate) max_profiles: usize,
    pub(crate) max_packages: usize,
    pub(crate) max_units: usize,
    pub(crate) max_entries: usize,
    pub(crate) max_depth: usize,
    pub(crate) max_deletions: usize,
}

impl Limits {
    fn production(max_elapsed: Duration) -> Self {
        Self {
            max_age: STALE_UNIT_MAX_AGE,
            max_elapsed,
            max_profiles: PRUNE_MAX_PROFILES,
            max_packages: PRUNE_MAX_PACKAGES,
            max_units: PRUNE_MAX_UNITS,
            max_entries: PRUNE_MAX_ENTRIES,
            max_depth: PRUNE_MAX_DEPTH,
            max_deletions: PRUNE_MAX_DELETIONS,
        }
    }
}

/// Record the tracking boundary and prepare observations before Cargo starts.
///
/// Verifies that the slot's filesystem updates `atime` on reads when
/// `atime < mtime`, records the pre-build timestamp, and ensures each existing
/// layout-v2 unit's observed files have `atime < mtime` without altering
/// `mtime`. Cold slots only record the boundary. Pruning is skipped on
/// `noatime` filesystems, without an exclusive hold or when out of budget.
pub(crate) fn prepare(
    lease: &Lease,
    control_dir: &Path,
    may_produce_executables: bool,
) -> Option<Session> {
    if !lease.has_exclusive_hold() {
        return None;
    }
    if lease.reused && !may_produce_executables && can_skip_recent_check_prune(lease, control_dir) {
        return None;
    }
    let max_elapsed = crate::budget::clamp(PRE_ARM_MAX_ELAPSED);
    if max_elapsed.is_zero() {
        return None;
    }
    if !lease.reused {
        let started = SystemTime::now();
        if !lease.build_dir.parent().is_some_and(supports_atime) {
            return None;
        }
        // Fence the very first writer too. If it fails, its writes must
        // still be distinguishable from legacy units at the next warm lease.
        let _ = persist_pre_arm_activity(
            lease,
            control_dir,
            &[],
            crate::process::effective_uid(),
            system_time_ms(started),
        );
        return Some(Session::new(started));
    }
    prepare_inner(
        &lease.build_dir,
        Some((lease, control_dir)),
        Limits::production(max_elapsed),
    )
}

/// Whether a warm check-only command can safely skip `cargo_prune`'s pre/post
/// walks. Exact invalidation rule: the slot's current `units/<slot_id>.json` must
/// match `(store_id, slot_id, incarnation)`, its sibling `<slot_id>.complete`
/// stamp must match `(store_id, incarnation, updated_ms)`, `updated_ms` must
/// be within `PRUNE_RECHECK_INTERVAL` (and not in the future), and no recorded
/// unit may be at or beyond `STALE_UNIT_MAX_AGE`.
fn can_skip_recent_check_prune(lease: &Lease, control_dir: &Path) -> bool {
    let now_ms = system_time_ms(SystemTime::now());
    let euid = crate::process::effective_uid();
    let units_dir = control_dir.join(UNITS_DIR);
    let Some(doc) = read_activity_file(&units_dir, lease, euid) else {
        return false;
    };
    if doc.version != UNIT_RECORD_VERSION
        || doc.tracking_since_ms.is_none()
        || doc.cursor.is_some()
        || !has_matching_complete_stamp(&units_dir, lease, doc.updated_ms, euid)
    {
        return false;
    }
    let recheck_ms = u64::try_from(PRUNE_RECHECK_INTERVAL.as_millis()).unwrap_or(u64::MAX);
    let max_age_ms = u64::try_from(STALE_UNIT_MAX_AGE.as_millis()).unwrap_or(u64::MAX);
    if doc.updated_ms > now_ms || now_ms - doc.updated_ms >= recheck_ms {
        return false;
    }
    doc.units
        .values()
        .all(|entry| entry.last_active_ms <= now_ms && now_ms - entry.last_active_ms < max_age_ms)
}

/// Inner pre-Cargo arming entry point, shared with regression tests.
#[cfg(test)]
pub(crate) fn prepare_with(build_dir: &Path, limits: Limits) -> Option<Session> {
    let mut session = prepare_inner(build_dir, None, limits)?;
    session.tracking_since_ms = Some(system_time_ms(session.build_started));
    Some(session)
}

struct PendingArm {
    position: Position,
    observed_mtime_ms: u64,
    observed_atime_ms: u64,
    targets: Vec<ArmTarget>,
}

struct ArmTarget {
    parent: PathBuf,
    name: CString,
    mtime: SystemTime,
}

fn prepare_inner(
    build_dir: &Path,
    persist_to: Option<(&Lease, &Path)>,
    limits: Limits,
) -> Option<Session> {
    let slot_dir = build_dir.parent()?;
    if !supports_atime(slot_dir) {
        return None;
    }
    let started = Instant::now();
    let build_started = SystemTime::now();
    let euid = crate::process::effective_uid();
    let (build_fd, build_dev) = open_verified_dir(build_dir, euid)?;
    let prior = persist_to
        .and_then(|(lease, control)| read_activity_file(&control.join(UNITS_DIR), lease, euid));
    let after = prior.as_ref().and_then(|doc| doc.cursor.as_ref());
    // Leave some of the same arming deadline for persisting observations and
    // applying the timestamp changes after the read-only walk.
    let mut budget = WalkBudget::new(Limits {
        max_elapsed: (limits.max_elapsed / 2).saturating_sub(started.elapsed()),
        ..limits
    });
    let mut session = Session::new(build_started);
    let mut pending = Vec::new();
    let mut visit = |package: &Package<'_>,
                     budget: &mut WalkBudget,
                     progress: &mut ScanProgress| {
        for name in &package.units {
            if !budget.take_unit() {
                break;
            }
            let position = package.position(name);
            progress.position = Some(position.clone());
            let key = position.key();
            if session.pre_arm_atime_ms.contains_key(&key) {
                continue;
            }
            let Some(mut unit) =
                inspect_v2_unit(&package.fd, name, build_dev, euid, budget, UNIX_EPOCH)
            else {
                continue;
            };
            let Some((primary, _)) = unit.arm_targets.first().cloned() else {
                continue;
            };
            let Some(arm) = observe_outputs(position, &mut unit, build_dev, euid, budget) else {
                continue;
            };
            session
                .read_probes
                .entry(priority::PackagePath::of(package))
                .or_default()
                .push(priority::ReadProbe {
                    unit: name.clone(),
                    primary,
                });
            session
                .pre_arm_atime_ms
                .insert(key.clone(), arm.observed_atime_ms);
            if arm.targets.is_empty() {
                session.armed_units.insert(key);
            } else {
                pending.push(arm);
            }
        }
    };
    if let Some(prior) = &prior {
        if !prior.priority_packages.is_empty() {
            budget.with_priority(|budget| {
                priority::visit(
                    &build_fd,
                    build_dev,
                    euid,
                    &prior.priority_packages,
                    budget,
                    |package, budget| visit(package, budget, &mut ScanProgress::default()),
                );
            });
        }
    }
    session.prepared = walk_packages(
        build_dir,
        &build_fd,
        build_dev,
        euid,
        after,
        &mut budget,
        visit,
    );
    let needs_fence = persist_to.is_some()
        && prior
            .as_ref()
            .and_then(|doc| doc.tracking_since_ms)
            .is_none();
    if (!needs_fence && pending.is_empty()) || started.elapsed() >= limits.max_elapsed {
        return Some(session);
    }
    // Preserve reads from earlier commands before resetting their access times.
    let persisted = persist_to.is_none_or(|(lease, control_dir)| {
        persist_pre_arm_activity(
            lease,
            control_dir,
            &pending,
            euid,
            system_time_ms(build_started),
        )
        .is_ok()
    });
    if persisted {
        for arm in pending {
            if started.elapsed() >= limits.max_elapsed {
                break;
            }
            if apply_arm(
                &build_fd,
                &arm,
                build_dev,
                euid,
                started,
                limits.max_elapsed,
            ) {
                session.armed_units.insert(arm.position.key());
            }
        }
    }
    Some(session)
}

fn apply_arm(
    build_fd: &SafeDir,
    arm: &PendingArm,
    dev: u64,
    euid: u32,
    started: Instant,
    max_elapsed: Duration,
) -> bool {
    let Some(member) =
        open_relative_verified_dir(build_fd, Path::new(&arm.position.member), dev, euid)
    else {
        return false;
    };
    let Some(build) = open_child_verified_dir(&member, c"build", dev, euid) else {
        return false;
    };
    let Some(unit) = open_relative_verified_dir(
        &build,
        &Path::new(&arm.position.package).join(&arm.position.unit),
        dev,
        euid,
    ) else {
        return false;
    };
    let mut last_parent = None;
    for target in &arm.targets {
        if started.elapsed() >= max_elapsed {
            return false;
        }
        if last_parent
            .as_ref()
            .is_none_or(|(path, _)| *path != &target.parent)
        {
            let Some(parent) = open_relative_verified_dir(&unit, &target.parent, dev, euid) else {
                return false;
            };
            last_parent = Some((&target.parent, parent));
        }
        let Some((_, parent)) = &last_parent else {
            return false;
        };
        if !parent.entry_stat(&target.name).is_ok_and(|st| {
            is_owned_regular(&st, dev, euid) && stat_mtime(&st) == Some(target.mtime)
        }) || !arm_one_file(parent, &target.name, target.mtime)
        {
            return false;
        }
    }
    true
}

/// Merge pre-arm `atime` observations into `units/<slot_id>.json` before
/// re-arming fingerprints, preserving `updated_ms` and leaving the completion
/// stamp untouched so this pre-build write never counts as a complete pass.
fn persist_pre_arm_activity(
    lease: &Lease,
    control_dir: &Path,
    pending_arms: &[PendingArm],
    euid: u32,
    started_ms: u64,
) -> io::Result<()> {
    let units_dir = control_dir.join(UNITS_DIR);
    let mut doc = read_activity_file(&units_dir, lease, euid)
        .unwrap_or_else(|| UnitActivityFile::empty(lease));
    let mut changed = doc.tracking_since_ms.is_none();
    doc.tracking_since_ms.get_or_insert(started_ms);
    for item in pending_arms {
        if item.observed_atime_ms == 0 {
            continue;
        }
        let key = item.position.key();
        match doc.units.get_mut(&key) {
            Some(entry) if item.observed_mtime_ms >= entry.observed_mtime_ms => {
                let merged = entry
                    .last_active_ms
                    .max(item.observed_mtime_ms)
                    .max(item.observed_atime_ms);
                if merged > entry.last_active_ms || item.observed_mtime_ms > entry.observed_mtime_ms
                {
                    entry.last_active_ms = merged;
                    if item.observed_mtime_ms != entry.observed_mtime_ms {
                        entry.seen_build = None;
                    }
                    entry.observed_mtime_ms = item.observed_mtime_ms;
                    changed = true;
                }
            }
            _ if item.observed_atime_ms > item.observed_mtime_ms => {
                doc.units.insert(
                    key,
                    UnitActivityEntry {
                        last_active_ms: item.observed_atime_ms,
                        observed_mtime_ms: item.observed_mtime_ms,
                        identity: None,
                        seen_build: None,
                    },
                );
                changed = true;
            }
            _ => {}
        }
    }
    if !changed {
        return Ok(());
    }
    doc.version = UNIT_RECORD_VERSION;
    cap_activity(&mut doc.units);
    write_activity_file(&units_dir, lease, &doc)
}

/// Wall-clock bounds captured at primary group launch and positive closure,
/// before freshness bookkeeping or a separate `oxide run` program.
#[derive(Clone, Copy)]
pub(crate) struct ClosedBuild {
    pub(crate) started: SystemTime,
    pub(crate) ended: SystemTime,
}

impl ClosedBuild {
    fn stamp(self, sequence: u64) -> SeenBuild {
        SeenBuild {
            sequence,
            started_ms: system_time_ms(self.started),
            through_ms: system_time_ms(self.ended),
            wrote_unit: false,
        }
    }
}

/// Prune stale layout-v2 units after Cargo's writer group has closed cleanly,
/// while the caller still holds the slot's exclusive Barge root hold.
///
/// On a cold slot (`!lease.reused`), nothing is deleted; observed units
/// are recorded with `last_active_ms = now` and armed for later warm builds.
pub(crate) fn finish(
    lease: &Lease,
    control_dir: &Path,
    session: Option<Session>,
    build_succeeded: bool,
    kache_build: Option<SystemTime>,
    build: Option<ClosedBuild>,
) -> PruneReport {
    if !lease.has_exclusive_hold()
        || process::received_signal().is_some()
        || crate::budget::origin().is_some()
    {
        return PruneReport::default();
    }
    let max_elapsed = match crate::budget::execution_remaining() {
        Some(left) => PRUNE_MAX_ELAPSED.min(left),
        None => PRUNE_MAX_ELAPSED,
    };
    if max_elapsed.is_zero() {
        return PruneReport {
            stopped_by_bound: true,
            ..PruneReport::default()
        };
    }
    let started = Instant::now();
    let mut limits = Limits::production(max_elapsed);
    if build_succeeded {
        if let Some(build_started) = kache_build.filter(|_| lease.reused) {
            let usage = kache::prune(&lease.build_dir, build_started, limits);
            limits.max_entries -= usage.entries;
            limits.max_deletions -= usage.deleted;
            limits.max_elapsed = max_elapsed.saturating_sub(started.elapsed());
        }
        if session.is_some() || !lease.reused {
            return finish_inner(lease, control_dir, session, limits, build);
        }
    }
    if let Some(build) = build {
        record_build_writes(lease, control_dir, session.is_some(), build);
    }
    PruneReport::default()
}

fn record_build_writes(lease: &Lease, control_dir: &Path, prepared: bool, build: ClosedBuild) {
    let units_dir = control_dir.join(UNITS_DIR);
    let prior = read_activity_file(&units_dir, lease, process::effective_uid());
    if prior.is_none() && !prepared {
        return;
    }
    let mut doc = prior.unwrap_or_else(|| UnitActivityFile::empty(lease));
    let sequence = doc.closeout_sequence.saturating_add(1);
    let stamp = build.stamp(sequence);
    doc.tracking_since_ms.get_or_insert(stamp.started_ms);
    doc.closeout_sequence = sequence;
    doc.version = UNIT_RECORD_VERSION;
    doc.push_window(build, false);
    // Leave the cursor, unit timestamps and completion stamp alone.
    let _ = write_activity_file(&units_dir, lease, &doc);
}

/// Qualify Kache before launching Cargo. Version probe waits are part of
/// preparation, leaving the closeout window for the filesystem walk.
pub(crate) fn prepare_kache(lease: &Lease, program: &Path) -> Option<SystemTime> {
    (lease.reused && lease.has_exclusive_hold() && kache::supported(&lease.build_dir, program))
        .then(SystemTime::now)
}

/// Inner post-build pruning entry point, shared with regression tests.
#[cfg(test)]
pub(crate) fn finish_with(
    lease: &Lease,
    control_dir: &Path,
    session: Option<Session>,
    limits: Limits,
) -> PruneReport {
    finish_inner(lease, control_dir, session, limits, None)
}

fn finish_inner(
    lease: &Lease,
    control_dir: &Path,
    session: Option<Session>,
    limits: Limits,
    build: Option<ClosedBuild>,
) -> PruneReport {
    if !lease.has_exclusive_hold() {
        return PruneReport::default();
    }
    let mut budget = WalkBudget::new(limits);
    let session = match (lease.reused, session) {
        (_, Some(session)) => session,
        (true, None) => return PruneReport::default(),
        (false, _) => {
            if !lease.build_dir.parent().is_some_and(supports_atime) {
                return PruneReport::default();
            }
            Session::new(SystemTime::now())
        }
    };
    let euid = crate::process::effective_uid();
    let Some((build_fd, build_dev)) = open_verified_dir(&lease.build_dir, euid) else {
        return PruneReport::default();
    };
    let units_dir = control_dir.join(UNITS_DIR);
    let now = SystemTime::now();
    let mut doc = read_activity_file(&units_dir, lease, euid)
        .unwrap_or_else(|| UnitActivityFile::empty(lease));
    let had_record = doc.version != 0;
    let after = doc.cursor.take();
    let ran = build.is_some();
    let build = build.unwrap_or(ClosedBuild {
        started: session.build_started,
        ended: now,
    });
    let tracking_since_ms = doc
        .tracking_since_ms
        .or(session.tracking_since_ms)
        .or_else(|| (ran || had_record).then(|| system_time_ms(build.started)));
    doc.tracking_since_ms = tracking_since_ms;
    let closeout_sequence = doc.closeout_sequence.saturating_add(1);
    doc.closeout_sequence = closeout_sequence;
    doc.push_window(build, true);
    let mut activity = std::mem::take(&mut doc.units);
    let builds = BuildWindows::new(&doc.build_windows);
    for entry in activity.values_mut() {
        builds.attribute(entry);
    }
    let mut closeout = Closeout {
        dev: build_dev,
        euid,
        now_ms: system_time_ms(now),
        observation_started: now,
        build,
        tracking_since_ms,
        sequence: closeout_sequence,
        cutoff: build
            .started
            .checked_sub(Duration::from_secs(1))
            .unwrap_or(build.started),
        max_age_ms: u64::try_from(limits.max_age.as_millis()).unwrap_or(u64::MAX),
        max_deletions: limits.max_deletions,
        reused: lease.reused,
        session,
        activity,
        builds,
        observed_keys: BTreeSet::new(),
        report: PruneReport::default(),
    };
    if lease.reused && (after.is_some() || closeout.session.prepared.bounded) {
        budget.with_priority(|budget| {
            doc.priority_packages =
                closeout.observe_priority_packages(&lease.build_dir, &build_fd, budget);
        });
    } else {
        doc.priority_packages.clear();
    }
    let has_backlog = after.is_some() && !closeout.recorded_surplus().is_empty();
    let mut walk = |budget: &mut WalkBudget| {
        walk_packages(
            &lease.build_dir,
            &build_fd,
            build_dev,
            euid,
            after.as_ref(),
            budget,
            |package, budget, progress| closeout.visit_package(package, budget, progress),
        )
    };
    let progress = if has_backlog {
        budget.with_half(walk)
    } else {
        walk(&mut budget)
    };
    closeout.report.stopped_by_bound |= progress.bounded || progress.listing_truncated;
    // A walk that covered the whole slot already trimmed what it found. Only a
    // slot too large for one pass has a backlog, so small slots do no more work.
    if lease.reused && (after.is_some() || progress.bounded) {
        closeout.trim_backlog(&build_fd, &mut budget);
    }

    // Only a single walk from the beginning can drop all unobserved keys and
    // allow the warm check shortcut. A resumed walk only owns its own interval.
    let complete = after.is_none() && !closeout.report.stopped_by_bound;
    if complete {
        closeout
            .activity
            .retain(|key, _| closeout.observed_keys.contains(key));
    }
    if !closeout.activity.is_empty()
        || ran
        || had_record
        || progress.position.is_some() && progress.bounded
    {
        cap_activity(&mut closeout.activity);
        let ended_ms = system_time_ms(SystemTime::now());
        doc.version = UNIT_RECORD_VERSION;
        doc.updated_ms = ended_ms;
        doc.cursor = if progress.bounded {
            progress.position.or(after)
        } else {
            None
        };
        doc.units = closeout.activity;
        if write_activity_file(&units_dir, lease, &doc).is_ok() {
            if complete {
                let _ = write_complete_stamp(&units_dir, lease, ended_ms);
            } else {
                remove_complete_stamp(&units_dir, lease);
            }
        }
    }

    closeout.report
}

struct Closeout {
    dev: u64,
    euid: u32,
    now_ms: u64,
    observation_started: SystemTime,
    build: ClosedBuild,
    tracking_since_ms: Option<u64>,
    sequence: u64,
    cutoff: SystemTime,
    max_age_ms: u64,
    max_deletions: usize,
    reused: bool,
    session: Session,
    activity: BTreeMap<String, UnitActivityEntry>,
    builds: BuildWindows,
    observed_keys: BTreeSet<String>,
    report: PruneReport,
}

impl Closeout {
    fn visit_package(
        &mut self,
        package: &Package,
        budget: &mut WalkBudget,
        progress: &mut ScanProgress,
    ) {
        let mut pruned = false;
        for batch in package.units.chunks(UNIT_BATCH_SIZE) {
            let mut eligible = Vec::new();
            for name in batch {
                let position = package.position(name);
                // Advance only through entries the corresponding pre-Cargo
                // walk had a chance to arm, even if closeout can walk faster.
                if self.session.prepared.bounded
                    && self
                        .session
                        .prepared
                        .position
                        .as_ref()
                        .is_none_or(|end| &position > end)
                {
                    progress.bounded = true;
                    break;
                }
                if !budget.take_unit() {
                    break;
                }
                progress.position = Some(position.clone());
                pruned |= self.observe(package, name, &position, budget, &mut eligible);
            }
            pruned |= self.trim_generations(package, &eligible, budget);
            progress.bounded |= self.report.stopped_by_bound;
            if progress.bounded || budget.exhausted() {
                break;
            }
        }
        if pruned {
            let _ = package.parent.unlink(&package.name, true);
        }
    }

    fn observe(
        &mut self,
        package: &Package,
        name: &CStr,
        position: &Position,
        budget: &mut WalkBudget,
        eligible: &mut Vec<Generation>,
    ) -> bool {
        let Some(unit) = self.inspect(package, name, budget) else {
            return false;
        };
        let key = position.key();
        let mtime = system_time_ms(unit.max_mtime);
        let atime = system_time_ms(unit.max_atime).max(
            self.session
                .pre_arm_atime_ms
                .get(&key)
                .copied()
                .unwrap_or_default(),
        );
        let previous = self
            .activity
            .get(&key)
            .filter(|entry| mtime >= entry.observed_mtime_ms);
        let previous_build = previous
            .filter(|entry| mtime == entry.observed_mtime_ms)
            .and_then(|entry| entry.seen_build);
        let was_armed = self.session.armed_units.contains(&key);
        let wrote_unit = self.during_build(unit.max_mtime);
        let observed_in_build = wrote_unit || self.observed_read(unit.max_atime, was_armed);
        let mut active = mtime
            .max(atime)
            .max(previous.map_or(0, |entry| entry.last_active_ms));
        if observed_in_build {
            active = active.max(system_time_ms(self.build.ended));
        }

        let armed = self.reused && !unit.touched_since_cutoff && was_armed;
        if armed
            && self.now_ms.saturating_sub(active) >= self.max_age_ms
            && self.delete(package, name, &unit, budget)
        {
            self.activity.remove(&key);
            return true;
        }
        let identity = if self.reused {
            retention::identity(&unit, &position.unit, self.dev, self.euid, budget)
        } else {
            None
        };
        if budget.exhausted() {
            // An interrupted inspection cannot replace the last verified
            // identity or count as a fresh confirmation of it.
            return false;
        }
        let mut entry = UnitActivityEntry {
            last_active_ms: active,
            observed_mtime_ms: mtime,
            identity,
            seen_build: if observed_in_build {
                Some(SeenBuild {
                    through_ms: system_time_ms(SystemTime::now().max(self.build.ended)),
                    wrote_unit,
                    ..self.build.stamp(self.sequence)
                })
            } else {
                previous_build
            },
        };
        self.builds.attribute(&mut entry);
        if let (true, Some(identity)) = (armed, &entry.identity) {
            eligible.push(Generation {
                key: key.clone(),
                name: name.to_owned(),
                identity: identity.clone(),
                last_active_ms: active,
            });
        }
        self.observed_keys.insert(key.clone());
        self.activity.insert(key, entry);
        if !self.reused || unit.touched_since_cutoff {
            arm_unit_fingerprints(&unit.fp_fd, &unit.arm_targets, budget);
        }
        false
    }

    fn during_build(&self, time: SystemTime) -> bool {
        self.build.started <= time && time <= self.build.ended
    }

    fn observed_read(&self, atime: SystemTime, armed: bool) -> bool {
        self.during_build(atime)
            // APFS can publish a read's atime at the stat that observes it.
            // Accept this for a directly observed, armed unit while we still
            // hold the slot. Saved windows for unseen reads end at closure.
            || (armed
                && atime >= self.observation_started
                && (self.build.started..=SystemTime::now()).contains(&atime))
    }

    fn trim_generations(
        &mut self,
        package: &Package,
        eligible: &[Generation],
        budget: &mut WalkBudget,
    ) -> bool {
        let mut pruned = false;
        let mut witnesses = BTreeMap::new();
        for candidate in eligible {
            if budget.exhausted() {
                break;
            }
            let newest = witnesses
                .entry(&candidate.identity)
                .or_insert_with(|| self.newest_generations(package, &candidate.identity, budget));
            pruned |= self.trim_superseded(package, candidate, newest, budget);
            if self.report.stopped_by_bound {
                break;
            }
        }
        pruned
    }

    /// Delete one candidate if two confirmed generations started after its last
    /// activity.
    fn trim_superseded(
        &mut self,
        package: &Package,
        candidate: &Generation,
        newest: &[Cohort],
        budget: &mut WalkBudget,
    ) -> bool {
        if newest.len() < GENERATIONS_TO_KEEP
            || newest
                .iter()
                .any(|cohort| cohort.started_ms() <= candidate.last_active_ms)
        {
            return false;
        }
        if self.report.pruned_units >= self.max_deletions {
            self.report.stopped_by_bound = true;
            return false;
        }
        let Some(unit) = self.inspect(package, &candidate.name, budget) else {
            return false;
        };
        if unit.touched_since_cutoff || !self.delete(package, &candidate.name, &unit, budget) {
            return false;
        }
        self.activity.remove(&candidate.key);
        self.observed_keys.remove(&candidate.key);
        true
    }

    fn newest_generations(
        &self,
        package: &Package,
        identity: &str,
        budget: &mut WalkBudget,
    ) -> Vec<Cohort> {
        let prefix = format!("{}/{}/", package.member, package.label);
        let mut matching: Vec<_> = self
            .activity
            .range(prefix.clone()..)
            .take_while(|(key, _)| key.starts_with(&prefix))
            .filter(|(_, entry)| entry.identity.as_deref() == Some(identity))
            .filter_map(|(key, entry)| Some((entry.cohort(self.tracking_since_ms)?, key, entry)))
            .collect();
        matching.sort_unstable_by_key(|(cohort, ..)| std::cmp::Reverse(*cohort));
        let mut newest = Vec::with_capacity(GENERATIONS_TO_KEEP);
        for (cohort, key, entry) in matching {
            if budget.exhausted() {
                break;
            }
            if newest.last() == Some(&cohort) {
                continue;
            }
            // Cached observations are hints. Confirm that a keeper still
            // exists with the same identity before counting its activity.
            let hash = &key[prefix.len()..];
            let confirmed = self.observed_keys.contains(key)
                || (is_unit_hash(hash)
                    && CString::new(hash)
                        .ok()
                        .and_then(|name| self.inspect(package, &name, budget))
                        .filter(|unit| {
                            system_time_ms(unit.max_mtime) == entry.observed_mtime_ms
                                && system_time_ms(unit.max_atime) <= entry.last_active_ms
                                && self
                                    .session
                                    .pre_arm_atime_ms
                                    .get(key)
                                    .is_none_or(|atime| *atime <= entry.last_active_ms)
                        })
                        .and_then(|unit| {
                            retention::identity(&unit, hash, self.dev, self.euid, budget)
                        })
                        .as_deref()
                        == Some(identity));
            if confirmed {
                newest.push(cohort);
                if newest.len() == GENERATIONS_TO_KEEP {
                    break;
                }
            }
        }
        newest
    }

    fn inspect(
        &self,
        package: &Package,
        name: &CStr,
        budget: &mut WalkBudget,
    ) -> Option<UnitInspect> {
        inspect_v2_unit(&package.fd, name, self.dev, self.euid, budget, self.cutoff)
    }

    fn delete(
        &mut self,
        package: &Package,
        name: &CStr,
        unit: &UnitInspect,
        budget: &mut WalkBudget,
    ) -> bool {
        if self.report.pruned_units >= self.max_deletions {
            self.report.stopped_by_bound = true;
            return false;
        }
        let Ok(Some(bytes)) = delete_verified_unit(
            &package.fd,
            name,
            unit,
            self.dev,
            self.euid,
            budget,
            self.cutoff,
        ) else {
            return false;
        };
        self.report.pruned_units += 1;
        self.report.reclaimed_bytes = self.report.reclaimed_bytes.saturating_add(bytes);
        true
    }
}

struct Generation {
    key: String,
    name: CString,
    identity: String,
    last_active_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Cohort {
    LegacyWrite(u64),
    Build { sequence: u64, started_ms: u64 },
}

impl Cohort {
    fn started_ms(self) -> u64 {
        match self {
            Self::LegacyWrite(mtime) => mtime,
            Self::Build { started_ms, .. } => started_ms,
        }
    }
}

fn cap_activity(units: &mut BTreeMap<String, UnitActivityEntry>) {
    let excess = units.len().saturating_sub(MAX_UNIT_RECORDS_PER_SLOT);
    if excess > 0 {
        let mut by_activity: Vec<_> = units
            .iter()
            .map(|(key, entry)| (entry.last_active_ms, key.clone()))
            .collect();
        by_activity.sort_unstable();
        for (_, key) in by_activity.into_iter().take(excess) {
            units.remove(&key);
        }
    }
}

struct WalkBudget {
    started: Instant,
    max_elapsed: Duration,
    max_profiles: usize,
    max_packages: usize,
    max_entries: usize,
    max_units: usize,
    max_depth: usize,
    entries: usize,
    units: usize,
    exhausted: bool,
}

impl WalkBudget {
    fn new(limits: Limits) -> Self {
        Self {
            started: Instant::now(),
            max_elapsed: limits.max_elapsed,
            max_profiles: limits.max_profiles,
            max_packages: limits.max_packages,
            max_entries: limits.max_entries,
            max_units: limits.max_units,
            max_depth: limits.max_depth,
            entries: 0,
            units: 0,
            exhausted: false,
        }
    }

    fn exhausted(&mut self) -> bool {
        if !self.exhausted && self.started.elapsed() >= self.max_elapsed {
            self.exhausted = true;
        }
        self.exhausted
    }

    /// Lend `work` at most half of the time, entries and units left, so what follows
    /// always gets a share.
    fn with_half<T>(&mut self, work: impl FnOnce(&mut Self) -> T) -> T {
        let (max_elapsed, max_entries, max_units) =
            (self.max_elapsed, self.max_entries, self.max_units);
        self.max_elapsed -= max_elapsed.saturating_sub(self.started.elapsed()) / 2;
        self.max_entries -= max_entries.saturating_sub(self.entries) / 2;
        self.max_units -= max_units.saturating_sub(self.units).div_ceil(2);
        let result = work(self);
        self.max_elapsed = max_elapsed;
        self.max_entries = max_entries;
        self.max_units = max_units;
        self.exhausted = false;
        result
    }

    /// Give priority work a share without starving the cursor walk, even
    /// under the unit cap. All phases still charge the same pass.
    fn with_priority(&mut self, work: impl FnOnce(&mut Self)) {
        if self.max_units.saturating_sub(self.units) >= 2 {
            self.with_half(work);
        }
    }

    fn take_entry(&mut self) -> bool {
        if self.exhausted() || self.entries >= self.max_entries {
            self.exhausted = true;
            return false;
        }
        self.entries += 1;
        true
    }

    fn take_unit(&mut self) -> bool {
        if self.exhausted() || self.units >= self.max_units {
            self.exhausted = true;
            return false;
        }
        self.units += 1;
        true
    }
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
struct Position {
    member: String,
    package: String,
    unit: String,
}

impl Position {
    fn key(&self) -> String {
        format!("{}/{}/{}", self.member, self.package, self.unit)
    }
}

#[derive(Default)]
struct ScanProgress {
    position: Option<Position>,
    bounded: bool,
    listing_truncated: bool,
}

struct Package<'a> {
    member: &'a str,
    label: &'a str,
    name: CString,
    parent: &'a SafeDir,
    fd: SafeDir,
    units: Vec<CString>,
}

impl Package<'_> {
    fn position(&self, name: &CStr) -> Position {
        Position {
            member: self.member.to_owned(),
            package: self.label.to_owned(),
            unit: name.to_string_lossy().into_owned(),
        }
    }
}

fn walk_packages(
    build_dir: &Path,
    build_fd: &SafeDir,
    dev: u64,
    euid: u32,
    after: Option<&Position>,
    budget: &mut WalkBudget,
    mut visit: impl FnMut(&Package<'_>, &mut WalkBudget, &mut ScanProgress),
) -> ScanProgress {
    let mut progress = ScanProgress::default();
    let mut members = crate::cargo_layout::profile_members(build_dir);
    members.sort_unstable_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
    let mut profiles = 0;
    for member in members {
        let Some(relative) = member.strip_prefix(build_dir).ok().and_then(Path::to_str) else {
            continue;
        };
        if after.is_some_and(|after| {
            relative < after.member.as_str() || relative == after.member && after.package == "~"
        }) {
            continue;
        }
        if budget.exhausted() {
            break;
        }
        let Some(parent) = open_v2_build_dir(build_fd, relative, dev, euid) else {
            continue;
        };
        if profiles == budget.max_profiles {
            progress.bounded = true;
            break;
        }
        profiles += 1;
        let Ok(mut packages) = parent.names(budget.max_packages + 1) else {
            continue;
        };
        if packages.len() > budget.max_packages {
            progress.listing_truncated = true;
            continue;
        }
        packages.sort_unstable();
        for name in packages {
            let Ok(package) = name.to_str() else {
                continue;
            };
            if !is_valid_package_name(package)
                || after.is_some_and(|after| {
                    relative == after.member && package < after.package.as_str()
                })
            {
                continue;
            }
            if budget.exhausted() {
                break;
            }
            let Some(fd) = open_child_verified_dir(&parent, &name, dev, euid) else {
                continue;
            };
            let Some(mut units) = package_unit_names(&fd, &mut progress.listing_truncated) else {
                continue;
            };
            if let Some(after) =
                after.filter(|after| relative == after.member && package == after.package)
            {
                units.retain(|unit| unit.as_bytes() > after.unit.as_bytes());
            }
            visit(
                &Package {
                    member: relative,
                    label: package,
                    name: name.clone(),
                    parent: &parent,
                    fd,
                    units,
                },
                budget,
                &mut progress,
            );
            if progress.bounded || budget.exhausted() {
                break;
            }
        }
        if progress.bounded || budget.exhausted() {
            break;
        }
        // Mark fully scanned profiles too, including ones with no v2 units,
        // so a profile bound can resume even after an empty profile.
        progress.position = Some(Position {
            member: relative.to_owned(),
            package: "~".to_owned(),
            unit: String::new(),
        });
    }
    progress.bounded |= budget.exhausted();
    progress
}

fn package_unit_names(fd: &SafeDir, truncated: &mut bool) -> Option<Vec<CString>> {
    let mut units = fd.names(PRUNE_MAX_UNITS + 1).ok()?;
    if units.len() > PRUNE_MAX_UNITS {
        *truncated = true;
        return None;
    }
    units.retain(|unit| unit.to_str().is_ok_and(is_unit_hash));
    units.sort_unstable();
    Some(units)
}

/// Open a profile member's `build/`. Layout v1 and mixed members must stay
/// untouched. Callers recognize v2 only by an owned unit fingerprint.
fn open_v2_build_dir(build_fd: &SafeDir, member: &str, dev: u64, euid: u32) -> Option<SafeDir> {
    let member_fd = open_relative_verified_dir(build_fd, Path::new(member), dev, euid)?;
    if has_layout_v1_dirs(&member_fd) {
        return None;
    }
    open_child_verified_dir(&member_fd, c"build", dev, euid)
}

/// Whether a profile member directory holds any `deps` or `.fingerprint` entry
/// (including symlinks). Presence of either marks a layout v1 or mixed member
/// that must remain completely untouched.
fn has_layout_v1_dirs(member_fd: &SafeDir) -> bool {
    for name in [c"deps", c".fingerprint"] {
        if !member_fd
            .entry_stat(name)
            .is_err_and(|error| error.raw_os_error() == Some(libc::ENOENT))
        {
            return true;
        }
    }
    false
}

struct UnitInspect {
    meta_fd: SafeDir,
    fp_fd: SafeDir,
    subdirs: Vec<CString>,
    arm_targets: Vec<(CString, SystemTime)>,
    unarmed_fingerprints: Vec<ArmTarget>,
    max_mtime: SystemTime,
    max_atime: SystemTime,
    touched_since_cutoff: bool,
}

/// Validate a `<meta>` directory as a recognized Cargo layout v2 unit and read
/// its `fingerprint/` timestamps.
fn inspect_v2_unit(
    pkg_fd: &SafeDir,
    meta_name: &CStr,
    build_dev: u64,
    euid: u32,
    budget: &mut WalkBudget,
    touch_cutoff: SystemTime,
) -> Option<UnitInspect> {
    if !budget.take_entry() {
        return None;
    }
    let meta_stat = pkg_fd.entry_stat(meta_name).ok()?;
    if !is_owned_dir(&meta_stat, build_dev, euid) {
        return None;
    }
    let meta_fd = pkg_fd.open_dir(meta_name).ok()?;
    let opened_stat = meta_fd.stat().ok()?;
    if opened_stat.st_dev != meta_stat.st_dev || opened_stat.st_ino != meta_stat.st_ino {
        return None;
    }

    let entries = meta_fd.names(MAX_UNIT_META_ENTRIES + 1).ok()?;
    if entries.len() > MAX_UNIT_META_ENTRIES {
        return None;
    }
    let mut has_fingerprint = false;
    let mut subdirs = Vec::with_capacity(3);
    let mut touched_since_cutoff = stat_mtime(&meta_stat)? >= touch_cutoff;
    let mut max_mtime = stat_mtime(&meta_stat)?;
    let mut latest_access = SystemTime::UNIX_EPOCH;

    for entry in entries {
        if !budget.take_entry() {
            return None;
        }
        let Ok(name) = entry.to_str() else {
            return None;
        };
        if !matches!(name, "fingerprint" | "out" | "run") {
            return None;
        }
        let st = meta_fd.entry_stat(&entry).ok()?;
        if !is_owned_dir(&st, build_dev, euid) {
            return None;
        }
        if let Some(mtime) = stat_mtime(&st) {
            if mtime > max_mtime {
                max_mtime = mtime;
            }
            if mtime >= touch_cutoff {
                touched_since_cutoff = true;
            }
        }
        if name == "fingerprint" {
            has_fingerprint = true;
        }
        subdirs.push(entry);
    }
    if !has_fingerprint {
        return None;
    }

    let fp_fd = open_child_verified_dir(&meta_fd, c"fingerprint", build_dev, euid)?;
    let fp_entries = fp_fd.names(MAX_FINGERPRINT_ENTRIES + 1).ok()?;
    if fp_entries.len() > MAX_FINGERPRINT_ENTRIES {
        return None;
    }

    let mut primary_targets = Vec::new();
    let mut fallback_targets = Vec::new();
    let mut unarmed_fingerprints = Vec::new();

    for entry in fp_entries {
        if !budget.take_entry() {
            return None;
        }
        let st = fp_fd.entry_stat(&entry).ok()?;
        if !is_owned_regular(&st, build_dev, euid) {
            return None;
        }
        let mtime = stat_mtime(&st)?;
        let atime = stat_atime(&st)?;
        if mtime > max_mtime {
            max_mtime = mtime;
        }
        if atime > latest_access {
            latest_access = atime;
        }
        if mtime >= touch_cutoff || atime >= touch_cutoff {
            touched_since_cutoff = true;
        }
        let Ok(name) = entry.to_str() else {
            return None;
        };
        if atime >= mtime {
            unarmed_fingerprints.push(ArmTarget {
                parent: PathBuf::from("fingerprint"),
                name: entry.clone(),
                mtime,
            });
        }
        if is_primary_fingerprint_file(name) {
            primary_targets.push((entry, mtime));
        } else if is_secondary_fingerprint_file(name) {
            fallback_targets.push((entry, mtime));
        }
    }

    let arm_targets = if primary_targets.is_empty() {
        fallback_targets
    } else {
        primary_targets
    };

    Some(UnitInspect {
        meta_fd,
        fp_fd,
        subdirs,
        arm_targets,
        unarmed_fingerprints,
        max_mtime,
        max_atime: latest_access,
        touched_since_cutoff,
    })
}

#[allow(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "Cargo's fingerprint file names are case sensitive"
)]
fn is_primary_fingerprint_file(name: &str) -> bool {
    !name.ends_with(".json")
        && name != "invoked.timestamp"
        && !name.starts_with("dep-")
        && !name.starts_with("output-")
}

#[allow(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "Cargo's fingerprint file names are case sensitive"
)]
fn is_secondary_fingerprint_file(name: &str) -> bool {
    !name.ends_with(".json") && name != "invoked.timestamp"
}

fn arm_unit_fingerprints(
    fp_fd: &SafeDir,
    targets: &[(CString, SystemTime)],
    budget: &mut WalkBudget,
) {
    for (name, mtime) in targets {
        if budget.exhausted() {
            break;
        }
        let _ = arm_one_file(fp_fd, name, *mtime);
    }
}

fn arm_one_file(fp_fd: &SafeDir, name: &CStr, mtime: SystemTime) -> bool {
    let Some(target_atime) = mtime.checked_sub(Duration::from_secs(1)) else {
        return false;
    };
    if target_atime < UNIX_EPOCH {
        return false;
    }
    let armed = fp_fd.set_atime(name, target_atime).is_ok();
    if armed {
        seam_note_armed(fp_fd, name, target_atime);
    }
    armed
}

fn observe_outputs(
    position: Position,
    unit: &mut UnitInspect,
    dev: u64,
    euid: u32,
    budget: &mut WalkBudget,
) -> Option<PendingArm> {
    let subdirs = unit
        .subdirs
        .iter()
        .filter(|name| name.as_c_str() != c"fingerprint");
    let outputs = verify_tree(&unit.meta_fd, subdirs, dev, euid, budget, None)?;
    let mut targets = std::mem::take(&mut unit.unarmed_fingerprints);
    let mut atime = unit.max_atime;
    let mut mtime = unit.max_mtime;
    for dir in outputs {
        mtime = mtime.max(dir.mtime);
        for file in dir.files {
            mtime = mtime.max(file.mtime);
            atime = atime.max(file.atime);
            if file.atime >= file.mtime {
                targets.push(ArmTarget {
                    parent: dir.path.clone(),
                    name: file.name,
                    mtime: file.mtime,
                });
            }
        }
    }
    Some(PendingArm {
        position,
        observed_mtime_ms: system_time_ms(unit.max_mtime),
        observed_atime_ms: system_time_ms(atime.max(mtime)),
        targets,
    })
}

struct VerifiedDir {
    parent_idx: Option<usize>,
    name: CString,
    path: PathBuf,
    fd: SafeDir,
    mtime: SystemTime,
    files: Vec<VerifiedFile>,
    child_dirs: Vec<CString>,
}

struct VerifiedFile {
    name: CString,
    mtime: SystemTime,
    atime: SystemTime,
    bytes: u64,
}

/// Verify the entire requested subtree before touching a file inside it.
fn verify_tree<'a>(
    root: &SafeDir,
    subdirs: impl Iterator<Item = &'a CString>,
    dev: u64,
    euid: u32,
    budget: &mut WalkBudget,
    untouched_since: Option<SystemTime>,
) -> Option<Vec<VerifiedDir>> {
    let mut verified: Vec<VerifiedDir> = Vec::new();
    let mut stack: Vec<_> = subdirs.map(|name| (None, name.clone(), 1)).collect();
    while let Some((parent_idx, name, depth)) = stack.pop() {
        if depth > budget.max_depth || !budget.take_entry() {
            return None;
        }
        let parent = parent_idx.map(|idx: usize| &verified[idx]);
        let parent_fd = parent.map_or(root, |parent| &parent.fd);
        let dir_stat = parent_fd.entry_stat(&name).ok()?;
        let mtime = stat_mtime(&dir_stat)?;
        if !is_owned_dir(&dir_stat, dev, euid)
            || untouched_since.is_some_and(|cutoff| mtime >= cutoff)
        {
            return None;
        }
        let fd = parent_fd.open_dir(&name).ok()?;
        let opened = fd.stat().ok()?;
        if opened.st_dev != dir_stat.st_dev || opened.st_ino != dir_stat.st_ino {
            return None;
        }
        let path = parent
            .map_or(Path::new(""), |parent| parent.path.as_path())
            .join(OsStr::from_bytes(name.to_bytes()));
        let remaining = budget.max_entries.saturating_sub(budget.entries);
        let children = fd.names(remaining.saturating_add(1)).ok()?;
        let current_idx = verified.len();
        let mut files = Vec::new();
        let mut child_dirs = Vec::new();
        for child in children {
            if !budget.take_entry() {
                return None;
            }
            let st = fd.entry_stat(&child).ok()?;
            if is_owned_regular(&st, dev, euid) {
                let mtime = stat_mtime(&st)?;
                let atime = stat_atime(&st)?;
                if untouched_since.is_some_and(|cutoff| mtime >= cutoff || atime >= cutoff) {
                    return None;
                }
                files.push(VerifiedFile {
                    name: child,
                    mtime,
                    atime,
                    bytes: u64::try_from(st.st_size).ok()?,
                });
            } else if is_owned_dir(&st, dev, euid) {
                child_dirs.push(child.clone());
                stack.push((Some(current_idx), child, depth + 1));
            } else {
                return None;
            }
        }
        verified.push(VerifiedDir {
            parent_idx,
            name,
            path,
            fd,
            mtime,
            files,
            child_dirs,
        });
    }
    Some(verified)
}

/// Unlink verified units bottom-up. No unlink starts unless the entire tree
/// fits the walk bounds and has remained untouched since Cargo started.
fn delete_verified_unit(
    pkg_fd: &SafeDir,
    meta_name: &CStr,
    inspected: &UnitInspect,
    dev: u64,
    euid: u32,
    budget: &mut WalkBudget,
    cutoff: SystemTime,
) -> Result<Option<u64>, ()> {
    let Some(dirs) = verify_tree(
        &inspected.meta_fd,
        inspected.subdirs.iter(),
        dev,
        euid,
        budget,
        Some(cutoff),
    ) else {
        return Ok(None);
    };
    if budget.exhausted() {
        return Ok(None);
    }
    let mut bytes = 0u64;
    for dir in &dirs {
        for file in &dir.files {
            dir.fd.unlink(&file.name, false).map_err(|_| ())?;
            bytes = bytes.saturating_add(file.bytes);
        }
    }
    for dir in dirs.iter().rev() {
        for child in &dir.child_dirs {
            dir.fd.unlink(child, true).map_err(|_| ())?;
        }
        if dir.parent_idx.is_none() {
            inspected.meta_fd.unlink(&dir.name, true).map_err(|_| ())?;
        }
    }
    pkg_fd.unlink(meta_name, true).map_err(|_| ())?;
    Ok(Some(bytes))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UnitActivityFile {
    version: u32,
    store_id: String,
    slot_id: String,
    incarnation: String,
    updated_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tracking_since_ms: Option<u64>,
    #[serde(default)]
    closeout_sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cursor: Option<Position>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    build_windows: Vec<BuildWindow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    priority_packages: Vec<priority::PackagePath>,
    units: BTreeMap<String, UnitActivityEntry>,
}

impl UnitActivityFile {
    fn empty(lease: &Lease) -> Self {
        Self {
            version: 0,
            store_id: lease.store_id.clone(),
            slot_id: lease.slot_id.clone(),
            incarnation: lease.incarnation.clone(),
            updated_ms: 0,
            tracking_since_ms: None,
            closeout_sequence: 0,
            cursor: None,
            build_windows: Vec::new(),
            priority_packages: Vec::new(),
            units: BTreeMap::new(),
        }
    }

    fn push_window(&mut self, build: ClosedBuild, reads: bool) {
        let stamp = build.stamp(self.closeout_sequence);
        if stamp.started_ms == 0 || stamp.started_ms >= stamp.through_ms {
            return;
        }
        if self.build_windows.len() == MAX_BUILD_WINDOWS {
            self.build_windows.remove(0);
        }
        self.build_windows.push(BuildWindow { stamp, reads });
    }
}

const MAX_COMPLETE_STAMP_BYTES: u64 = 512;

fn complete_stamp_path(units_dir: &Path, lease: &Lease) -> PathBuf {
    units_dir.join(format!("{}.complete", lease.slot_id))
}

fn complete_stamp_body(lease: &Lease, updated_ms: u64) -> String {
    format!(
        "{UNIT_RECORD_VERSION}\n{}\n{}\n{updated_ms}\n",
        lease.store_id, lease.incarnation
    )
}

fn has_matching_complete_stamp(
    units_dir: &Path,
    lease: &Lease,
    updated_ms: u64,
    euid: u32,
) -> bool {
    use std::io::Read as _;

    let path = complete_stamp_path(units_dir, lease);
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
    else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.is_file()
        || meta.uid() != euid
        || meta.mode() & 0o077 != 0
        || meta.len() > MAX_COMPLETE_STAMP_BYTES
    {
        return false;
    }
    let mut bytes = Vec::new();
    if file
        .take(MAX_COMPLETE_STAMP_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_COMPLETE_STAMP_BYTES
    {
        return false;
    }
    bytes == complete_stamp_body(lease, updated_ms).as_bytes()
}

fn write_complete_stamp(units_dir: &Path, lease: &Lease, updated_ms: u64) -> io::Result<()> {
    let body = complete_stamp_body(lease, updated_ms);
    let tmp_name = format!(".{}.complete.tmp.{}", lease.slot_id, std::process::id());
    let tmp_path = units_dir.join(&tmp_name);
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp_path)?;
    file.write_all(body.as_bytes())?;
    drop(file);
    fs::rename(&tmp_path, complete_stamp_path(units_dir, lease))
}

fn remove_complete_stamp(units_dir: &Path, lease: &Lease) {
    let _ = fs::remove_file(complete_stamp_path(units_dir, lease));
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UnitActivityEntry {
    last_active_ms: u64,
    observed_mtime_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seen_build: Option<SeenBuild>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SeenBuild {
    sequence: u64,
    #[serde(default)]
    started_ms: u64,
    through_ms: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    wrote_unit: bool,
}

impl SeenBuild {
    fn contains(self, time_ms: u64) -> bool {
        // Activity timestamps are rounded down. A boundary millisecond
        // can contain both build and non-build activity.
        self.started_ms < time_ms && time_ms < self.through_ms
    }

    fn explains(self, entry: &UnitActivityEntry) -> bool {
        entry.last_active_ms <= self.through_ms || self.wrote_unit
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BuildWindow {
    stamp: SeenBuild,
    reads: bool,
}

impl UnitActivityEntry {
    fn cohort(&self, tracking_since_ms: Option<u64>) -> Option<Cohort> {
        if let Some(build) = self.seen_build {
            // A later unattributed read cannot create a generation. Keep
            // the unit's write as evidence when its mtime proves that build
            // made it, and keep the later read as its deletion cutoff.
            return build.explains(self).then_some(Cohort::Build {
                sequence: build.sequence,
                started_ms: build.started_ms,
            });
        }
        // Older slots have no build sequence. Distinct writes are evidence
        // only for legacy units without an unexplained subsequent read.
        (self.last_active_ms <= self.observed_mtime_ms
            && tracking_since_ms.is_some_and(|since| self.observed_mtime_ms < since))
        .then_some(Cohort::LegacyWrite(self.observed_mtime_ms))
    }
}

/// The bounded history survives even if a walk stamped no units, or every
/// unit it stamped has since been reused by another build.
struct BuildWindows(BTreeMap<u64, BuildWindow>);

impl BuildWindows {
    fn new(windows: &[BuildWindow]) -> Self {
        Self(
            windows
                .iter()
                .map(|window| (window.stamp.started_ms, *window))
                .collect(),
        )
    }

    fn at(&self, time_ms: u64) -> Option<BuildWindow> {
        self.0
            .range(..time_ms)
            .next_back()
            .map(|(_, window)| *window)
            .filter(|window| window.stamp.contains(time_ms))
    }

    /// Attribute the most recent evidenced build. A write remains evidence
    /// even if a later read happened outside a qualifying build window.
    fn attribute(&self, entry: &mut UnitActivityEntry) {
        let read = self.at(entry.last_active_ms).filter(|window| window.reads);
        let write = self.at(entry.observed_mtime_ms).map(|window| SeenBuild {
            wrote_unit: true,
            ..window.stamp
        });
        entry.seen_build = read
            .map(|window| window.stamp)
            .into_iter()
            .chain(write)
            .chain(entry.seen_build.filter(|stamp| stamp.explains(entry)))
            .max_by_key(|stamp| (stamp.sequence, stamp.wrote_unit))
            .or(entry.seen_build);
    }
}

fn read_activity_file(units_dir: &Path, lease: &Lease, euid: u32) -> Option<UnitActivityFile> {
    use std::io::Read as _;

    let dir_meta = fs::symlink_metadata(units_dir).ok()?;
    if !dir_meta.is_dir() || dir_meta.file_type().is_symlink() || dir_meta.uid() != euid {
        return None;
    }
    let path = units_dir.join(format!("{}.json", lease.slot_id));
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.uid() != euid
        || meta.mode() & 0o077 != 0
        || meta.len() > MAX_UNIT_RECORD_BYTES
    {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_UNIT_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_UNIT_RECORD_BYTES {
        return None;
    }
    let mut parsed: UnitActivityFile = serde_json::from_slice(&bytes).ok()?;
    if !(1..=UNIT_RECORD_VERSION).contains(&parsed.version)
        || parsed.store_id != lease.store_id
        || parsed.slot_id != lease.slot_id
        || parsed.incarnation != lease.incarnation
        || parsed.units.len() > MAX_UNIT_RECORDS_PER_SLOT
        || parsed.build_windows.len() > MAX_BUILD_WINDOWS
        || parsed.priority_packages.len() > priority::MAX_PRIORITY_PACKAGES
    {
        return None;
    }
    if parsed.version < 3 {
        parsed.cursor = None;
        parsed.tracking_since_ms = None;
        parsed.closeout_sequence = 0;
    }
    if parsed.version < 4 {
        // Older cohorts lack start times. Keep the age observations and any
        // tracking fence so post-fence writes stay out of the legacy fallback.
        for entry in parsed.units.values_mut() {
            entry.identity = None;
            entry.seen_build = None;
        }
    }
    if parsed.version == 4 {
        let windows: BTreeMap<_, _> = parsed
            .units
            .values()
            .filter_map(|entry| entry.seen_build)
            .filter(|stamp| stamp.started_ms > 0 && stamp.started_ms < stamp.through_ms)
            // Version 4 closed its windows after the pruning walk.
            .map(|stamp| {
                (
                    stamp.sequence,
                    BuildWindow {
                        stamp,
                        reads: false,
                    },
                )
            })
            .collect();
        parsed.build_windows = windows
            .into_values()
            .rev()
            .take(MAX_BUILD_WINDOWS)
            .collect();
        parsed.build_windows.reverse();
    }
    Some(parsed)
}

fn write_activity_file(units_dir: &Path, lease: &Lease, doc: &UnitActivityFile) -> io::Result<()> {
    static TEMP_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let bytes = serde_json::to_vec(doc).map_err(io::Error::other)?;
    if bytes.len() as u64 > MAX_UNIT_RECORD_BYTES {
        return Err(io::Error::other("unit activity sidecar exceeds byte cap"));
    }
    match fs::DirBuilder::new().mode(0o700).create(units_dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let euid = crate::process::effective_uid();
    let dir_fd = SafeDir::open(units_dir)?;
    let dir_stat = dir_fd.stat()?;
    if !is_owned_dir(
        &dir_stat,
        oxide_storage::volume::metadata_device_number(dir_stat.st_dev),
        euid,
    ) || dir_stat.st_mode & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "units sidecar directory is not owner-only",
        ));
    }
    reap_old_temps(&dir_fd);
    // Created exclusively under a name unique to this process and call, so a
    // temp can never be opened over or followed; `reap_old_temps` still matches
    // the `.json.tmp-` infix.
    let sequence = TEMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temp = units_dir.join(format!(
        "{}.json.tmp-{}-{sequence}",
        lease.slot_id,
        std::process::id()
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&temp)?;
    let write_res = file.write_all(&bytes).and_then(|()| file.sync_all());
    if let Err(error) = write_res {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    let dest = units_dir.join(format!("{}.json", lease.slot_id));
    if let Err(error) = fs::rename(&temp, &dest) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

fn reap_old_temps(dir_fd: &SafeDir) {
    let Ok(names) = dir_fd.names(64) else {
        return;
    };
    let now = SystemTime::now();
    let mut reaped = 0usize;
    for name in names {
        if reaped >= UNIT_ORPHAN_CLEANUP_MAX {
            break;
        }
        let Ok(text) = name.to_str() else {
            continue;
        };
        if !text.contains(".json.tmp-") {
            continue;
        }
        let Ok(st) = dir_fd.entry_stat(&name) else {
            continue;
        };
        if let Some(mtime) = stat_mtime(&st) {
            if now.duration_since(mtime).unwrap_or(Duration::ZERO) >= UNIT_TEMP_MAX_AGE
                && dir_fd.unlink(&name, false).is_ok()
            {
                reaped += 1;
            }
        }
    }
}

/// Runtime kernel proof that reading a file with `atime < mtime` on `slot_dir`'s
/// filesystem updates `atime` and that `NOATIME` is not set on the mount.
#[allow(unsafe_code, reason = "Uses libc fstat, futimens, openat, pread")]
pub(crate) fn supports_atime(slot_dir: &Path) -> bool {
    struct UnlinkGuard<'a> {
        dir: &'a SafeDir,
        name: &'a CStr,
    }
    impl Drop for UnlinkGuard<'_> {
        fn drop(&mut self) {
            let _ = self.dir.unlink(self.name, false);
        }
    }

    if let Some(supported) = seam_supports_atime() {
        return supported;
    }
    if mount_has_noatime(slot_dir) {
        return false;
    }
    let Ok(dir_fd) = SafeDir::open(slot_dir) else {
        return false;
    };
    let Ok(name) = CString::new(format!(".oxide-atime-probe-{}", std::process::id())) else {
        return false;
    };
    // SAFETY: `dir_fd` and `name` are live for the call.
    let raw = unsafe {
        libc::openat(
            dir_fd.0.as_raw_fd(),
            name.as_ptr(),
            libc::O_CREAT | libc::O_EXCL | libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if raw < 0 {
        return false;
    }
    // SAFETY: `raw` is a newly created descriptor we exclusively own.
    let file = unsafe { File::from_raw_fd(raw) };
    let _guard = UnlinkGuard {
        dir: &dir_fd,
        name: &name,
    };

    let mut file_ref = &file;
    if file_ref.write_all(b"x").is_err() {
        return false;
    }
    let now = SystemTime::now();
    let Some(past_atime) = now.checked_sub(Duration::from_secs(10)) else {
        return false;
    };
    let Some(older_modified) = now.checked_sub(Duration::from_secs(5)) else {
        return false;
    };
    let (Some(atime_ts), Some(mtime_ts)) = (to_timespec(past_atime), to_timespec(older_modified))
    else {
        return false;
    };
    let times = [atime_ts, mtime_ts];
    // SAFETY: `file` is open and `times` holds two valid `timespec` structs.
    if unsafe { libc::futimens(file.as_raw_fd(), times.as_ptr()) } != 0 {
        return false;
    }
    let mut byte = [0u8; 1];
    // SAFETY: `file` is open and `byte` is 1 writable byte.
    let read_n = unsafe { libc::pread(file.as_raw_fd(), byte.as_mut_ptr().cast(), 1, 0) };
    if read_n != 1 {
        return false;
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `file` is open and `st` is valid for writes.
    if unsafe { libc::fstat(file.as_raw_fd(), &raw mut st) } != 0 {
        return false;
    }
    let Some(observed_atime) = stat_atime(&st) else {
        return false;
    };
    let threshold = now.checked_sub(Duration::from_secs(2)).unwrap_or(now);
    observed_atime >= threshold
}

#[cfg(target_os = "macos")]
fn mount_has_noatime(path: &Path) -> bool {
    crate::store::statfs(path)
        .is_some_and(|sample| sample.f_flags & (libc::MNT_NOATIME as u32) != 0)
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code, reason = "Calls libc statvfs")]
fn mount_has_noatime(path: &Path) -> bool {
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return true;
    };
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `c_path` is NUL-terminated and `stat` is valid for writes.
    if unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return true;
    }
    // SAFETY: `statvfs` succeeded and initialized `stat`.
    let stat = unsafe { stat.assume_init() };
    (stat.f_flag & libc::ST_NOATIME) != 0
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn mount_has_noatime(_path: &Path) -> bool {
    true
}

fn open_verified_dir(path: &Path, euid: u32) -> Option<(SafeDir, u64)> {
    let fd = SafeDir::open(path).ok()?;
    let st = fd.stat().ok()?;
    if !is_dir_mode(&st) || st.st_uid != euid {
        return None;
    }
    Some((fd, oxide_storage::volume::metadata_device_number(st.st_dev)))
}

fn open_child_verified_dir(
    parent: &SafeDir,
    name: &CStr,
    expected_dev: u64,
    euid: u32,
) -> Option<SafeDir> {
    let st = parent.entry_stat(name).ok()?;
    if !is_owned_dir(&st, expected_dev, euid) {
        return None;
    }
    let child = parent.open_dir(name).ok()?;
    let opened = child.stat().ok()?;
    if opened.st_dev != st.st_dev || opened.st_ino != st.st_ino {
        return None;
    }
    Some(child)
}

fn open_relative_verified_dir(
    root: &SafeDir,
    relative: &Path,
    expected_dev: u64,
    euid: u32,
) -> Option<SafeDir> {
    let mut current: Option<SafeDir> = None;
    for component in relative.components() {
        let std::path::Component::Normal(part) = component else {
            return None;
        };
        let cstr = CString::new(part.as_bytes()).ok()?;
        let parent = current.as_ref().unwrap_or(root);
        let next = open_child_verified_dir(parent, &cstr, expected_dev, euid)?;
        current = Some(next);
    }
    current
}

fn is_valid_package_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn is_unit_hash(name: &str) -> bool {
    name.len() == 16
        && name
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn is_dir_mode(st: &libc::stat) -> bool {
    (st.st_mode & libc::S_IFMT) == libc::S_IFDIR
}

fn is_regular_mode(st: &libc::stat) -> bool {
    (st.st_mode & libc::S_IFMT) == libc::S_IFREG
}

fn is_owned_dir(st: &libc::stat, expected_dev: u64, euid: u32) -> bool {
    is_dir_mode(st)
        && oxide_storage::volume::metadata_device_number(st.st_dev) == expected_dev
        && st.st_uid == euid
}

fn is_owned_regular(st: &libc::stat, expected_dev: u64, euid: u32) -> bool {
    is_regular_mode(st)
        && oxide_storage::volume::metadata_device_number(st.st_dev) == expected_dev
        && st.st_uid == euid
}

fn system_time_ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |elapsed| {
        u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
    })
}

fn stat_mtime(st: &libc::stat) -> Option<SystemTime> {
    from_sec_nsec(st.st_mtime, st.st_mtime_nsec)
}

/// Test-only access-time seam. The production build reads `st_atime` and probes
/// the mount directly. In a seam scope every fingerprint file's atime is
/// deterministic: a simulated read reads back as the time the test gave, an atime
/// Oxide last armed reads back as that value, and anything else reads back as
/// its mtime, meaning it has not been read since it was written. The real atime
/// is never consulted, so a host reader cannot change the outcome.
#[cfg(test)]
pub(crate) mod seam {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    use std::time::SystemTime;

    type Inode = (u64, u64);

    #[derive(Default)]
    struct State {
        active: bool,
        reads: BTreeMap<Inode, SystemTime>,
        armed: BTreeMap<Inode, SystemTime>,
    }

    thread_local! {
        static STATE: RefCell<State> = RefCell::new(State::default());
    }

    /// Clears this thread's simulated state when dropped, so a test cannot leak it.
    pub(crate) struct Scope;

    /// Starts a clean scope in which the mount supports atime and atime is simulated.
    pub(crate) fn scope() -> Scope {
        STATE.with(|state| {
            *state.borrow_mut() = State {
                active: true,
                ..State::default()
            };
        });
        Scope
    }

    impl Drop for Scope {
        fn drop(&mut self) {
            STATE.with(|state| *state.borrow_mut() = State::default());
        }
    }

    /// Records that `path` was read at `at`, so its atime reads back as `at`.
    pub(crate) fn simulate_read(path: &Path, at: SystemTime) {
        let meta = fs::metadata(path).unwrap();
        STATE.with(|state| {
            state
                .borrow_mut()
                .reads
                .insert((meta.dev(), meta.ino()), at);
        });
    }

    pub(super) fn active() -> bool {
        STATE.with(|state| state.borrow().active)
    }

    /// Records the atime Oxide armed on one fingerprint file, clearing any
    /// earlier simulated read just as `futimens(atime = mtime - 1 s)` does on
    /// a real filesystem.
    pub(super) fn note_armed(dev: u64, ino: u64, at: SystemTime) {
        STATE.with(|state| {
            let mut state = state.borrow_mut();
            if state.active {
                state.reads.remove(&(dev, ino));
                state.armed.insert((dev, ino), at);
            }
        });
    }

    /// The atime a scoped read returns for an inode whose mtime is `mtime`.
    pub(crate) fn read_at(dev: u64, ino: u64, mtime: SystemTime) -> Option<SystemTime> {
        STATE.with(|state| {
            let state = state.borrow();
            if !state.active {
                return None;
            }
            let key = (dev, ino);
            // An armed timestamp is always `mtime - 1s`; if a test later
            // backdates `mtime` on disk, ignore the older armed entry rather
            // than reporting a simulated atime newer than the backdated mtime.
            Some(
                state
                    .reads
                    .get(&key)
                    .or_else(|| state.armed.get(&key).filter(|&&at| at < mtime))
                    .copied()
                    .unwrap_or(mtime),
            )
        })
    }
}

#[cfg(test)]
fn seam_supports_atime() -> Option<bool> {
    seam::active().then_some(true)
}

#[cfg(not(test))]
fn seam_supports_atime() -> Option<bool> {
    None
}

#[cfg(test)]
fn seam_read_atime(st: &libc::stat) -> Option<SystemTime> {
    let mtime = from_sec_nsec(st.st_mtime, st.st_mtime_nsec)?;
    seam::read_at(
        oxide_storage::volume::metadata_device_number(st.st_dev),
        st.st_ino,
        mtime,
    )
}

#[cfg(not(test))]
fn seam_read_atime(_st: &libc::stat) -> Option<SystemTime> {
    None
}

#[cfg(test)]
fn seam_note_armed(fp_fd: &SafeDir, name: &CStr, at: SystemTime) {
    if let Ok(st) = fp_fd.entry_stat(name) {
        seam::note_armed(
            oxide_storage::volume::metadata_device_number(st.st_dev),
            st.st_ino,
            at,
        );
    }
}

#[cfg(not(test))]
fn seam_note_armed(_fp_fd: &SafeDir, _name: &CStr, _at: SystemTime) {}

fn stat_atime(st: &libc::stat) -> Option<SystemTime> {
    if let Some(atime) = seam_read_atime(st) {
        return Some(atime);
    }
    from_sec_nsec(st.st_atime, st.st_atime_nsec)
}

fn from_sec_nsec(sec: libc::time_t, nsec: libc::c_long) -> Option<SystemTime> {
    let secs = u64::try_from(sec).ok()?;
    let nanos = u32::try_from(nsec).ok()?;
    UNIX_EPOCH.checked_add(Duration::new(secs, nanos))
}

fn to_timespec(time: SystemTime) -> Option<libc::timespec> {
    let elapsed = time.duration_since(UNIX_EPOCH).ok()?;
    let seconds = libc::time_t::try_from(elapsed.as_secs()).ok()?;
    let nanoseconds = libc::c_long::from(elapsed.subsec_nanos().cast_signed());
    Some(libc::timespec {
        tv_sec: seconds,
        tv_nsec: nanoseconds,
    })
}

struct SafeDir(OwnedFd);

impl SafeDir {
    #[allow(unsafe_code, reason = "Calls libc open")]
    fn open(path: &Path) -> io::Result<Self> {
        let name = c_string(path.as_os_str())?;
        // SAFETY: `name` is a NUL-terminated string live for the call.
        let fd = unsafe {
            libc::open(
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a newly opened descriptor we exclusively own.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    #[allow(unsafe_code, reason = "Calls libc openat")]
    fn open_dir(&self, name: &CStr) -> io::Result<Self> {
        // SAFETY: `self.0` and `name` are live for the call.
        let fd = unsafe {
            libc::openat(
                self.0.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a newly opened descriptor we exclusively own.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    #[allow(unsafe_code, reason = "Calls libc fstat")]
    fn stat(&self) -> io::Result<libc::stat> {
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `self.0` is an open descriptor and `stat` is valid for writes.
        if unsafe { libc::fstat(self.0.as_raw_fd(), &raw mut stat) } == 0 {
            Ok(stat)
        } else {
            Err(io::Error::last_os_error())
        }
    }

    #[allow(unsafe_code, reason = "Calls libc fstatat")]
    fn entry_stat(&self, name: &CStr) -> io::Result<libc::stat> {
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `self.0` and `name` are live for the call and `stat` is valid for writes.
        if unsafe {
            libc::fstatat(
                self.0.as_raw_fd(),
                name.as_ptr(),
                &raw mut stat,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } == 0
        {
            Ok(stat)
        } else {
            Err(io::Error::last_os_error())
        }
    }

    #[allow(unsafe_code, reason = "Calls libc unlinkat")]
    fn unlink(&self, name: &CStr, is_dir: bool) -> io::Result<()> {
        let flags = if is_dir { libc::AT_REMOVEDIR } else { 0 };
        // SAFETY: `self.0` and `name` are live for the call.
        if unsafe { libc::unlinkat(self.0.as_raw_fd(), name.as_ptr(), flags) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    #[allow(unsafe_code, reason = "Calls libc utimensat")]
    fn set_atime(&self, name: &CStr, atime: SystemTime) -> io::Result<()> {
        let Some(atime_ts) = to_timespec(atime) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid access timestamp",
            ));
        };
        let times = [
            atime_ts,
            libc::timespec {
                tv_sec: 0,
                tv_nsec: libc::UTIME_OMIT,
            },
        ];
        // SAFETY: `self.0` and `name` are live and `times` holds two valid entries.
        if unsafe {
            libc::utimensat(
                self.0.as_raw_fd(),
                name.as_ptr(),
                times.as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } == 0
        {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    #[allow(unsafe_code, reason = "Calls libc fcntl")]
    fn names(&self, limit: usize) -> io::Result<Vec<CString>> {
        // SAFETY: self.0 is an open directory descriptor.
        let duplicate = unsafe { libc::fcntl(self.0.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if duplicate < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: duplicate is a freshly owned descriptor.
        oxide_storage::directory_names(unsafe { OwnedFd::from_raw_fd(duplicate) }, limit)
    }
}

fn c_string(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL byte"))
}

#[cfg(test)]
mod tests {
    mod backlog;

    use super::*;
    use crate::cargo_layout::support::Fixture;
    use crate::cli::Profile;
    use crate::identity::SlotKey;
    use crate::store::tests::private_lease_fixture;
    use crate::store::{Acquired, Admission, Store, WaitAccounting};
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    #[allow(unsafe_code, reason = "Calls libc utimensat")]
    fn set_times(path: &Path, atime: SystemTime, mtime: SystemTime) {
        let name = c_string(path.as_os_str()).unwrap();
        let times = [to_timespec(atime).unwrap(), to_timespec(mtime).unwrap()];
        // SAFETY: `name` is NUL-terminated and `times` holds two valid entries.
        assert_eq!(
            unsafe {
                libc::utimensat(
                    libc::AT_FDCWD,
                    name.as_ptr(),
                    times.as_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            },
            0
        );
    }

    fn backdate_tree(path: &Path, atime: SystemTime, mtime: SystemTime) {
        for entry in fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            let meta = fs::symlink_metadata(entry.path()).unwrap();
            if meta.is_dir() {
                backdate_tree(&entry.path(), atime, mtime);
            } else if meta.is_file() {
                set_times(&entry.path(), atime, mtime);
            }
        }
        set_times(path, atime, mtime);
    }

    const TEST_FINGERPRINT: &[u8] = br#"{
        "rustc": 1, "target": 2, "profile": 3, "compile_kind": 0,
        "features": "[]", "declared_features": "[]", "rustflags": [], "config": 4
    }"#;

    fn replace_with_executable(unit: &Path, stem: &str, hash: &str) {
        use std::os::unix::fs::PermissionsExt;
        let fingerprint = unit.join("fingerprint");
        let package = unit
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .replace('-', "_");
        for name in [
            format!("lib-{package}"),
            format!("lib-{package}.json"),
            format!("dep-lib-{package}"),
        ] {
            fs::remove_file(fingerprint.join(name)).unwrap();
        }
        fs::write(fingerprint.join(format!("bin-{stem}")), b"fp").unwrap();
        fs::write(
            fingerprint.join(format!("bin-{stem}.json")),
            TEST_FINGERPRINT,
        )
        .unwrap();
        let out = unit.join("out");
        fs::remove_file(out.join(format!("lib{package}-{hash}.rmeta"))).unwrap();
        let exe = out.join(format!("{stem}-{hash}"));
        fs::write(&exe, b"exe").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(out.join(format!("{stem}-{hash}.d")), b"dep").unwrap();
    }

    fn write_unit(build: &Path, profile: &str, pkg: &str, hash: &str, payload: &[u8]) -> PathBuf {
        let unit = build.join(profile).join("build").join(pkg).join(hash);
        fs::create_dir_all(unit.join("fingerprint")).unwrap();
        fs::create_dir_all(unit.join("out")).unwrap();
        let target = pkg.replace('-', "_");
        fs::write(
            unit.join("fingerprint").join(format!("lib-{target}")),
            b"fp",
        )
        .unwrap();
        fs::write(
            unit.join("fingerprint").join(format!("lib-{target}.json")),
            TEST_FINGERPRINT,
        )
        .unwrap();
        fs::write(
            unit.join("fingerprint").join(format!("dep-lib-{target}")),
            b"dep",
        )
        .unwrap();
        fs::write(
            unit.join("out").join(format!("lib{target}-{hash}.rmeta")),
            payload,
        )
        .unwrap();
        unit
    }

    fn test_limits() -> Limits {
        Limits {
            max_age: Duration::from_hours(168),
            max_elapsed: Duration::from_secs(5),
            max_profiles: PRUNE_MAX_PROFILES,
            max_packages: PRUNE_MAX_PACKAGES,
            max_units: PRUNE_MAX_UNITS,
            max_entries: PRUNE_MAX_ENTRIES,
            max_depth: PRUNE_MAX_DEPTH,
            max_deletions: PRUNE_MAX_DELETIONS,
        }
    }

    /// A walk limit no host scheduling can reach, so a pass in process finishes
    /// by construction instead of finishing because the host was fast enough.
    /// `WalkBudget` compares real elapsed time against this limit, so a bounded
    /// test limit is still a quiet-host dependency.
    fn unbounded_walk_limits() -> Limits {
        Limits {
            max_elapsed: Duration::MAX,
            ..test_limits()
        }
    }

    fn acquire_slot(store: &Store, key: &SlotKey) -> Lease {
        let mut waits = WaitAccounting::default();
        match store
            .acquire_excluding(
                key,
                Profile::Quick,
                false,
                &std::collections::BTreeSet::new(),
                None,
                &mut waits,
                Admission::Independent(None),
            )
            .expect("acquire")
        {
            Acquired::Lease(lease) => lease,
            _ => panic!("expected slot lease"),
        }
    }

    fn warm_lease(store: &Store, key: &SlotKey) -> Lease {
        let first = acquire_slot(store, key);
        fs::create_dir_all(&first.build_dir).unwrap();
        store.release(first, None).unwrap();
        acquire_slot(store, key)
    }

    #[test]
    fn migrates_v1_activity_without_losing_a_recent_read() {
        let _seam = seam::scope();
        let (root, store, key) = private_lease_fixture();
        let held = warm_lease(&store, &key);
        let hash = "0123456789abcdef";
        let used = write_unit(&held.build_dir, "debug", "legacy", hash, b"used");
        let idle = write_unit(&held.build_dir, "debug", "idle", hash, b"idle");
        let old = SystemTime::now() - Duration::from_hours(192);
        backdate_tree(&used, old, old);
        backdate_tree(&idle, old, old);
        let recent = system_time_ms(SystemTime::now() - Duration::from_mins(10));
        let unit_key = format!("debug/legacy/{hash}");
        let legacy = UnitActivityFile {
            version: 1,
            store_id: held.store_id.clone(),
            slot_id: held.slot_id.clone(),
            incarnation: held.incarnation.clone(),
            updated_ms: recent,
            tracking_since_ms: None,
            closeout_sequence: 0,
            cursor: None,
            build_windows: Vec::new(),
            priority_packages: Vec::new(),
            units: BTreeMap::from([(
                unit_key.clone(),
                UnitActivityEntry {
                    last_active_ms: recent,
                    observed_mtime_ms: system_time_ms(old),
                    identity: None,
                    seen_build: None,
                },
            )]),
        };
        let units_dir = store.control().join(UNITS_DIR);
        write_activity_file(&units_dir, &held, &legacy).unwrap();
        let path = units_dir.join(format!("{}.json", held.slot_id));
        let mut bytes: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        bytes.as_object_mut().unwrap().remove("closeout_sequence");
        fs::write(path, serde_json::to_vec(&bytes).unwrap()).unwrap();
        write_complete_stamp(&units_dir, &held, recent).unwrap();
        fs::write(
            complete_stamp_path(&units_dir, &held),
            format!("{}\n{}\n{recent}\n", held.store_id, held.incarnation),
        )
        .unwrap();
        assert!(!can_skip_recent_check_prune(&held, store.control()));
        let session = prepare_inner(
            &held.build_dir,
            Some((&held, store.control())),
            unbounded_walk_limits(),
        );
        let report = finish_with(&held, store.control(), session, unbounded_walk_limits());
        assert_eq!(report.pruned_units, 1);
        assert!(used.exists() && !idle.exists());
        let upgraded = activity_record(&store, &held);
        assert_eq!(upgraded.version, UNIT_RECORD_VERSION);
        assert_eq!(upgraded.units[&unit_key].last_active_ms, recent);
        store.release(held, None).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unstamped_reads_do_not_create_retention_cohorts() {
        let _seam = seam::scope();
        let (root, store, key) = private_lease_fixture();
        let held = warm_lease(&store, &key);
        let old = SystemTime::now() - Duration::from_hours(1);
        let mut units = Vec::new();
        for n in 0..5 {
            let unit = write_unit(
                &held.build_dir,
                "debug",
                "shared",
                &format!("{n:016x}"),
                b"compiled",
            );
            let written = old + Duration::from_secs(n);
            backdate_tree(&unit, written, written);
            units.push(unit);
        }
        let limits = unbounded_walk_limits();
        let failed_session =
            prepare_inner(&held.build_dir, Some((&held, store.control())), limits).unwrap();
        let read = failed_session.build_started + Duration::from_millis(1);
        for (i, unit) in units.iter().enumerate() {
            seam::simulate_read(
                &unit.join("fingerprint/lib-shared"),
                read + Duration::from_millis(i as u64),
            );
        }
        assert_eq!(
            finish(
                &held,
                store.control(),
                Some(failed_session),
                false,
                None,
                Some(ClosedBuild {
                    started: read - Duration::from_millis(1),
                    ended: read + Duration::from_secs(1),
                }),
            )
            .pruned_units,
            0
        );
        let mut session =
            prepare_inner(&held.build_dir, Some((&held, store.control())), limits).unwrap();
        session.build_started = read + Duration::from_secs(2);
        let report = finish_with(&held, store.control(), Some(session), limits);
        assert_eq!(report.pruned_units, 0);
        let record = activity_record(&store, &held);
        assert_eq!(record.units.len(), units.len());
        assert!(record.units.values().all(|entry| {
            entry.seen_build.is_none()
                && entry.cohort(record.tracking_since_ms).is_none()
                && entry.last_active_ms >= system_time_ms(read)
        }));
        assert!(units.iter().all(|unit| unit.exists()));
        store.release(held, None).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn two_later_builds_supersede_unattributed_activity() {
        let _seam = seam::scope();
        let (root, store, key) = private_lease_fixture();
        let held = warm_lease(&store, &key);
        let limits = unbounded_walk_limits();
        let old = SystemTime::now() - Duration::from_hours(1);
        let idle = write_unit(
            &held.build_dir,
            "debug",
            "shared",
            "0000000000000000",
            b"old",
        );
        backdate_tree(&idle, old, old);
        let last_read = old + Duration::from_mins(1);
        seam::simulate_read(&idle.join("fingerprint/lib-shared"), last_read);

        for n in 1..=2 {
            let session =
                prepare_inner(&held.build_dir, Some((&held, store.control())), limits).unwrap();
            let start = last_read + Duration::from_secs(10 * n);
            // Place the builds in order without waiting on the host clock.
            let new = write_unit(
                &held.build_dir,
                "debug",
                "shared",
                &format!("{n:016x}"),
                b"new",
            );
            backdate_tree(&new, start, start);
            let report = finish_inner(
                &held,
                store.control(),
                Some(session),
                limits,
                Some(ClosedBuild {
                    started: start,
                    ended: start + Duration::from_secs(1),
                }),
            );
            assert!(new.exists());
            assert_eq!(report.pruned_units, usize::from(n == 2));
            if n == 1 {
                let record = activity_record(&store, &held);
                let entry = &record.units["debug/shared/0000000000000000"];
                assert_eq!(entry.last_active_ms, system_time_ms(last_read));
                assert!(entry.cohort(record.tracking_since_ms).is_none());
            }
        }
        assert!(!idle.exists());
        store.release(held, None).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn retains_two_executable_generations_per_target_and_skips_unsafe_units() {
        let _seam = seam::scope();
        let (root, store, key) = private_lease_fixture();
        let held = warm_lease(&store, &key);
        let now = SystemTime::now();
        let mut paths = Vec::new();
        for stem in ["alpha", "beta"] {
            for i in 0..4 {
                let hash = format!("{:016x}", i + if stem == "alpha" { 1 } else { 10 });
                let unit = write_unit(&held.build_dir, "debug", "pkg", &hash, b"x");
                replace_with_executable(&unit, stem, &hash);
                let age = now - Duration::from_secs(3600 + (3 - i) * 60);
                backdate_tree(&unit, age, age);
                paths.push(unit);
            }
        }
        let ambiguous_hash = "0000000000000021";
        let ambiguous = write_unit(&held.build_dir, "debug", "pkg", ambiguous_hash, b"x");
        replace_with_executable(&ambiguous, "alpha", ambiguous_hash);
        fs::copy(
            ambiguous.join(format!("out/alpha-{ambiguous_hash}")),
            ambiguous.join("out/unexpected"),
        )
        .unwrap();
        let older = now - Duration::from_secs(7200);
        backdate_tree(&ambiguous, older, older);
        let library = write_unit(&held.build_dir, "debug", "pkg", "0000000000000020", b"lib");
        backdate_tree(
            &library,
            now - Duration::from_secs(4000),
            now - Duration::from_secs(4000),
        );
        let session = prepare_with(&held.build_dir, test_limits()).unwrap();
        let report = finish_with(&held, store.control(), Some(session), test_limits());
        assert_eq!(report.pruned_units, 4);
        for group in paths.chunks(4) {
            assert!(!group[0].exists() && !group[1].exists());
            assert!(group[2].exists() && group[3].exists());
        }
        assert!(library.exists());
        assert!(ambiguous.exists());
        store.release(held, None).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn superseded_pass_protects_touched_and_run_units_and_obeys_deletion_limit() {
        let _seam = seam::scope();
        let (root, store, key) = private_lease_fixture();
        let held = warm_lease(&store, &key);
        let old = SystemTime::now() - Duration::from_secs(3600);
        let mut units = Vec::new();
        for i in 0..6 {
            let hash = format!("{i:016x}");
            let unit = write_unit(&held.build_dir, "debug", "pkg", &hash, b"x");
            replace_with_executable(&unit, "test", &hash);
            if i == 1 {
                fs::create_dir(unit.join("run")).unwrap();
            }
            backdate_tree(
                &unit,
                old + Duration::from_secs(i),
                old + Duration::from_secs(i),
            );
            units.push(unit);
        }
        let session = prepare_with(&held.build_dir, test_limits()).unwrap();
        seam::simulate_read(
            &units[0].join("out/test-0000000000000000"),
            SystemTime::now(),
        );
        let mut limits = test_limits();
        limits.max_deletions = 1;
        let report = finish_with(&held, store.control(), Some(session), limits);
        assert_eq!(report.pruned_units, 1);
        assert!(report.stopped_by_bound);
        assert!(units[0].exists(), "read during build");
        assert!(units[1].exists(), "build-script run unit");
        assert!(units[4].exists() && units[5].exists(), "newest generations");
        store.release(held, None).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prunes_stale_unused_units_while_keeping_touched_and_recent_units() {
        let _seam = seam::scope();
        let (root, store, key) = private_lease_fixture();
        let held = warm_lease(&store, &key);
        let old = SystemTime::now() - Duration::from_hours(720);

        let stale = write_unit(
            &held.build_dir,
            "debug",
            "oldpkg",
            "0123456789abcdef",
            b"old",
        );
        let active = write_unit(
            &held.build_dir,
            "debug",
            "curpkg",
            "fedcba9876543210",
            b"cur",
        );
        let recent = write_unit(
            &held.build_dir,
            "debug",
            "newpkg",
            "aaaaaaaaaaaaaaaa",
            b"new",
        );
        backdate_tree(&stale, old, old);
        backdate_tree(&active, old, old);

        let session = prepare_with(&held.build_dir, test_limits()).expect("atime supported");
        assert!(session
            .armed_units
            .contains("debug/oldpkg/0123456789abcdef"));
        assert!(session
            .armed_units
            .contains("debug/curpkg/fedcba9876543210"));

        // Cargo reads the active unit's fingerprint during the build. The seam
        // records that read, so the outcome does not depend on host atime.
        let active_fp = active.join("fingerprint/lib-curpkg");
        seam::simulate_read(&active_fp, SystemTime::now());
        // Verify mtime was never altered by arming.
        let active_mtime = fs::symlink_metadata(&active_fp)
            .unwrap()
            .modified()
            .unwrap();
        assert!(
            active_mtime <= old + Duration::from_secs(1),
            "arming must not advance mtime"
        );

        let report = finish_with(&held, store.control(), Some(session), test_limits());
        assert_eq!(report.pruned_units, 1);
        assert!(report.reclaimed_bytes >= 3);
        assert!(!stale.exists(), "stale unused unit must be pruned");
        assert!(!held.build_dir.join("debug/build/oldpkg").exists());
        assert!(active.exists(), "unit read during build must stay");
        assert!(recent.exists(), "recent unit must stay");

        store.release(held, None).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    /// The record's unit keys with the mtime each reports, for failure messages.
    fn observations(record: &UnitActivityFile) -> BTreeMap<&str, u64> {
        record
            .units
            .iter()
            .map(|(key, entry)| (key.as_str(), entry.observed_mtime_ms))
            .collect()
    }

    fn activity_record(store: &Store, held: &Lease) -> UnitActivityFile {
        read_activity_file(
            &store.control().join(UNITS_DIR),
            held,
            crate::process::effective_uid(),
        )
        .expect("the pass wrote its activity record")
    }

    /// The pass reports the newest mtime it saw per unit and names exactly the
    /// units it left behind, so a reader of the record can age a unit from the
    /// record alone and a pruned unit is never claimed alive. This is the coverage
    /// the CLI test cannot assert, because a production pass is bounded and may
    /// stop before it reaches a unit; here the walk limit is unreachable.
    #[test]
    fn a_completed_pass_records_every_unit_it_kept_with_its_newest_mtime() {
        let _seam = seam::scope();
        let (root, store, key) = private_lease_fixture();
        let held = warm_lease(&store, &key);
        let old = SystemTime::now() - Duration::from_hours(720);
        let older = SystemTime::now() - Duration::from_hours(960);
        let aged = write_unit(
            &held.build_dir,
            "debug",
            "agedpkg",
            "0123456789abcdef",
            b"a",
        );
        let touched = write_unit(
            &held.build_dir,
            "debug",
            "touchedpkg",
            "fedcba9876543210",
            b"t",
        );
        let pruned = write_unit(
            &held.build_dir,
            "debug",
            "idlepkg",
            "abcdef0123456789",
            b"i",
        );
        backdate_tree(&aged, old, old);
        backdate_tree(&touched, older, older);
        backdate_tree(&pruned, old, old);
        // One entry is newer than the rest of its unit's tree, so the pass must
        // report that entry rather than the unit directory's own mtime.
        let recent = SystemTime::now() - Duration::from_secs(60);
        let recent_fp = touched.join("fingerprint/lib-touchedpkg");
        set_times(&recent_fp, recent, recent);

        let session =
            prepare_with(&held.build_dir, unbounded_walk_limits()).expect("pre-build session");
        seam::simulate_read(&aged.join("fingerprint/lib-agedpkg"), SystemTime::now());
        seam::simulate_read(&recent_fp, SystemTime::now());
        let report = finish_with(
            &held,
            store.control(),
            Some(session),
            unbounded_walk_limits(),
        );
        assert!(!report.stopped_by_bound);
        assert_eq!(report.pruned_units, 1, "the unread stale unit is pruned");
        assert!(!pruned.exists(), "the unread stale unit must not survive");

        let record = activity_record(&store, &held);
        let keys: BTreeSet<&str> = record.units.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            BTreeSet::from([
                "debug/agedpkg/0123456789abcdef",
                "debug/touchedpkg/fedcba9876543210"
            ]),
            "the record names every unit it kept and no unit it pruned: {:?}",
            observations(&record)
        );
        let aged_ms = record.units["debug/agedpkg/0123456789abcdef"].observed_mtime_ms;
        assert!(
            aged_ms.abs_diff(system_time_ms(old)) <= 1000,
            "the record must report the aged stamp, not the pass time: {:?}",
            observations(&record)
        );
        assert_eq!(
            record.units["debug/touchedpkg/fedcba9876543210"].observed_mtime_ms,
            system_time_ms(
                fs::symlink_metadata(&recent_fp)
                    .unwrap()
                    .modified()
                    .unwrap()
            ),
            "the record must report the newest entry in the unit: {:?}",
            observations(&record)
        );

        store.release(held, None).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    /// A pass that reaches its own execution deadline observes nothing, so it
    /// keeps the previous pass's observations while stamping the record with
    /// this pass. A loaded host reaches that state, which is why no reader may
    /// treat a record as what one specific pass saw.
    #[test]
    fn a_pass_that_stops_at_its_deadline_keeps_the_prior_observations() {
        let _seam = seam::scope();
        let (root, store, key) = private_lease_fixture();
        let held = warm_lease(&store, &key);
        let unit = write_unit(
            &held.build_dir,
            "debug",
            "curpkg",
            "fedcba9876543210",
            b"cur",
        );
        let fingerprint = unit.join("fingerprint/lib-curpkg");

        let session =
            prepare_with(&held.build_dir, unbounded_walk_limits()).expect("pre-build session");
        seam::simulate_read(&fingerprint, SystemTime::now());
        let completed = finish_with(
            &held,
            store.control(),
            Some(session),
            unbounded_walk_limits(),
        );
        assert!(!completed.stopped_by_bound);
        let observed =
            activity_record(&store, &held).units["debug/curpkg/fedcba9876543210"].observed_mtime_ms;

        let old = SystemTime::now() - Duration::from_hours(720);
        backdate_tree(&unit, old, old);
        let session =
            prepare_with(&held.build_dir, unbounded_walk_limits()).expect("pre-build session");
        seam::simulate_read(&fingerprint, SystemTime::now());
        let mut spent = test_limits();
        spent.max_elapsed = Duration::from_nanos(1);
        let stopped = finish_with(&held, store.control(), Some(session), spent);

        assert!(stopped.stopped_by_bound);
        assert!(unit.exists(), "a stopped pass prunes nothing");
        let record = activity_record(&store, &held);
        assert_eq!(
            record.units["debug/curpkg/fedcba9876543210"].observed_mtime_ms,
            observed,
            "a stopped pass must keep the prior observation: {:?}",
            observations(&record)
        );

        store.release(held, None).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    /// A pass that stops at its deadline before it observes one unit writes no
    /// record when no earlier pass left an observation. The CLI test tolerates that
    /// outcome, because an atime-capable mount does not make the walk finish; this
    /// pins it so the tolerance cannot hide a change.
    #[test]
    fn a_pass_that_stops_before_observing_a_unit_writes_no_record() {
        let _seam = seam::scope();
        let (root, store, key) = private_lease_fixture();
        let held = warm_lease(&store, &key);
        write_unit(
            &held.build_dir,
            "debug",
            "curpkg",
            "fedcba9876543210",
            b"cur",
        );

        let session =
            prepare_with(&held.build_dir, unbounded_walk_limits()).expect("pre-build session");
        let mut spent = test_limits();
        spent.max_elapsed = Duration::from_nanos(1);
        let stopped = finish_with(&held, store.control(), Some(session), spent);

        assert!(stopped.stopped_by_bound);
        assert!(
            read_activity_file(
                &store.control().join(UNITS_DIR),
                &held,
                crate::process::effective_uid()
            )
            .is_none(),
            "a pass that observed nothing leaves no record"
        );

        store.release(held, None).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_stale_unit_read_during_the_build_is_kept_while_its_sibling_is_pruned() {
        let _seam = seam::scope();
        let (root, store, key) = private_lease_fixture();
        let held = warm_lease(&store, &key);
        let old = SystemTime::now() - Duration::from_hours(720);

        let read = write_unit(
            &held.build_dir,
            "debug",
            "readpkg",
            "0123456789abcdef",
            b"r",
        );
        let unread = write_unit(
            &held.build_dir,
            "debug",
            "idlepkg",
            "fedcba9876543210",
            b"u",
        );
        backdate_tree(&read, old, old);
        backdate_tree(&unread, old, old);

        let session = prepare_with(&held.build_dir, test_limits()).expect("pre-build session");
        seam::simulate_read(&read.join("fingerprint/lib-readpkg"), SystemTime::now());
        let report = finish_with(&held, store.control(), Some(session), test_limits());

        assert_eq!(report.pruned_units, 1, "only the unread unit is pruned");
        assert!(read.exists(), "a unit read since the cutoff must stay");
        assert!(
            !unread.exists(),
            "an untouched, armed, stale unit must be pruned"
        );

        store.release(held, None).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_host_read_of_an_unregistered_stale_unit_does_not_change_the_outcome() {
        let _seam = seam::scope();
        let (root, store, key) = private_lease_fixture();
        let held = warm_lease(&store, &key);
        let old = SystemTime::now() - Duration::from_hours(720);

        let stale = write_unit(
            &held.build_dir,
            "debug",
            "hostpkg",
            "0123456789abcdef",
            b"h",
        );
        backdate_tree(&stale, old, old);

        let session = prepare_with(&held.build_dir, test_limits()).expect("pre-build session");
        // A host reader reads every file of the stale unit. Nothing registers these
        // reads with the seam, so they must not change the outcome.
        for dir in ["fingerprint", "out"] {
            for entry in fs::read_dir(stale.join(dir)).unwrap() {
                let _ = fs::read(entry.unwrap().path()).unwrap();
            }
        }
        let report = finish_with(&held, store.control(), Some(session), test_limits());

        assert_eq!(report.pruned_units, 1, "a host read must not keep the unit");
        assert!(!stale.exists());

        store.release(held, None).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn refuses_to_prune_without_exclusive_hold_or_when_build_failed() {
        let _seam = seam::scope();
        let (root, store, key) = private_lease_fixture();
        let mut held = warm_lease(&store, &key);
        let old = SystemTime::now() - Duration::from_hours(720);
        let stale = write_unit(
            &held.build_dir,
            "debug",
            "oldpkg",
            "0123456789abcdef",
            b"old",
        );
        backdate_tree(&stale, old, old);

        let session = prepare(&held, store.control(), true);
        assert!(session.is_some());

        // Failed build: never prunes.
        let failed = finish(&held, store.control(), session, false, None, None);
        assert_eq!(failed.pruned_units, 0);
        assert!(stale.exists());

        // Missing exclusive Barge hold: never prunes.
        let session = prepare_with(&held.build_dir, test_limits());
        held.drop_hold_for_tests();
        let unheld = finish_with(&held, store.control(), session, test_limits());
        assert_eq!(unheld.pruned_units, 0);
        assert!(stale.exists());

        store.release(held, None).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn leaves_layout_v1_slots_and_unknown_entries_completely_untouched() {
        let _seam = seam::scope();
        let (root, store, key) = private_lease_fixture();
        let held = warm_lease(&store, &key);
        let outside = Fixture::new("prune-outside");
        outside.file("secret.txt");
        let old = SystemTime::now() - Duration::from_hours(720);

        // Profile member with v1 `deps/`: entire member must be untouched even if
        // a matching `<pkg>/<16-hex>/fingerprint` subtree exists inside `build/`.
        fs::create_dir_all(held.build_dir.join("debug/deps")).unwrap();
        let v1_unit = write_unit(&held.build_dir, "debug", "v1pkg", "0123456789abcdef", b"v1");
        backdate_tree(&v1_unit, old, old);

        // Release member is pure v2, with both valid and unrecognized entries.
        let stale_valid = write_unit(
            &held.build_dir,
            "release",
            "okpkg",
            "0123456789abcdef",
            b"ok",
        );
        let unknown_in_unit = write_unit(
            &held.build_dir,
            "release",
            "weird",
            "1111111111111111",
            b"x",
        );
        fs::write(unknown_in_unit.join("extra-note.txt"), b"keep").unwrap();
        let symlink_in_out = write_unit(
            &held.build_dir,
            "release",
            "linked",
            "2222222222222222",
            b"x",
        );
        symlink(
            outside.0.join("secret.txt"),
            symlink_in_out.join("out/secret-link"),
        )
        .unwrap();
        let no_fingerprint = held
            .build_dir
            .join("release/build/doctest/3333333333333333/out");
        fs::create_dir_all(&no_fingerprint).unwrap();
        fs::write(no_fingerprint.join("keep"), b"k").unwrap();
        let non_hex = held.build_dir.join("release/build/okpkg/not-a-hex-hash");
        fs::create_dir_all(&non_hex).unwrap();
        fs::write(non_hex.join("keep"), b"k").unwrap();

        for path in [
            &stale_valid,
            &unknown_in_unit,
            &symlink_in_out,
            no_fingerprint.parent().unwrap(),
            &non_hex,
        ] {
            backdate_tree(path, old, old);
        }

        let session = prepare_with(&held.build_dir, test_limits());
        let report = finish_with(&held, store.control(), session, test_limits());
        assert_eq!(report.pruned_units, 1);
        assert!(!stale_valid.exists());
        assert!(v1_unit.exists(), "v1 member must never be pruned");
        assert!(unknown_in_unit.join("extra-note.txt").exists());
        assert!(symlink_in_out
            .join("out/secret-link")
            .symlink_metadata()
            .is_ok());
        assert!(outside.0.join("secret.txt").exists());
        assert!(no_fingerprint.join("keep").exists());
        assert!(non_hex.join("keep").exists());

        store.release(held, None).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bounded_releases_resume_within_a_package_and_reach_later_packages() {
        let _seam = seam::scope();
        let (root, store, key) = private_lease_fixture();
        let held = warm_lease(&store, &key);
        let old = SystemTime::now() - Duration::from_secs(3600);
        let mut groups = Vec::new();
        for package in ["a", "z"] {
            let units: Vec<_> = (0..9)
                .map(|i| {
                    let unit = write_unit(
                        &held.build_dir,
                        "debug",
                        package,
                        &format!("{i:016x}"),
                        b"v",
                    );
                    let time = old + Duration::from_secs(i);
                    backdate_tree(&unit, time, time);
                    unit
                })
                .collect();
            groups.push(units);
        }
        store.release(held, None).unwrap();
        let bounded = Limits {
            max_units: 2,
            ..unbounded_walk_limits()
        };
        for _ in 0..22 {
            let held = acquire_slot(&store, &key);
            let session = prepare_inner(&held.build_dir, Some((&held, store.control())), bounded);
            let _ = finish_with(&held, store.control(), session, bounded);
            store.release(held, None).unwrap();
            if groups
                .iter()
                .all(|units| units.iter().filter(|unit| unit.exists()).count() == 2)
            {
                break;
            }
        }
        for units in groups {
            assert!(units[..7].iter().all(|unit| !unit.exists()));
            assert!(units[7..].iter().all(|unit| unit.exists()));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bounds_deletion_count_and_entry_walk() {
        let _seam = seam::scope();
        let (root, store, key) = private_lease_fixture();
        let held = warm_lease(&store, &key);
        let old = SystemTime::now() - Duration::from_hours(720);

        let u1 = write_unit(&held.build_dir, "debug", "pkg1", "0000000000000001", b"1");
        let u2 = write_unit(&held.build_dir, "debug", "pkg2", "0000000000000002", b"2");
        let u3 = write_unit(&held.build_dir, "debug", "pkg3", "0000000000000003", b"3");
        for u in [&u1, &u2, &u3] {
            backdate_tree(u, old, old);
        }

        let session = prepare_with(&held.build_dir, test_limits());
        let mut bounded = test_limits();
        bounded.max_deletions = 1;
        let report = finish_with(&held, store.control(), session, bounded);
        assert_eq!(report.pruned_units, 1);
        assert!(report.stopped_by_bound);
        let remaining = [&u1, &u2, &u3].iter().filter(|u| u.exists()).count();
        assert_eq!(remaining, 2);

        // Zero time bound stops without deleting anything.
        let session2 = prepare_with(&held.build_dir, test_limits());
        let mut zero_time = test_limits();
        zero_time.max_elapsed = Duration::ZERO;
        let report2 = finish_with(&held, store.control(), session2, zero_time);
        assert_eq!(report2.pruned_units, 0);
        assert!(report2.stopped_by_bound);
        assert_eq!([&u1, &u2, &u3].iter().filter(|u| u.exists()).count(), 2);

        // Tiny entry bound stops cleanly without leaving partial deletions.
        let session3 = prepare_with(&held.build_dir, test_limits());
        let mut tiny_entries = test_limits();
        tiny_entries.max_entries = 1;
        let report3 = finish_with(&held, store.control(), session3, tiny_entries);
        assert_eq!(report3.pruned_units, 0);
        assert!(report3.stopped_by_bound);
        assert_eq!([&u1, &u2, &u3].iter().filter(|u| u.exists()).count(), 2);

        store.release(held, None).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn check_prune_skip_invalidates_on_age_expiry_incomplete_or_build_command() {
        let _seam = seam::scope();
        let (root, store, key) = private_lease_fixture();
        let held = warm_lease(&store, &key);
        let _ = write_unit(&held.build_dir, "debug", "pkg", "0123456789abcdef", b"a");
        let _ = finish_with(&held, store.control(), None, test_limits());
        let units_dir = store.control().join(UNITS_DIR);
        let euid = crate::process::effective_uid();
        // Record a complete activity file for the warm slot.
        let session = prepare_with(&held.build_dir, test_limits());
        let report = finish_with(&held, store.control(), session, test_limits());
        assert!(!report.stopped_by_bound);

        // Fresh complete activity record: check-only skips, executable-producing runs.
        assert!(
            prepare(&held, store.control(), false).is_none(),
            "recent complete check-only pass should skip prune"
        );
        assert!(
            prepare(&held, store.control(), true).is_some(),
            "build/test/run must still run prune for superseded executables"
        );

        let base = read_activity_file(&units_dir, &held, euid).expect("activity file");
        assert!(has_matching_complete_stamp(
            &units_dir,
            &held,
            base.updated_ms,
            euid
        ));

        // Invalidation 1: updated_ms older than PRUNE_RECHECK_INTERVAL (even
        // with a matching completion stamp).
        let stale_ms = base
            .updated_ms
            .saturating_sub(u64::try_from(PRUNE_RECHECK_INTERVAL.as_millis()).unwrap() + 1);
        let mut stale_update = UnitActivityFile {
            updated_ms: stale_ms,
            ..read_activity_file(&units_dir, &held, euid).unwrap()
        };
        write_activity_file(&units_dir, &held, &stale_update).unwrap();
        write_complete_stamp(&units_dir, &held, stale_ms).unwrap();
        assert!(
            prepare(&held, store.control(), false).is_some(),
            "expired recheck window must invalidate skip"
        );

        // Invalidation 2: updated_ms in the future (clock skew).
        let future_ms = base.updated_ms.saturating_add(60_000);
        stale_update.updated_ms = future_ms;
        write_activity_file(&units_dir, &held, &stale_update).unwrap();
        write_complete_stamp(&units_dir, &held, future_ms).unwrap();
        assert!(
            prepare(&held, store.control(), false).is_some(),
            "future updated_ms must invalidate skip"
        );

        // Invalidation 3: a recorded unit reached STALE_UNIT_MAX_AGE.
        let mut aged_unit = read_activity_file(&units_dir, &held, euid).unwrap();
        aged_unit.updated_ms = base.updated_ms;
        for entry in aged_unit.units.values_mut() {
            entry.last_active_ms = base
                .updated_ms
                .saturating_sub(u64::try_from(STALE_UNIT_MAX_AGE.as_millis()).unwrap() + 1);
        }
        write_activity_file(&units_dir, &held, &aged_unit).unwrap();
        write_complete_stamp(&units_dir, &held, base.updated_ms).unwrap();
        assert!(
            prepare(&held, store.control(), false).is_some(),
            "unit at STALE_UNIT_MAX_AGE must invalidate skip"
        );

        // Invalidation 4: prior pass hit a bound (completion stamp absent).
        let mut fresh_again = read_activity_file(&units_dir, &held, euid).unwrap();
        fresh_again.updated_ms = base.updated_ms;
        for entry in fresh_again.units.values_mut() {
            entry.last_active_ms = base.updated_ms;
        }
        write_activity_file(&units_dir, &held, &fresh_again).unwrap();
        remove_complete_stamp(&units_dir, &held);
        assert!(
            prepare(&held, store.control(), false).is_some(),
            "missing completion stamp must invalidate skip"
        );

        // Invalidation 5: older binary rewrote units/<slot_id>.json with a new
        // updated_ms that no longer matches the completion stamp.
        write_complete_stamp(&units_dir, &held, base.updated_ms.saturating_sub(1)).unwrap();
        assert!(
            prepare(&held, store.control(), false).is_some(),
            "mismatched completion stamp updated_ms must invalidate skip"
        );

        // Invalidation 6: incarnation mismatch.
        let mut wrong_incarnation = read_activity_file(&units_dir, &held, euid).unwrap();
        wrong_incarnation.incarnation = "other-incarnation".to_owned();
        write_activity_file(&units_dir, &held, &wrong_incarnation).unwrap();
        write_complete_stamp(&units_dir, &held, base.updated_ms).unwrap();
        assert!(
            prepare(&held, store.control(), false).is_some(),
            "mismatched incarnation must invalidate skip"
        );

        store.release(held, None).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    /// Regression (oxide#534 review): a unit read only by a skipped check/clippy
    /// leaves `atime` as its only evidence of use. When a later full pass
    /// re-arms fingerprints before Cargo runs and does not read that unit, the
    /// pre-arm `atime` must be carried into `finish` so the unit is not pruned.
    #[test]
    fn unit_read_during_skipped_check_is_preserved_across_later_full_pass() {
        let _seam = seam::scope();
        let (root, store, key) = private_lease_fixture();
        let held = warm_lease(&store, &key);
        let used_by_skip = write_unit(
            &held.build_dir,
            "debug",
            "clippy_only",
            "0123456789abcdef",
            b"u",
        );
        let truly_stale = write_unit(
            &held.build_dir,
            "debug",
            "unused_pkg",
            "fedcba9876543210",
            b"s",
        );

        // Initial complete pass records both units and stamps completion.
        let session = prepare_with(&held.build_dir, test_limits());
        let report = finish_with(&held, store.control(), session, test_limits());
        assert!(!report.stopped_by_bound);
        assert!(
            prepare(&held, store.control(), false).is_none(),
            "warm check-only pass skips right after a complete pass"
        );

        // Age both units and their recorded activity to 8 days ago, then
        // simulate a skipped command reading only the primary fingerprint file
        // (`lib-clippy_only`, the file arming resets) 2 days ago.
        let eight_days_ago = SystemTime::now() - Duration::from_hours(192);
        let two_days_ago = SystemTime::now() - Duration::from_hours(48);
        backdate_tree(&used_by_skip, eight_days_ago, eight_days_ago);
        backdate_tree(&truly_stale, eight_days_ago, eight_days_ago);
        seam::simulate_read(
            &used_by_skip.join("fingerprint/lib-clippy_only"),
            two_days_ago,
        );
        seam::simulate_read(
            &truly_stale.join("fingerprint/lib-unused_pkg"),
            eight_days_ago,
        );

        let units_dir = store.control().join(UNITS_DIR);
        let euid = crate::process::effective_uid();
        let mut aged = read_activity_file(&units_dir, &held, euid).expect("activity file");
        let eight_days_ms = system_time_ms(eight_days_ago);
        for entry in aged.units.values_mut() {
            entry.last_active_ms = eight_days_ms;
            entry.observed_mtime_ms = eight_days_ms;
        }
        write_activity_file(&units_dir, &held, &aged).unwrap();

        // A later full pass runs without reading either unit during Cargo.
        let full_session = prepare_with(&held.build_dir, test_limits()).expect("full session");
        let full_report = finish_with(&held, store.control(), Some(full_session), test_limits());

        assert_eq!(
            full_report.pruned_units, 1,
            "only the truly unused unit should be pruned"
        );
        assert!(
            used_by_skip.exists(),
            "unit read 2 days ago by a skipped command must not be pruned"
        );
        assert!(
            !truly_stale.exists(),
            "unit untouched for 8 days must still be pruned"
        );
        let updated = read_activity_file(&units_dir, &held, euid).expect("updated activity");
        let kept = updated
            .units
            .get("debug/clippy_only/0123456789abcdef")
            .expect("kept unit recorded");
        assert!(
            kept.last_active_ms >= system_time_ms(two_days_ago).saturating_sub(2_000),
            "recorded last_active_ms must preserve the skipped command's 2-day-ago read"
        );

        store.release(held, None).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    /// Regression (oxide#534 review 2): a unit read only by a skipped
    /// `check`/`clippy` must survive even when the next full pass re-arms
    /// fingerprints and then fails (`finish(.., false)`), because `prepare`
    /// persists pre-arm `atime` evidence before resetting `atime` to `mtime - 1 s`.
    #[test]
    fn unit_read_during_skipped_check_survives_failed_full_pass() {
        let _seam = seam::scope();
        let (root, store, key) = private_lease_fixture();
        let held = warm_lease(&store, &key);
        let used_by_skip = write_unit(
            &held.build_dir,
            "debug",
            "clippy_only",
            "0123456789abcdef",
            b"u",
        );
        let truly_stale = write_unit(
            &held.build_dir,
            "debug",
            "unused_pkg",
            "fedcba9876543210",
            b"s",
        );

        let initial = prepare_with(&held.build_dir, test_limits());
        let report = finish_with(&held, store.control(), initial, test_limits());
        assert!(!report.stopped_by_bound);
        assert!(prepare(&held, store.control(), false).is_none());

        // Age both units and their recorded activity to 8 days ago, then
        // simulate a skipped command reading only the primary fingerprint file
        // (`lib-clippy_only`, the file arming resets) 2 days ago.
        let eight_days_ago = SystemTime::now() - Duration::from_hours(192);
        let two_days_ago = SystemTime::now() - Duration::from_hours(48);
        backdate_tree(&used_by_skip, eight_days_ago, eight_days_ago);
        backdate_tree(&truly_stale, eight_days_ago, eight_days_ago);
        seam::simulate_read(
            &used_by_skip.join("fingerprint/lib-clippy_only"),
            two_days_ago,
        );
        seam::simulate_read(
            &truly_stale.join("fingerprint/lib-unused_pkg"),
            eight_days_ago,
        );
        let units_dir = store.control().join(UNITS_DIR);
        let euid = crate::process::effective_uid();
        let mut aged = read_activity_file(&units_dir, &held, euid).expect("activity file");
        let eight_days_ms = system_time_ms(eight_days_ago);
        for entry in aged.units.values_mut() {
            entry.last_active_ms = eight_days_ms;
            entry.observed_mtime_ms = eight_days_ms;
        }
        write_activity_file(&units_dir, &held, &aged).unwrap();

        // Full pass 1: `prepare` persists pre-arm atime then arms, and the
        // build fails (`finish(.., false)`).
        let failed_session = prepare(&held, store.control(), true).expect("full prepare");
        let build = ClosedBuild {
            started: failed_session.build_started,
            ended: SystemTime::now(),
        };
        let failed_report = finish(
            &held,
            store.control(),
            Some(failed_session),
            false,
            None,
            Some(build),
        );
        assert_eq!(failed_report.pruned_units, 0);

        // Full pass 2: succeeds without reading either unit. `used_by_skip`
        // must still be kept via the persisted pre-arm evidence, while
        // `truly_stale` is pruned.
        let next_session = prepare(&held, store.control(), true).expect("second full prepare");
        let next_report = finish(&held, store.control(), Some(next_session), true, None, None);
        assert_eq!(
            next_report.pruned_units, 1,
            "only the truly unused unit should be pruned"
        );
        assert!(
            used_by_skip.exists(),
            "unit read 2 days ago must survive a failed full pass"
        );
        assert!(
            !truly_stale.exists(),
            "unit untouched for 8 days must be pruned"
        );

        store.release(held, None).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    /// Regression (oxide#534 review 3): `prepare` walks each unit only once so
    /// a tight entry budget that fits one walk (but not two) still arms every
    /// unit, even when all units require re-arming and persisting.
    #[test]
    fn prepare_arms_all_units_in_a_single_walk_within_tight_entry_budget() {
        let _seam = seam::scope();
        let (root, store, key) = private_lease_fixture();
        let held = warm_lease(&store, &key);
        let unit_count = 10;
        for index in 0..unit_count {
            let hash = format!("{index:016x}");
            let _ = write_unit(&held.build_dir, "debug", "single_walk", &hash, b"w");
        }
        // Each unit inspects the meta directory, two subdirs, three
        // fingerprints and the output (including opening its directory).
        // Allow one walk, with too few entries to repeat it.
        let mut tight = test_limits();
        tight.max_entries = 85;
        let session = prepare_inner(&held.build_dir, Some((&held, store.control())), tight)
            .expect("single-walk session");
        assert_eq!(
            session.armed_units.len(),
            unit_count,
            "every unit must be armed in one walk without double-charging the entry budget"
        );

        store.release(held, None).unwrap();
        fs::remove_dir_all(root).unwrap();
    }
}
